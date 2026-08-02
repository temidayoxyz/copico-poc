//! ACP (Agent Client Protocol) wiring that drives the installed `goose` binary.
//!
//! Architecture:
//!
//!   our UI shell  <->  ACP client (this file)  <->  `goose acp` subprocess (stdio)
//!
//! Agent notifications are pushed into an unbounded channel as [`UiEvent`]s so the
//! TUI can render them without blocking the protocol loop. User prompts are pulled
//! from a bounded channel and forwarded to the active session — the same wiring as
//! the official `goose-sdk/examples/acp_client.rs`, but connected to a UI instead
//! of `println!`.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use agent_client_protocol::schema::v1::{
    ContentBlock, InitializeRequest, RequestPermissionOutcome, RequestPermissionRequest,
    RequestPermissionResponse, SelectedPermissionOutcome, SessionNotification, SessionUpdate,
};
use agent_client_protocol::schema::ProtocolVersion;
use agent_client_protocol::{ByteStreams, Client, ConnectionTo};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::mpsc::{Receiver, UnboundedSender};
use tokio_util::compat::{TokioAsyncReadCompatExt, TokioAsyncWriteCompatExt};

/// Internal signals from the notification handler for turn-completion detection.
#[derive(Clone, Copy, Debug)]
enum TurnSignal {
    /// Any agent activity (chunks, thoughts, tool calls, tool updates).
    Activity,
    /// A UsageUpdate after agent activity — goose's de-facto turn-end marker.
    Usage,
}

#[derive(Clone, Copy, Debug)]
enum TurnOutcome {
    Done,
    Timeout,
    Closed,
}

/// Wait for a turn to finish.
///
/// `read_to_string()` normally resolves on the agent's PromptResponse, but goose
/// 1.45's ACP server never sends one — instead it emits a `UsageUpdate` after the
/// final message. Strategy: wait for Usage, then a 2s settle window; if new agent
/// activity arrives (a multi-LLM-call turn), wait for the next Usage.
async fn wait_turn_done(
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<TurnSignal>,
    turn_timeout: Duration,
) -> TurnOutcome {
    // Phase 1: wait for the first UsageUpdate (any Activity just keeps us waiting).
    loop {
        match tokio::time::timeout(turn_timeout, rx.recv()).await {
            Err(_) => return TurnOutcome::Timeout,
            Ok(None) => return TurnOutcome::Closed,
            Ok(Some(TurnSignal::Usage)) => break,
            Ok(Some(TurnSignal::Activity)) => {}
        }
    }
    // Phase 2: settle window — quiet for 2s means the turn is done.
    loop {
        match tokio::time::timeout(Duration::from_secs(2), rx.recv()).await {
            Err(_) => return TurnOutcome::Done,
            Ok(None) => return TurnOutcome::Closed,
            Ok(Some(TurnSignal::Activity)) => {
                // Another LLM round started — wait for its Usage.
                loop {
                    match tokio::time::timeout(turn_timeout, rx.recv()).await {
                        Err(_) => return TurnOutcome::Timeout,
                        Ok(None) => return TurnOutcome::Closed,
                        Ok(Some(TurnSignal::Usage)) => break,
                        Ok(Some(TurnSignal::Activity)) => {}
                    }
                }
            }
            Ok(Some(TurnSignal::Usage)) => {}
        }
    }
}

/// Events flowing from the goose agent to the UI shell.
#[derive(Debug)]
pub enum UiEvent {
    Info(String),
    Chunk(String),
    ToolCall(String),
    ToolStatus(String),
    TurnDone,
    Fatal(String),
}

/// Spawn `goose` + the ACP client on a background thread with its own tokio runtime.
pub fn spawn_goose_thread(
    goose_bin: PathBuf,
    workdir: PathBuf,
    initial_prompt: String,
    provider: Option<String>,
    model: Option<String>,
    openai_host: Option<String>,
    api_key: Option<String>,
    extra_env: Vec<(String, String)>,
    turn_timeout: Duration,
    evt_tx: UnboundedSender<UiEvent>,
    prompt_rx: Receiver<String>,
) {
    std::thread::Builder::new()
        .name("goose-acp".into())
        .spawn(move || {
            let rt = match tokio::runtime::Runtime::new() {
                Ok(rt) => rt,
                Err(e) => {
                    let _ = evt_tx.send(UiEvent::Fatal(format!("tokio runtime: {e}")));
                    return;
                }
            };
            let _ = rt.block_on(run_client(
                goose_bin,
                workdir,
                initial_prompt,
                provider,
                model,
                openai_host,
                api_key,
                extra_env,
                turn_timeout,
                evt_tx,
                prompt_rx,
            ));
        })
        .expect("spawn goose-acp thread");
}

