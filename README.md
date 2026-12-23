<div align="center">
  <img src="assets/Ada103iow103.png" width="160" alt="AdaClaw">
  <h1>AdaClaw ⚡</h1>
  <p><strong>A Lightweight and Efficient Personal AI Assistant in Rust</strong></p>
  <p>
    <a href="https://github.com/worldflat21-lang/AdaClaw/actions/workflows/ci.yml">
      <img src="https://github.com/worldflat21-lang/AdaClaw/actions/workflows/ci.yml/badge.svg" alt="CI">
    </a>
    <a href="https://github.com/worldflat21-lang/AdaClaw/releases">
      <img src="https://img.shields.io/github/v/release/worldflat21-lang/AdaClaw?style=flat" alt="Release">
    </a>
    <img src="https://img.shields.io/badge/binary-%3C10MB-brightgreen?style=flat" alt="Binary <10MB">
    <img src="https://img.shields.io/badge/RAM-%3C5MB-brightgreen?style=flat" alt="RAM <5MB">
    <img src="https://img.shields.io/badge/startup-%3C50ms-brightgreen?style=flat" alt="Startup <50ms">
    <img src="https://img.shields.io/badge/license-Apache--2.0-blue?style=flat" alt="Apache 2.0">
    <img src="https://img.shields.io/badge/rust-stable-orange?style=flat" alt="Rust stable">
  </p>
  <p><a href="README.zh.md">中文</a></p>
</div>

AdaClaw is an open-source **Personal AI Assistant**. Packaged as a single Rust binary, it seamlessly connects your LLM of choice to the channels you already use (Telegram, Discord, Slack, DingTalk, Feishu, WeCom, and more), backed by a built-in hybrid memory engine and a 7-layer security system.

You can run it on your own machine, a $10 ARM board, or within a container. It costs nothing beyond the LLM API calls, keeps all your data strictly local, and never phones home.

---

## Architecture

```
 Channels  Telegram · Discord · Slack · DingTalk · Feishu · WeCom · WhatsApp · Webhook · CLI
      │
      ▼
 ┌──────────────────────────────────────────────────┐
 │                 Message Bus                      │
 │      mpsc (point-to-point)  +  broadcast         │
 └───────────┬──────────────────────┬───────────────┘
             │                      │
       ┌─────▼──────┐        ┌──────▼──────┐
       │   Agent    │◄─spawn─│  Sub-Agent  │
       │   Engine   │        │   (async)   │
       └─────┬──────┘        └─────────────┘
             │
  ┌──────────┼─────────────────────┐
  │          │                     │
┌─▼────┐  ┌──▼─────┐  ┌───────────▼──────────────┐
│Memory│  │ Tools  │  │  Security  (7 layers)     │
│ RRF  │  │ + MCP  │  │ net→auth→allowlist→sandbox│
└──────┘  └────────┘  │  →estop→scrub→audit       │
                       └──────────────────────────┘
             │
       ┌─────▼──────┐
       │  Providers │  ReliabilityChain · circuit breaker
       │  OpenAI · Anthropic · DeepSeek · Ollama · …
       └────────────┘
```

---

## Quick Start

```bash
# Linux / macOS — one-line install
curl -fsSL https://raw.githubusercontent.com/worldflat21-lang/AdaClaw/main/scripts/install.sh | bash
adaclaw onboard   # guided wizard: API key → channels → workspace
adaclaw chat
```

```powershell
# Windows
irm https://raw.githubusercontent.com/worldflat21-lang/AdaClaw/main/scripts/install.ps1 | iex
adaclaw onboard
adaclaw chat
```

Build from source:

```bash
git clone https://github.com/worldflat21-lang/AdaClaw.git
cd AdaClaw
cargo build --release
./target/release/adaclaw onboard
```

---

## Installation

