# Copico — API keys cheat sheet

Every preset, its provider, the key it needs, and where to get one.

## The presets & their keys

| Preset | Provider | Default model | Key env var | Get a key |
|---|---|---|---|---|
| `openai` | OpenAI | (goose default) | `OPENAI_API_KEY` | https://platform.openai.com/api-keys |
| `anthropic` | Anthropic | (goose default) | `ANTHROPIC_API_KEY` | https://console.anthropic.com |
| `nvidia` | NVIDIA (NIM) | `minimaxai/minimax-m3` | `NVIDIA_API_KEY` | https://build.nvidia.com → API (free credits) |
| `deepseek` | DeepSeek | `deepseek-v4-flash` | `DEEPSEEK_API_KEY` | https://platform.deepseek.com |
| `deepseek-pro` | DeepSeek | `deepseek-v4-pro` | `DEEPSEEK_API_KEY` | same as above |
| `openrouter` | OpenRouter | `openrouter/free` | `OPENROUTER_API_KEY` | https://openrouter.ai/keys |
| `gemini` | Google Gemini | `gemini-2.5-pro` | `GOOGLE_API_KEY` | https://aistudio.google.com/app/apikey |
| `groq` | Groq | `llama-3.3-70b-versatile` | `GROQ_API_KEY` | https://console.groq.com/keys |
| `ollama` | Ollama (local) | auto-detected | *(none)* | no key — just `ollama pull <model>` |
| `local` | Any local OpenAI-compatible server | `qwen3-32b` | *(none)* | no key (or set one if your server needs it) |

(`nim` still works as an alias for `nvidia`.)

## The three ways to store a key — and whether you must re-enter it

### 1. Temporary env var — ❌ re-enter every new terminal window
```powershell
$env:DEEPSEEK_API_KEY = "sk-..."
```
Works only in the window you typed it in. Close the window → gone.

### 2. Permanent env var — ✅ enter ONCE, forever
```powershell
[Environment]::SetEnvironmentVariable("DEEPSEEK_API_KEY", "sk-...", "User")
```
Saved in Windows itself. Survives reboots and applies to **every** future terminal window.
Do this once per key, then never type it again (until you change the key).

### 3. In `providers.toml` — ✅ enter ONCE, forever
```toml
[deepseek]
provider = "openai"
host = "https://api.deepseek.com"
model = "deepseek-v4-flash"
key = "sk-..."          # literal key, saved in the file
```
Copico reads it every launch. Works for built-in providers too (e.g. `key = "AIza..."` under `[gemini]` is injected as `GOOGLE_API_KEY` automatically). The file is gitignored so it won't be committed.

## Quick answers

- **Do I need to enter keys again next time?**
  - With method 1 (temporary `$env:`): **yes**, every new window.
  - With method 2 or 3: **no** — once, forever.
- **Which should I use?** Method 2 for keys you use everywhere; method 3 if you want keys scoped to Copico only. Method 1 is only for quick experiments.
- **No keys at all?** Use `--preset ollama` (local, free, offline) or `--preset openrouter` with its free tier.
