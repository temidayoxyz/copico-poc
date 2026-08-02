//! copico — a minimal agentic-coding IDE shell in Rust.
//!
//! A ratatui TUI (or `--headless` stream) on top of the Goose agent, driven over
//! the Agent Client Protocol (see `acp.rs`).

mod acp;

use std::collections::BTreeMap;
use std::io::{self, Write};
use std::path::PathBuf;
use std::time::Duration;

use ratatui::crossterm::event::{
    self, Event, KeyCode, KeyEventKind, KeyModifiers, MouseEventKind,
};
use ratatui::layout::{Constraint::Length, Constraint::Min, Layout};
use ratatui::prelude::{Color, Modifier, Position, Style};
use ratatui::text::Line;
use ratatui::widgets::{Block, Paragraph, Wrap};
use ratatui::Frame;
use tokio::sync::mpsc;
use tokio::sync::mpsc::error::TryRecvError;
use tokio::sync::mpsc::UnboundedReceiver;

use acp::{spawn_goose_thread, UiEvent};

const USAGE: &str = "copico — a minimal agentic-coding IDE shell.\n\
\n\
USAGE:\n\
  cargo run -- [options]\n\
\n\
OPTIONS:\n\
  --goose-bin <path>   path to the goose binary (default: $GOOSE_BIN env or \"goose\")\n\
  --workdir  <path>    working directory for the agent (default: current dir)\n\
  --prompt   <text>    run this prompt immediately on startup\n\
  --provider <id>      goose provider to use (default: any already configured)\n\
  --model    <id>      model id to use (default: provider default)\n\
  --openai-host <url>  openAI-compatible base URL (scheme+host, NO /v1 — goose appends\n\
                       /v1/chat/completions), e.g. https://api.deepseek.com or\n\
                       https://integrate.api.nvidia.com  (sets GOOSE_PROVIDER=openai)\n\
  --api-key  <key>     api key for that endpoint (sets OPENAI_API_KEY)\n\
  --config   <path>    provider preset file (default: ./providers.toml)\n\
  --preset   <name>    use a named provider preset from that file\n\
  --list-presets       list preset names and exit\n\
  --turn-timeout <s>   max seconds to wait for a turn before moving on (default: 300)\n\
  --headless           run without a TUI (raw event stream to stdout/stderr)\n\
  --no-stdin           (headless) don't read further prompts from stdin\n\
  --help               print this help\n\
\n\
REQUIRES:\n\
  goose installed and a provider configured (run `goose configure`, or set a key env\n\
  var such as ANTHROPIC_API_KEY / OPENAI_API_KEY).\n\
\n\
Install goose on Windows:\n\
  irm https://raw.githubusercontent.com/block/goose/main/download_cli.ps1 | iex";

#[derive(Default)]
struct Options {
    goose_bin: String,
    workdir: String,
    prompt: String,
    provider: String,
    model: String,
    openai_host: String,
    api_key: String,
    config: String,
    preset: String,
    turn_timeout: u64,
    list_presets: bool,
    preset_key_env: Vec<String>,
    #[allow(dead_code)]
    preset_env: BTreeMap<String, String>,
    headless: bool,
    no_stdin: bool,
    help: bool,
}