| Platform | Method |
|--|--|
| Linux / macOS | `curl -fsSL https://raw.githubusercontent.com/worldflat21-lang/AdaClaw/main/scripts/install.sh \| bash` |
| Windows (PowerShell) | `irm https://raw.githubusercontent.com/worldflat21-lang/AdaClaw/main/scripts/install.ps1 \| iex` |
| macOS Homebrew | `brew tap worldflat21-lang/adaclaw && brew install adaclaw` |
| Any platform | `cargo install --locked --git https://github.com/worldflat21-lang/AdaClaw` |

Pre-compiled binaries for `x86_64`, `aarch64`, and `armv7` (Linux/macOS) are published on each release.

### Docker

Recommended when running with `autonomy_level = "full"`:

```bash
cp config.example.toml config.toml
# Add your API keys to config.toml
docker compose up -d
docker compose logs -f
```

The bundled `docker-compose.yml` is hardened: read-only rootfs, dropped capabilities, `tmpfs /tmp`, port bound to `127.0.0.1`.

---

## Channels

| Channel | Transport | Auth |
|--|--|--|
| **Telegram** | Long-poll + Webhook | HMAC-SHA256 |
| **Discord** | Gateway WebSocket | Bot token |
| **Slack** | Events API Webhook | HMAC-SHA256 + replay guard |
| **DingTalk** | Outgoing Webhook | HMAC-SHA256 |
| **Feishu / Lark** | Event Subscription | Verification token |
| **WhatsApp** | Cloud API Webhook (HTTPS) | HMAC-SHA256 (X-Hub-Signature-256) |
| **WeCom / WeChat Work** | AIBot Webhook | SHA1 + AES-256-CBC |
| **Generic Webhook** | HTTP POST | HMAC-SHA256 (optional) |
| **CLI** | Interactive REPL | Local only |

---

## LLM Providers

| Provider | Models | Notes |
|--|--|--|
| **OpenRouter** | 200+ models | Single key for all models |
| **OpenAI** | GPT-4o, GPT-5, o3, o4-mini, … | Native tools + reasoning models (`developer` role) |
| **Anthropic** | Claude Sonnet 4, Opus 4, … | Native tools + Prompt Caching + Extended Thinking |
| **Google Gemini** | Gemini 2.5 Flash / Pro, … | Native Gemini REST + thinking + vision |
| **Grok (xAI)** | Grok-3, Grok-4, … | OpenAI-compat |
| **DeepSeek** | deepseek-chat, deepseek-reasoner, DeepSeek-V3, DeepSeek-R1, … | Cost-efficient |
| **Ollama** | llama3, qwen3, mistral, … | Native NDJSON streaming — no API key |
| **Qwen (Alibaba)** | qwen3, qwen-max, qwen-plus, … | OpenAI-compat |
| **Kimi (Moonshot)** | kimi-k2.5, kimi-latest, … | OpenAI-compat |
| **GLM (Zhipu)** | glm-4.6, glm-4-flash, … | OpenAI-compat |
| **Mistral · Groq · MiniMax** | — | OpenAI-compat |
| **Any OpenAI-compat** | — | Custom `base_url` |

Model names are sent to the API **as-is**, so any *current* model works without an AdaClaw update — run `adaclaw models --provider <name>` to list a provider's live catalog. Keys can be set in `config.toml` (with `${ENV_VAR}` expansion) or via env vars (`OPENAI_API_KEY`, `ANTHROPIC_API_KEY`, `GEMINI_API_KEY`, `DEEPSEEK_API_KEY`, `DASHSCOPE_API_KEY` for Qwen, `ZAI_API_KEY` for GLM, `MOONSHOT_API_KEY` for Kimi, or `ADACLAW_<NAME>_API_KEY`).

All providers stream output **token-by-token** (Server-Sent Events). `ReliabilityChain` wraps any provider sequence with **exponential backoff + circuit breaker**. If one degrades, the next takes over automatically.

---

## Highlights

### ⚡ Performance & Lightweight