/// Human-readable summary of the active model configuration, appended to the
/// startup line so it's obvious which provider/model is really powering the agent.
fn config_summary(provider: Option<&str>, model: Option<&str>, host: Option<&str>) -> String {
    let mut parts = Vec::new();
    if let Some(m) = model {
        parts.push(format!("model: {m}"));
    }
    if let Some(h) = host {
        parts.push(format!("endpoint: {h}"));
    } else if let Some(p) = provider {
        if p != "openai" {
            parts.push(format!("provider: {p}"));
        }
    }
    if parts.is_empty() {
        String::new()
    } else {
        format!("  —  {}", parts.join("  ·  "))
    }
}

async fn run_client(
    goose_bin: PathBuf,
    workdir: PathBuf,
    initial_prompt: String,
    provider: Option<String>,
    model: Option<String>,
    openai_host: Option<String>,
    api_key: Option<String>,
    extra_env: Vec<(String, String)>,
    turn_timeout: Duration,
    evt_tx: UnboundedSender<UiEvent>,
    prompt_rx: Receiver<String>,
) {
    let _ = evt_tx.send(UiEvent::Info(format!(
        "starting: {} acp  (cwd: {}){}",
        goose_bin.display(),
        workdir.display(),
        config_summary(
            provider.as_deref(),
            model.as_deref(),
            openai_host.as_deref()
        )
    )));

    let mut cmd = Command::new(&goose_bin);
    cmd.arg("acp")
        .current_dir(&workdir)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    // Optional provider/model pass-through (goose reads these env vars directly).
    if let Some(p) = &provider {
        cmd.env("GOOSE_PROVIDER", p);
    }
    if let Some(m) = &model {
        cmd.env("GOOSE_MODEL", m);
    }
    // copico is local & login-free: keep the child from prompting for or sending
    // telemetry/usage data.
    cmd.env("GOOSE_TELEMETRY", "disabled");
    // OpenAI-compatible endpoint pass-through: base URL + key (vLLM / NIM / DeepSeek / OpenRouter-style).
    if let Some(h) = &openai_host {
        cmd.env("OPENAI_HOST", h);
    }
    if let Some(k) = &api_key {
        cmd.env("OPENAI_API_KEY", k);
    }
    // Preset-level extra env vars (provider-specific keys, hosts, custom headers, ...).
    for (k, v) in &extra_env {
        cmd.env(k, v);
    }
    let mut child: Child = match cmd.spawn() {
        Ok(child) => child,
        Err(e) => {
            let _ = evt_tx.send(UiEvent::Fatal(format!(
                "failed to spawn '{}' — is goose installed? ({e}).\n\
                 Install: irm https://raw.githubusercontent.com/block/goose/main/download_cli.ps1 | iex",
                goose_bin.display()
            )));
            return;
        }
    };

    // Forward goose stderr onto the event stream (keeps logs out of the TTY).
    if let Some(stderr) = child.stderr.take() {
        let t = evt_tx.clone();
        tokio::spawn(async move {
            let mut lines = BufReader::new(stderr).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                if !line.trim().is_empty() {
                    let _ = t.send(UiEvent::Info(format!("goose: {line}")));
                }
            }
        });
    }

    let child_stdin = child.stdin.take().expect("stdin should be piped");
    let child_stdout = child.stdout.take().expect("stdout should be piped");
    let transport = ByteStreams::new(child_stdin.compat_write(), child_stdout.compat());

    // Clones of the event channel for each concurrent ACP handler; the original
    // `evt_tx` stays here for the post-connection lifecycle messages.
    let notify_tx = evt_tx.clone();
    let request_tx = evt_tx.clone();
    let session_tx = evt_tx.clone();

    // Turn-completion detection: goose 1.45's ACP server never replies to the
    // session/prompt request (so `read_to_string` would hang forever). Instead it
    // emits a UsageUpdate after the final message — we watch notifications for it.
    let (turn_sig_tx, turn_end_rx) = tokio::sync::mpsc::unbounded_channel::<TurnSignal>();
    let sig_tx = turn_sig_tx.clone();
    let activity_flag = Arc::new(AtomicBool::new(false));
    let saw_activity = activity_flag.clone();
    // Fired when the session loop ends (no more prompts) — lets us stop the child
    // immediately instead of waiting on goose's (hanging) graceful close handshake.
    let (end_tx, end_rx) = tokio::sync::oneshot::channel::<()>();

    let connect = Client
        .builder()
        .name("copico")
        // Stream agent text chunks, tool calls, and tool status into the UI.
        .on_receive_notification(
            async move |notification: SessionNotification, _cx| {
                match &notification.update {
                    SessionUpdate::AgentMessageChunk(chunk) => {
                        activity_flag.store(true, Ordering::SeqCst);
                        let _ = sig_tx.send(TurnSignal::Activity);
                        if let ContentBlock::Text(text) = &chunk.content {
                            let _ = notify_tx.send(UiEvent::Chunk(text.text.clone()));
                        }
                    }
                    SessionUpdate::AgentThoughtChunk(_) => {
                        activity_flag.store(true, Ordering::SeqCst);
                        let _ = sig_tx.send(TurnSignal::Activity);
                    }
                    SessionUpdate::ToolCall(tool_call) => {
                        activity_flag.store(true, Ordering::SeqCst);
                        let _ = sig_tx.send(TurnSignal::Activity);
                        let _ = notify_tx.send(UiEvent::ToolCall(tool_call.title.clone()));
                    }
                    SessionUpdate::ToolCallUpdate(update) => {
                        activity_flag.store(true, Ordering::SeqCst);
                        let _ = sig_tx.send(TurnSignal::Activity);
                        if let Some(status) = &update.fields.status {
                            let _ = notify_tx.send(UiEvent::ToolStatus(format!("{status:?}")));
                        }
                    }
                    SessionUpdate::UsageUpdate(_) => {
                        // UsageUpdate after agent activity = turn end (goose's marker).
                        if activity_flag.swap(false, Ordering::SeqCst) {
                            let _ = sig_tx.send(TurnSignal::Usage);
                        }
                    }
                    _ => {}
                }
                Ok(())
            },
            agent_client_protocol::on_receive_notification!(),
        )
        // Auto-approve permission requests (the "moderate" posture for a POC).
        .on_receive_request(
            async move |request: RequestPermissionRequest, responder, _cx| {
                let option_id = request.options.first().map(|opt| opt.option_id.clone());
                match option_id {
                    Some(id) => {
                        let _ = request_tx.send(UiEvent::Info(
                            "auto-approving permission request".into(),
                        ));
                        responder.respond(RequestPermissionResponse::new(
                            RequestPermissionOutcome::Selected(SelectedPermissionOutcome::new(id)),
                        ))
                    }
                    None => {
                        let _ = request_tx.send(UiEvent::Info(
                            "permission request has no selectable options; cancelling".into(),
                        ));
                        responder.respond(RequestPermissionResponse::new(
                            RequestPermissionOutcome::Cancelled,
                        ))
                    }
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .connect_with(
            transport,
            async move |cx: ConnectionTo<agent_client_protocol::Agent>| {
                // 1) ACP handshake.
                let init = cx
                    .send_request(InitializeRequest::new(ProtocolVersion::LATEST))
                    .block_task()
                    .await?;
                let _ = session_tx.send(UiEvent::Info(format!(
                    "agent ready: {:?}",
                    init.agent_info
                )));

                // 3) Session loop: send the initial prompt, then keep draining
                //    user prompts from the UI until the channel closes.
                cx.build_session_cwd()?
                    .block_task()
                    .run_until(async move |mut session| {
                        let mut prompt_rx = prompt_rx;
                        let mut turn_end_rx = turn_end_rx;
                        let saw_activity = saw_activity;
                        let end_tx = end_tx;
                        let tx = session_tx;
                        let mut next = initial_prompt;
                        loop {
                            let prompt = if !next.is_empty() {
                                Some(std::mem::take(&mut next))
                            } else {
                                prompt_rx.recv().await
                            };
                            match prompt {
                                None => {
                                    let _ = end_tx.send(());
                                    break;
                                }
                                Some(prompt) => {
                                    saw_activity.store(false, Ordering::SeqCst);
                                    session.send_prompt(&prompt)?;
                                    match wait_turn_done(&mut turn_end_rx, turn_timeout).await {
                                        TurnOutcome::Done => {
                                            let _ = tx.send(UiEvent::TurnDone);
                                        }
                                        TurnOutcome::Timeout => {
                                            let _ = tx.send(UiEvent::Info(format!(
                                                "turn did not finish within {}s — continuing (the agent may still be retrying)",
                                                turn_timeout.as_secs()
                                            )));
                                            let _ = tx.send(UiEvent::TurnDone);
                                        }
                                        TurnOutcome::Closed => {
                                            let _ = tx.send(UiEvent::Info(
                                                "session closed mid-turn".into(),
                                            ));
                                            let _ = tx.send(UiEvent::TurnDone);
                                        }
                                    }
                                }
                            }
                        }
                        Ok(())
                    })
                    .await
            },
        );

    // Deadline for the whole connection (session close can otherwise hang forever).
    let connect_deadline = turn_timeout + Duration::from_secs(60);
    let result = match tokio::time::timeout(connect_deadline, async {
        tokio::select! {
            r = connect => r,
            // Session loop ended (no more prompts): goose's graceful close handshake
            // can hang, so stop the child directly and finish.
            _ = end_rx => {
                let _ = evt_tx.send(UiEvent::Info(
                    "session ended — stopping agent".into(),
                ));
                let _ = child.kill().await;
                let _ = child.wait().await;
                Ok(())
            }
        }
    })
    .await
    {
        Ok(r) => r,
        Err(_) => {
            let _ = evt_tx.send(UiEvent::Info(
                "connection did not close in time — stopping agent".into(),
            ));
            let _ = child.kill().await;
            let _ = child.wait().await;
            return;
        }
    };

    match &result {
        Ok(_) => {
            let _ = evt_tx.send(UiEvent::Info("session closed".into()));
        }
        Err(e) => {
            let _ = evt_tx.send(UiEvent::Fatal(format!("acp error: {e}")));
        }
    }

    let _ = child.kill().await;
    let _ = child.wait().await;
}