fn parse_args(args: &[String]) -> Result<Options, String> {
    let mut o = Options::default();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--goose-bin" => {
                i += 1;
                o.goose_bin = args.get(i).cloned().ok_or("--goose-bin needs a value")?;
            }
            "--workdir" => {
                i += 1;
                o.workdir = args.get(i).cloned().ok_or("--workdir needs a value")?;
            }
            "--prompt" => {
                i += 1;
                o.prompt = args.get(i).cloned().ok_or("--prompt needs a value")?;
            }
            "--provider" => {
                i += 1;
                o.provider = args.get(i).cloned().ok_or("--provider needs a value")?;
            }
            "--model" => {
                i += 1;
                o.model = args.get(i).cloned().ok_or("--model needs a value")?;
            }
            "--openai-host" => {
                i += 1;
                o.openai_host = args.get(i).cloned().ok_or("--openai-host needs a value")?;
            }
            "--api-key" => {
                i += 1;
                o.api_key = args.get(i).cloned().ok_or("--api-key needs a value")?;
            }
            "--config" => {
                i += 1;
                o.config = args.get(i).cloned().ok_or("--config needs a value")?;
            }
            "--preset" => {
                i += 1;
                o.preset = args.get(i).cloned().ok_or("--preset needs a value")?;
            }
            "--list-presets" => o.list_presets = true,
            "--turn-timeout" => {
                i += 1;
                let v = args.get(i).cloned().ok_or("--turn-timeout needs a value")?;
                o.turn_timeout = v
                    .parse()
                    .map_err(|_| format!("--turn-timeout must be a number, got '{v}'"))?;
            }
            "--headless" => o.headless = true,
            "--no-stdin" => o.no_stdin = true,
            "--help" | "-h" => o.help = true,
            other => return Err(format!("unknown argument: {other}")),
        }
        i += 1;
    }
    Ok(o)
}

// ---------- provider presets (providers.toml) ----------

#[derive(serde::Deserialize, Default)]
struct ProvidersFile {
    /// Every top-level `[name]` table in the file is a preset.
    #[serde(flatten)]
    preset: BTreeMap<String, PresetDef>,
}

#[derive(serde::Deserialize, Default, Clone)]
struct PresetDef {
    provider: Option<String>,
    model: Option<String>,
    host: Option<String>,
    base_url: Option<String>,
    key: Option<String>,
    api_key: Option<String>,
    key_env: Option<String>,
    #[serde(default)]
    env: BTreeMap<String, String>,
}

fn config_path(opts: &Options) -> String {
    if opts.config.is_empty() {
        "providers.toml".to_string()
    } else {
        opts.config.clone()
    }
}

fn load_config(path: &str) -> Result<ProvidersFile, Box<dyn std::error::Error>> {
    let content = std::fs::read_to_string(path)
        .map_err(|e| io::Error::other(format!("cannot read config '{path}': {e}")))?;
    toml::from_str(&content)
        .map_err(|e| io::Error::other(format!("invalid TOML in '{path}': {e}")).into())
}

/// Standard env var name a goose provider expects its API key in
/// (used so a literal `key = "..."` in a preset works for built-in providers too).
fn provider_key_env(provider: &str) -> Option<&'static str> {
    match provider {
        "openai" => Some("OPENAI_API_KEY"),
        "anthropic" => Some("ANTHROPIC_API_KEY"),
        "google" => Some("GOOGLE_API_KEY"),
        "openrouter" => Some("OPENROUTER_API_KEY"),
        "groq" => Some("GROQ_API_KEY"),
        "mistral" => Some("MISTRAL_API_KEY"),
        "xai" => Some("XAI_API_KEY"),
        "cerebras" => Some("CEREBRAS_API_KEY"),
        "perplexity" => Some("PERPLEXITY_API_KEY"),
        "ollama" => None,
        _ => None,
    }
}

