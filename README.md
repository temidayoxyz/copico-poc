# copico

A minimal **agentic-coding IDE shell in Rust**, using [Goose](https://github.com/block/goose) as the agent engine over the **Agent Client Protocol (ACP)** — the same integration path as the official `goose-sdk` example.

> 🔑 **API keys:** see [keys.md](keys.md) — every preset, its key env var, where to get one, and how to store keys permanently.

No Cline-style engine exists as a portable Rust library, so this POC demonstrates the realistic architecture: write the *shell* in Rust, drive a battle-tested agent binary through a standard protocol.

```
your TUI shell (ratatui)  <->  ACP client (src/acp.rs)  <->  `goose acp` subprocess
    ├─ streams agent text / tool calls / status
    └─ forwards prompts + auto-approves permissions
```

## Prerequisites

- Rust toolchain (`rustup`)
- **Goose CLI** installed and configured:

  ```powershell
  irm https://raw.githubusercontent.com/block/goose/main/download_cli.ps1 | iex
  goose configure      # or set e.g. $env:ANTHROPIC_API_KEY
  ```

## Run

```powershell
# TUI (interactive shell)
cargo run

# TUI with an immediate first prompt
cargo run -- --prompt "rewrite the README of this repo"

# Headless / scriptable (streams events to stdout; reads more prompts from stdin)
cargo run -- --headless --prompt "explain this repo in 3 bullets"

# Headless one-shot (no stdin listener) — great for automated validation/CI
cargo run -- --headless --no-stdin --prompt "say hi"

# Full control of the agent's provider/model (no global `goose configure` needed)
$env:OPENAI_API_KEY = "sk-..."
cargo run -- --provider openai --model gpt-4o-mini --prompt "explain this repo"

# Any OpenAI-compatible endpoint — NVIDIA NIM, DeepSeek, vLLM, OpenRouter-style gateways
# NOTE: give the base URL WITHOUT the trailing /v1 — goose appends /v1/chat/completions itself.
cargo run -- --openai-host https://integrate.api.nvidia.com --api-key "nvapi-..." --model minimaxai/minimax-m3 --prompt "..."
cargo run -- --openai-host https://api.deepseek.com --api-key "sk-..." --model deepseek-v4-flash --prompt "..."
cargo run -- --openai-host http://localhost:8000 --model my-model --prompt "..."   # local vLLM, no key
```

### Options

| Flag | Meaning |
|---|---|
| `--goose-bin <path>` | path to the goose binary. **Auto-detected if omitted**: `--goose-bin` flag → `GOOSE_BIN` env → `goose` on PATH → common install folders (incl. `~\goose-cli\goose-package\goose.exe` and `~\.local\bin\goose.exe`) |
| `--workdir <path>` | directory the agent works in (default: current dir) |
| `--prompt <text>` | run this prompt immediately on startup |
| `--provider <id>` | goose provider to use (passed to the child as `GOOSE_PROVIDER`; e.g. `openai`, `anthropic`, `ollama`) |
| `--model <id>` | model to use (passed to the child as `GOOSE_MODEL`) |
| `--openai-host <url>` | OpenAI-compatible base URL — sets `OPENAI_HOST` and implies `--provider openai`. Give the **scheme + host only** (no trailing `/v1`): goose appends `/v1/chat/completions`. Works with **NVIDIA NIM**, **DeepSeek**, **vLLM**, gateways, etc. |
| `--api-key <key>` | API key for that endpoint — sets `OPENAI_API_KEY` on the child (e.g. `nvapi-...`, `sk-...`) |
| `--turn-timeout <s>` | max seconds to wait for a turn before moving on (default: 300) — keeps the UI responsive when the agent hangs on retries |
| `--headless` | skip the TUI, stream to stdout/stderr |
| `--no-stdin` | (headless) don't listen for prompts on stdin (session ends after the first turn) |

### TUI keys & commands

- `/` or `Enter` — compose a prompt (Enter sends, Esc cancels)
- `/preset` — list available presets in the session log; `/preset <name>` shows how to switch
- `/help` — list commands; `/quit` — quit
- `PgUp` / `PgDn`, mouse wheel — scroll the session log
- `q` or `Ctrl+C` — quit

The status bar shows the active preset and a spinner while the agent is working.

## Provider presets (`providers.toml`)

Save named presets and switch with `--preset <name>` — CLI flags always win over preset values.

```toml
# providers.toml  (see providers.toml.example for the full template)
[openai]                    # built-in provider
provider = "openai"
key_env = "OPENAI_API_KEY"

[anthropic]                 # built-in provider
provider = "anthropic"
key_env = "ANTHROPIC_API_KEY"

[deepseek]                  # OpenAI-compatible (model ids verified Aug 2026)
provider = "openai"
host = "https://api.deepseek.com"
model = "deepseek-v4-flash"     # or deepseek-v4-pro (thinking tier)
key_env = "DEEPSEEK_API_KEY"

[nvidia]                    # NVIDIA's model API (aka NIM), OpenAI-compatible
provider = "openai"
host = "https://integrate.api.nvidia.com"
model = "minimaxai/minimax-m3"  # override with: --preset nvidia --model meta/llama-3.3-70b-instruct
key_env = "NVIDIA_API_KEY"

[openrouter]                # built-in provider; "openrouter/free" = free-tier routing
provider = "openrouter"
model = "openrouter/free"       # or "openrouter/auto", or "<model>:free"
key_env = "OPENROUTER_API_KEY"

[ollama]                    # local models; no model = auto-detect from `ollama list`
provider = "ollama"
env = { OLLAMA_HOST = "http://localhost:11434" }
```

```powershell
cargo run -- --list-presets                    # list available presets
cargo run -- --preset deepseek --prompt "..."  # keys come from your env vars
cargo run -- --preset nvidia --model meta/llama-3.3-70b-instruct   # CLI overrides preset
cargo run -- --config my-providers.toml --preset deepseek
```

Preset fields: `provider`, `model`, `host` (or `base_url`), `key` / `api_key` (literal) or `key_env` (env var name), and `env` (extra vars passed to the goose child — e.g. `OPENAI_CUSTOM_HEADERS`, `OLLAMA_HOST`).

## Architecture

Everything interesting lives in `src/acp.rs`:

1. Spawns `goose acp` as a subprocess (stdio transport, like the official example).
2. Handles the ACP handshake (`InitializeRequest`), creating a **session** in `--workdir`.
3. Subscribes to notifications: agent **text chunks**, **tool calls**, and **tool status** are pushed into an unbounded channel as `UiEvent`s (so the UI never blocks the protocol loop).
4. Answers **permission requests** by auto-approving (a "moderate trust" posture — the natural next step is a real approval UI).
5. `run_until` keeps the session alive, draining prompts from a bounded channel sent by the UI.

`src/main.rs` is two shells over the same engine: a **ratatui TUI** and a **headless** mode used for the same drop-in validation.

## Roadmap from here (what an "IDE shell" needs next)

- [ ] Real permission UI (ask/allow/deny per tool) instead of auto-approve
- [ ] File/diff viewer pane driven by `ToolCall` params (`write`, `patch`, `edit`)
- [ ] Turn-by-turn undo/checkpoint (goose `ToolCallUpdate` → checkpoint restore)
- [ ] Attach MCP extensions from the UI (developer + filesystem + browser)
- [ ] Multi-window: session switcher, model picker, artifacts
- [ ] Editor pane via `tui-textarea` + tree-sitter/tower-lsp for completion & diagnostics

## Notes

- goose-sdk currently provides ACP **wire types** + bindings; the client runtime used here is `agent-client-protocol` (same crate family the official example uses).
- Changing providers/models can be done inside goose (`/model`), or externally via `goose configure`.