Single Rust binary, no runtime dependencies. RAM footprint < 5 MB, cold-start < 50 ms — runs comfortably on a Raspberry Pi, an old laptop, or a $5 VPS. Compiled with `opt-level = "z"` for maximum size and speed efficiency.

### 🧠 RRF Hybrid Memory (Lightweight Default + Optional Local Vector Tier)

Default builds stay ultra-lightweight with **SQLite FTS5** (`unicode61` + CJK `trigram`) and optional API embeddings (`openai-embed`). For fully offline semantic KNN search, opt in to the local ONNX (`fastembed`, multilingual E5) + `sqlite-vec` tier with `cargo build --release --features local-vector`. Automatic multilingual topic-shift detection prunes stale context before each recall.

### 🌊 Streaming, OpenAI-Compatible API & 👁️ Vision Input

The built-in Gateway exposes standard **OpenAI-compatible endpoints** (`POST /v1/chat/completions` sync & SSE streaming, `GET /v1/models`) alongside `POST /v1/chat/stream` — drop AdaClaw into Open WebUI, Continue, Cursor, or any OpenAI SDK client:

```bash
curl http://127.0.0.1:8080/v1/chat/completions \
  -H "Authorization: Bearer $ADACLAW_BEARER_TOKEN" \
  -H "Content-Type: application/json" \
  -d '{"model":"assistant","stream":true,"messages":[{"role":"user","content":"Hello"}]}'
```

All providers stream **token-by-token** with reasoning/thinking deltas, native tool calling, and per-model vision support over HTTP (`image_url` / `images`), Telegram, or CLI (`/img <path>`).

### 🧠 Modern Agent Harness & Built-in Coding Tools

- **Concurrent Read-Only Tool Batching**: tools declare `ToolAnnotations` (`read_only`, `destructive`, `open_world`); read-only batches execute concurrently while mutating calls stay serialized, with per-tool timeouts and panic isolation.
- **Built-in Workspace Tools**: `file_read`, `file_edit` (exact diff-safe replacement), `file_write` (atomic), `file_list`, `glob`, `grep`, `shell` (sanitized env), `http_request` (SSRF-pinned), and `load_skill` (progressive-disclosure `SKILL.md` loading).
- **Turn-Safe Context Compaction & Doom-Loop Guard**: Tier-0 zero-cost pruning of old bulky tool outputs + Tier-1 model-window-aware rolling summaries that never split `tool_calls`/`tool_result` pairs, plus cross-iteration doom-loop steering and abort.

### 🧩 Modularity & Native Ecosystem Support

#### 🔌 Official Rust MCP SDK (`rmcp`)