/// Merge a named preset into `opts`. Empty CLI fields inherit the preset's values,
/// so explicit flags always win — but preset-level extra env vars are always applied.
fn apply_preset(opts: &mut Options, file: &ProvidersFile) -> Result<(), Box<dyn std::error::Error>> {
    let name = opts.preset.clone();
    let def = file.preset.get(&name).ok_or_else(|| {
        let avail = if file.preset.is_empty() {
            "no presets defined".to_string()
        } else {
            file.preset.keys().cloned().collect::<Vec<_>>().join(", ")
        };
        io::Error::other(format!("preset '{name}' not found (available: {avail})"))
    })?;

    let host = def.host.as_deref().or(def.base_url.as_deref());
    if opts.openai_host.is_empty() {
        if let Some(h) = host {
            opts.openai_host = h.to_string();
        }
    }
    if opts.model.is_empty() {
        if let Some(m) = &def.model {
            opts.model = m.clone();
        }
    }
    if opts.provider.is_empty() {
        if let Some(p) = &def.provider {
            opts.provider = p.clone();
        }
    }

    // Key resolution: literal key first, else the key_env env var, else leave to inher. env.
    let key_val = def
        .key
        .as_deref()
        .or(def.api_key.as_deref())
        .map(|k| k.to_string())
        .or_else(|| def.key_env.as_ref().and_then(|e| std::env::var(e).ok()));
    if let Some(env_name) = &def.key_env {
        opts.preset_key_env.push(env_name.clone());
    }

    // OpenAI-compatible presets (host + provider==openai) use OPENAI_API_KEY;
    // anything else (openrouter, google, ...) needs its own key var injected.
    let openai_style = host.is_some() && def.provider.as_deref().map_or(true, |p| p == "openai");
    if let Some(k) = &key_val {
        if openai_style && opts.api_key.is_empty() {
            opts.api_key = k.clone();
        }
        if let Some(env_name) = &def.key_env {
            opts.preset_env.insert(env_name.clone(), k.clone());
        } else if !openai_style {
            // Literal `key = "..."` on a built-in provider: inject it under the
            // provider's standard env var so it works without key_env.
            let provider = def.provider.as_deref().unwrap_or("");
            if let Some(env_name) = provider_key_env(provider) {
                opts.preset_env.insert(env_name.to_string(), k.clone());
            }
        }
    }
    for (k, v) in &def.env {
        opts.preset_env.insert(k.clone(), v.clone());
    }

    Ok(())
}