[Model Context Protocol](https://modelcontextprotocol.io/) powered by the official Rust `rmcp` SDK over both **stdio** and **Streamable HTTP** transports, Claude Desktop config-compatible, with MCP `ToolAnnotations` mapping and untrusted-content isolation. Any MCP server added to `config.toml` becomes a first-class tool for every agent — plug in GitHub, browser automation, or any database with zero glue code.

#### 📨 Message Bus Decoupling

`mpsc` point-to-point + `broadcast` dual bus. Channels and Agents are fully decoupled — adding a new integration requires zero changes to existing code.

### ⚡ Provider Circuit Breaker

`ReliabilityChain` sequences N providers by priority. On sustained failure the breaker opens (exponential backoff: 1/5/25/60 min), then half-opens to probe recovery. Agents never stall on a dead provider.

### 🛡️ Industrial-Grade Security (7-Layer Defense)

```
Layer 1  Network       Gateway binds 127.0.0.1 by default; SSRF IP pinning + egress allowlist
Layer 2  Auth          Console-only pairing (`POST /v1/pair/exchange`) + Bearer + Webhook HMAC
Layer 3  Allowlist     Per-channel deny-by-default sender whitelist (non-CLI channels)
Layer 4  Approval      ReadOnly / Supervised / Full autonomy; inline approval via Telegram
Layer 5  Filesystem    Workspace isolation + symlink rejection + Landlock LSM (Linux)
Layer 6  Scrubbing     Tool-output & streaming credential scrubbing + untrusted-content isolation
Layer 7  Emergency     4-level estop (KillAll / NetworkKill / DomainBlock / ToolFreeze) + TOTP
```

Rate limiting, ChaCha20-Poly1305 secret storage (with AAD), and JSONL audit log (SIEM-ready) are wired through a unified `SecurityContext`.

### 🏗️ Pluggable Architecture — Swap Anything, Break Nothing

Switch your LLM provider, messaging channel, or memory backend with a single config change — no recompilation, no side effects on other subsystems. Every subsystem (`Provider`, `Channel`, `Memory`, `Tool`, `Observer`, `Tunnel`) is a Rust trait; all 7 library crates — `adaclaw-core`, `adaclaw-providers`, `adaclaw-memory`, `adaclaw-tools`, `adaclaw-channels`, `adaclaw-security`, `adaclaw-server` — are independently versioned and testable.

### 🤝 Multi-Agent Delegation — Parallel Brains, One Conversation

Assign specialized sub-agents to complex tasks. While your orchestrating agent stays responsive in chat, worker agents run file edits, shell commands, or research tasks **in parallel** — all coordinated via config, no custom orchestration code needed.

```toml
[agents.assistant]
provider = "openrouter"
model    = "anthropic/claude-sonnet-4"

[agents.assistant.subagents]
allow = ["coder"]

[agents.coder]
provider    = "anthropic"
model       = "claude-sonnet-4-5"
temperature = 0.2
tools       = ["shell", "file_read", "file_edit", "file_write", "glob", "grep"]
```

`DelegateTool` supports both synchronous (`mode = "sync"`) and asynchronous (`mode = "async"`) sub-agent execution while keeping routing origin pinned to trusted runtime context.

---

## Configuration

Minimal `config.toml` for CLI chat:

```toml
[providers.openrouter]
api_key = "${OPENROUTER_API_KEY}"

[agents.assistant]
provider = "openrouter"
model    = "anthropic/claude-sonnet-4"

[[routing]]
default = true
agent   = "assistant"
```

Run `adaclaw onboard` for the guided wizard, or copy [`config.example.toml`](config.example.toml) for the full annotated reference.

---

## CLI Reference

```
adaclaw [--config <PATH>] <COMMAND>

Commands:
  run      Start daemon (channels + gateway)
  chat     Interactive streaming CLI chat (reuses AgentInstance + memory + skills)
  models   List a provider's live models  [--provider <name>]
  onboard  First-run configuration wizard
  doctor   System health check
  config   Validate / inspect config  (check [--file] | version)
  status   Show daemon status (HTTP, supports Bearer auth)
  stop     Emergency stop or graceful shutdown  [--level | --domain | --clear | --otp | --shutdown]
  skill    Manage skills  (list | install | remove | audit)
  help     Print help
```

---

## Contributing

```bash
git clone https://github.com/worldflat21-lang/AdaClaw.git
cd AdaClaw
cargo test --all
cargo clippy -- -D warnings
```

See [CONTRIBUTING.md](CONTRIBUTING.md) for branch conventions and how to add a new channel, provider, or memory backend.

---

## Troubleshooting

### Windows: Script execution blocked by policy

If you see an error like `running scripts is disabled on this system`, run the following in PowerShell **before** installing:

```powershell
Set-ExecutionPolicy Bypass -Scope Process -Force
irm https://raw.githubusercontent.com/worldflat21-lang/AdaClaw/main/scripts/install.ps1 | iex
```

This sets the execution policy for the current session only — it does not change system-wide settings.

---

## License

[Apache License 2.0](LICENSE)

---

<div align="center">
  <sub>Built with ⚡ Rust · Lightweight & High Performance · Designed for reliability</sub>
</div>