/// Auto-detect installed Ollama models via `ollama list` (first model wins).
fn detect_ollama_model() -> Result<String, String> {
    let out = std::process::Command::new("ollama")
        .arg("list")
        .output()
        .map_err(|e| format!("cannot run 'ollama list': {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "'ollama list' failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let mut models: Vec<String> = Vec::new();
    for line in text.lines().skip(1) {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        if let Some(name) = line.split_whitespace().next() {
            if !name.eq_ignore_ascii_case("name") {
                models.push(name.to_string());
            }
        }
    }
    if models.is_empty() {
        Err("no models found — run 'ollama pull <model>' first".to_string())
    } else {
        Ok(models[0].clone())
    }
}

/// Find the goose binary:
/// `--goose-bin` flag > `$GOOSE_BIN` env > `goose` on PATH > well-known install dirs.
fn resolve_goose_bin(explicit: &str) -> PathBuf {
    if !explicit.is_empty() {
        return PathBuf::from(explicit);
    }
    if let Ok(p) = std::env::var("GOOSE_BIN") {
        if !p.trim().is_empty() {
            return PathBuf::from(p);
        }
    }
    let exe = if cfg!(windows) { "goose.exe" } else { "goose" };
    if let Ok(path) = std::env::var("PATH") {
        for dir in std::env::split_paths(&path) {
            let candidate = dir.join(exe);
            if candidate.is_file() {
                return candidate;
            }
        }
    }
    let home = std::env::var("USERPROFILE")
        .or_else(|_| std::env::var("HOME"))
        .unwrap_or_default();
    let local_appdata = std::env::var("LOCALAPPDATA").unwrap_or_default();
    // Extracted zip layout and typical install locations.
    let rels: [&[&str]; 4] = [
        &["goose-cli", "goose-package"],
        &[".local", "bin"],
        &["goose"],
        &[".goose", "bin"],
    ];
    for parts in rels {
        let mut p = PathBuf::from(&home);
        for part in parts {
            p.push(part);
        }
        p.push(exe);
        if p.is_file() {
            return p;
        }
    }
    let appdata = PathBuf::from(&local_appdata).join("goose").join(exe);
    if appdata.is_file() {
        return appdata;
    }
    PathBuf::from("goose")
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut opts = match parse_args(&args) {
        Ok(o) => o,
        Err(e) => {
            eprintln!("error: {e}\n\n{USAGE}");
            std::process::exit(2);
        }
    };
    if opts.help {
        println!("{USAGE}");
        return Ok(());
    }

    if opts.list_presets {
        let path = config_path(&opts);
        let file = load_config(&path)?;
        if file.preset.is_empty() {
            println!("no presets defined in '{path}'");
        } else {
            for name in file.preset.keys() {
                println!("{name}");
            }
        }
        return Ok(());
    }

    if !opts.preset.is_empty() {
        let path = config_path(&opts);
        apply_preset(&mut opts, &load_config(&path)?)?;
        // Report whether the preset's key actually resolved — catches the classic
        // mistake of putting a key in `key_env` instead of `key`.
        if !opts.preset_key_env.is_empty() {
            let missing: Vec<String> = opts
                .preset_key_env
                .iter()
                .filter(|e| {
                    std::env::var(e).map(|v| !v.is_empty()).unwrap_or(false) == false
                        && opts
                            .preset_env
                            .get(*e)
                            .map(|v| !v.is_empty())
                            .unwrap_or(false)
                            == false
                })
                .cloned()
                .collect();
            if missing.is_empty() {
                eprintln!("note: preset '{}': API key resolved ✓", opts.preset);
            } else {
                eprintln!(
                    "warning: preset '{}': API key NOT FOUND — env {} is not set and no literal key in providers.toml (auth will fail).\n\
                     Hint: use key = \"...\" with your actual key, or key_env = \"VAR_NAME\" with the env var set.",
                    opts.preset,
                    missing.join(", ")
                );
            }
        }
    }

    // Ollama: when no model was specified, auto-detect from the local server.
    if opts.provider == "ollama" && opts.model.is_empty() {
        match detect_ollama_model() {
            Ok(model) => {
                eprintln!("note: ollama: using local model '{model}'");
                opts.model = model;
            }
            Err(e) => eprintln!("note: ollama model detection failed: {e}"),
        }
    }

    let goose_bin = resolve_goose_bin(&opts.goose_bin);
    if goose_bin.is_absolute() {
        eprintln!("note: using goose binary at {}", goose_bin.display());
    }
    let workdir = if opts.workdir.is_empty() {
        std::env::current_dir()?
    } else {
        PathBuf::from(&opts.workdir)
    };
    if !workdir.is_dir() {
        return Err(io::Error::other(format!(
            "workdir is not a directory: {}",
            workdir.display()
        ))
        .into());
    }

    // Wire up the engine (one ACP background thread shared by both modes).
    let provider = if opts.provider.is_empty() {
        // An OpenAI-compatible host implies the built-in `openai` provider.
        if opts.openai_host.is_empty() {
            None
        } else {
            Some("openai".to_string())
        }
    } else {
        Some(opts.provider.clone())
    };
    let model = if opts.model.is_empty() {
        None
    } else {
        Some(opts.model.clone())
    };
    let openai_host = if opts.openai_host.is_empty() {
        None
    } else {
        Some(opts.openai_host.clone())
    };
    let api_key = if opts.api_key.is_empty() {
        None
    } else {
        Some(opts.api_key.clone())
    };
    let extra_env: Vec<(String, String)> = opts
        .preset_env
        .iter()
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    let turn_timeout = Duration::from_secs(if opts.turn_timeout == 0 {
        300
    } else {
        opts.turn_timeout
    });
    let (evt_tx, mut evt_rx) = mpsc::unbounded_channel::<UiEvent>();
    let (prompt_tx, prompt_rx) = mpsc::channel::<String>(32);
    spawn_goose_thread(
        goose_bin,
        workdir,
        opts.prompt.clone(),
        provider,
        model,
        openai_host,
        api_key,
        extra_env,
        turn_timeout,
        evt_tx,
        prompt_rx,
    );

    if opts.headless {
        run_headless(&mut evt_rx, prompt_tx, opts.no_stdin)
    } else {
        run_tui(
            &mut evt_rx,
            prompt_tx,
            opts.preset.clone(),
            config_path(&opts),
        )
    }
}

// Shared helper: classify an engine event into a display line for the session log.
fn event_line(e: &UiEvent) -> Option<(String, Color)> {
    match e {
        UiEvent::Info(msg) => Some((format!("ℹ {msg}"), Color::DarkGray)),
        UiEvent::Chunk(text) => Some((text.clone(), Color::Reset)),
        UiEvent::ToolCall(title) => Some((format!("🔧 {title}"), Color::Yellow)),
        UiEvent::ToolStatus(status) => Some((format!("   ↳ {status}"), Color::DarkGray)),
        UiEvent::TurnDone => Some(("".into(), Color::Reset)),
        UiEvent::Fatal(msg) => Some((format!("❌ {msg}"), Color::Red)),
    }
}

// ---------- headless mode (also used for automated validation) ----------

fn run_headless(
    evt_rx: &mut UnboundedReceiver<UiEvent>,
    prompt_tx: mpsc::Sender<String>,
    no_stdin: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    use std::io::BufRead;

    // Spawn a thread that pushes stdin lines into the session as prompts.
    if !no_stdin {
        std::thread::spawn(move || {
            let stdin = io::stdin();
            for line in stdin.lock().lines().map_while(Result::ok) {
                if prompt_tx.blocking_send(line).is_err() {
                    break;
                }
            }
        });
    } else {
        // One-shot mode: close the prompt channel now so the session ends
        // right after the initial turn completes.
        drop(prompt_tx);
    }

    loop {
        match evt_rx.blocking_recv() {
            None => break,
            Some(e) => match e {
                UiEvent::Chunk(text) => {
                    print!("{text}");
                    io::stdout().flush()?;
                }
                UiEvent::Fatal(msg) => {
                    eprintln!("❌ {msg}");
                    std::process::exit(1);
                }
                other => {
                    if let Some((line, _)) = event_line(&other) {
                        eprintln!("{line}");
                    }
                }
            },
        }
    }
    Ok(())
}

// ---------- ratatui mode ----------

/// Editable prompt text with a cursor (always ready to type).
struct Input {
    text: String,
    cursor: usize,
}

impl Input {
    fn new() -> Self {
        Self { text: String::new(), cursor: 0 }
    }
    fn insert_char(&mut self, ch: char) {
        self.text.insert(self.cursor, ch);
        self.cursor += 1;
    }
    fn backspace(&mut self) {
        if self.cursor > 0 {
            self.cursor -= 1;
            self.text.remove(self.cursor);
        }
    }
    fn delete(&mut self) {
        if self.cursor < self.text.len() {
            self.text.remove(self.cursor);
        }
    }
    fn clear(&mut self) {
        self.text.clear();
        self.cursor = 0;
    }
}

/// Light Markdown cleanup for assistant text: strip `**`/`*` emphasis and
/// `#` heading markers so replies read cleanly in the terminal.
fn clean_md(line: &str) -> String {
    let mut s = line.to_string();
    s = s.replace("**", "");
    if s.starts_with('#') {
        s = s.trim_start_matches('#').trim_start().to_string();
    }
    let trimmed = s.trim_start();
    if let Some(rest) = trimmed.strip_prefix("* ") {
        let indent = &s[..s.len() - trimmed.len()];
        s = format!("{indent}• {rest}");
    }
    s
}

fn run_tui(
    evt_rx: &mut UnboundedReceiver<UiEvent>,
    prompt_tx: mpsc::Sender<String>,
    preset: String,
    cfg_path: String,
) -> Result<(), Box<dyn std::error::Error>> {
    let mut terminal = ratatui::init();
    let mut log: Vec<(String, Color)> = Vec::new();
    let mut scroll: usize = 0; // 0 = stick to bottom
    let mut input = Input::new();
    let mut pending = String::new(); // assistant text being assembled from streamed chunks
    let mut busy = false;
    let mut app_quit = false;

    while !app_quit {
        // Drain every pending engine event each frame.
        loop {
            match evt_rx.try_recv() {
                Ok(UiEvent::Chunk(text)) => {
                    // Buffer streamed fragments; only break lines on real newlines,
                    // so word-per-chunk replies render as paragraphs, not word-per-line.
                    pending.push_str(&text);
                    loop {
                        let idx = match pending.find('\n') {
                            Some(i) => i,
                            None => break,
                        };
                        let line: String = pending.drain(..=idx).collect();
                        let line = line.trim_end_matches(['\n', '\r']);
                        if !line.is_empty() {
                            log.push((clean_md(line), Color::Green));
                        }
                    }
                }
                Ok(e) => {
                    if matches!(e, UiEvent::TurnDone | UiEvent::Fatal(_)) {
                        flush_assistant(&mut pending, &mut log);
                        busy = false;
                    }
                    if let Some((line, color)) = event_line(&e) {
                        if !line.is_empty() {
                            log.push((line, color));
                        }
                    }
                }
                Err(TryRecvError::Empty) | Err(TryRecvError::Disconnected) => break,
            }
        }

        terminal.draw(|f| draw_ui(f, &log, scroll, &input, busy, &preset))?;

        // Hard cap on retained log lines (avoid unbounded growth on long sessions).
        if log.len() > 100_000 {
            log.drain(0..50_000);
        }
        let log_len = log.len();

        // Block (up to 70ms) for the next terminal event.
        if event::poll(Duration::from_millis(70))? {
            let ev = event::read()?;
            match ev {
                Event::Key(k) if k.kind == KeyEventKind::Press => {
                    match (k.code, k.modifiers) {
                        (KeyCode::Char('c'), KeyModifiers::CONTROL) => app_quit = true,
                        (KeyCode::Esc, _) => {
                            if input.text.is_empty() {
                                app_quit = true;
                            } else {
                                input.clear();
                            }
                        }
                        (KeyCode::Enter, _) => {
                            let cmd = std::mem::take(&mut input.text);
                            input.cursor = 0;
                            scroll = 0;
                            if cmd.trim().is_empty() {
                                continue;
                            }
                            flush_assistant(&mut pending, &mut log);
                            if let Some(slash_cmd) = cmd.strip_prefix('/') {
                                run_command(slash_cmd, &mut log, &cfg_path);
                            } else {
                                log.push((format!("You: {cmd}"), Color::LightCyan));
                                busy = true;
                                let _ = prompt_tx.blocking_send(cmd);
                            }
                        }
                        (KeyCode::Backspace, _) => input.backspace(),
                        (KeyCode::Delete, _) => input.delete(),
                        (KeyCode::Left, _) => input.cursor = input.cursor.saturating_sub(1),
                        (KeyCode::Right, _) => {
                            input.cursor = (input.cursor + 1).min(input.text.len());
                        }
                        (KeyCode::Home, _) => input.cursor = 0,
                        (KeyCode::End, _) => input.cursor = input.text.len(),
                        (KeyCode::PageUp, _) => {
                            scroll = (scroll + 10).min(log_len);
                        }
                        (KeyCode::PageDown, _) => {
                            scroll = scroll.saturating_sub(10);
                        }
                        (KeyCode::Char(ch), _) => input.insert_char(ch),
                        _ => {}
                    }
                }
                Event::Mouse(m) => match m.kind {
                    MouseEventKind::ScrollUp => scroll = (scroll + 3).min(log_len),
                    MouseEventKind::ScrollDown => scroll = scroll.saturating_sub(3),
                    _ => {}
                },
                _ => {}
            }
        }
    }

    ratatui::restore();
    Ok(())
}

/// Flush any partial assistant text into the log.
fn flush_assistant(pending: &mut String, log: &mut Vec<(String, Color)>) {
    if !pending.is_empty() {
        for line in pending.split('\n') {
            if !line.is_empty() {
                log.push((clean_md(line), Color::Green));
            }
        }
        pending.clear();
    }
}

/// Handle in-TUI slash commands (`/preset`, `/help`, `/quit`).
fn run_command(cmd: &str, log: &mut Vec<(String, Color)>, cfg_path: &str) {
    let mut parts = cmd.split_whitespace();
    let name = parts.next().unwrap_or("");
    if name.is_empty() {
        log.push((
            "empty command — try /preset, /help, or /quit, or just type your prompt".into(),
            Color::Yellow,
        ));
        return;
    }
    match name {
        "quit" | "q" | "exit" => {
            log.push(("press Ctrl+C, or Esc with an empty prompt, to quit".into(), Color::Yellow));
        }
        "preset" | "presets" => {
            if let Some(target) = parts.next() {
                log.push((
                    format!(
                        "preset '{target}': presets apply at startup — quit (q) and run with --preset {target}"
                    ),
                    Color::Yellow,
                ));
                return;
            }
            match load_config(cfg_path) {
                Ok(file) => {
                    if file.preset.is_empty() {
                        log.push((format!("no presets defined in '{cfg_path}'"), Color::Yellow));
                    } else {
                        log.push((format!("presets in '{cfg_path}':"), Color::Cyan));
                        for p in file.preset.keys() {
                            log.push((format!("  {p}"), Color::Green));
                        }
                        log.push((
                            "switch: quit (q), then run with --preset <name>".into(),
                            Color::DarkGray,
                        ));
                    }
                }
                Err(e) => log.push((format!("cannot load '{cfg_path}': {e}"), Color::Red)),
            }
        }
        "help" => {
            for line in [
                "commands:  /preset (list)  /preset <name> (hint)  /help  /quit",
                "keys:  type anywhere — Enter sends  |  ←/→/Home/End edit  |  Esc clears (or quits when empty)  |  PgUp/PgDn & wheel = scroll  |  Ctrl+C = quit",
            ] {
                log.push((line.into(), Color::Cyan));
            }
        }
        other => log.push((
            format!("unknown command '/{other}' — try /help"),
            Color::Red,
        )),
    }
}

fn draw_ui(
    f: &mut Frame,
    log: &[(String, Color)],
    scroll: usize,
    input: &Input,
    busy: bool,
    preset: &str,
) {
    let area = f.area();
    let chunks = Layout::vertical([Length(1), Min(0), Length(3)]).split(area);
    let log_area = chunks[1];

    // Status/title bar.
    let preset_disp = if preset.is_empty() { "(default)" } else { preset };
    let status = if busy {
        format!("⏳ agent at work…  |  preset: {preset_disp}")
    } else {
        format!(
            "copico  |  preset: {preset_disp}  |  type to chat, Enter sends  |  /preset: list  |  PgUp/PgDn & wheel: scroll  |  Esc: clear/quit  |  Ctrl+C: quit"
        )
    };
    let status_color = if busy { Color::Cyan } else { Color::Green };
    f.render_widget(
        Paragraph::new(status)
            .style(Style::default().fg(status_color).add_modifier(Modifier::BOLD)),
        chunks[0],
    );

    // Session log: `scroll == 0` sticks to the newest lines.
    let lines: Vec<Line> = log
        .iter()
        .map(|(s, c)| Line::styled(s.clone(), Style::default().fg(*c)))
        .collect();
    let total = lines.len();
    let window_bottom = total.saturating_sub(scroll);
    let top = window_bottom.saturating_sub(log_area.height as usize);
    let p = Paragraph::new(lines)
        .block(
            Block::bordered()
                .title(" session log — agent events stream here ")
                .border_style(Style::default().fg(Color::DarkGray)),
        )
        .wrap(Wrap { trim: false })
        .scroll((top.min(u16::MAX as usize) as u16, 0));
    f.render_widget(p, log_area);

    // Prompt input bar — always ready to type.
    f.render_widget(
        Paragraph::new(format!("> {}", input.text))
            .block(Block::bordered().title(" prompt "))
            .style(Style::default().fg(Color::Cyan).add_modifier(Modifier::BOLD)),
        chunks[2],
    );
    let x = chunks[2].x + 1 + 2 + input.cursor as u16;
    f.set_cursor_position(Position::new(
        x.min(chunks[2].x + chunks[2].width.saturating_sub(2)),
        chunks[2].y + 1,
    ));
}



