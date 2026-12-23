<div align="center">
  <img src="assets/Ada103iow103.png" width="160" alt="AdaClaw">
  <h1>AdaClaw ⚡</h1>
  <p><strong>轻量高效的 Rust AI 个人助手</strong></p>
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
  <p><a href="README.md">English</a></p>
</div>

AdaClaw 是一款开源的**轻量高效 AI 个人助手**。它打包为一个极简的 Rust 二进制文件，将你选择的大模型与你日常使用的渠道（Telegram、Discord、Slack、钉钉、飞书、企业微信等）无缝连接，并内置了混合记忆引擎和 7 层安全防护体系。

你可以将它部署在个人电脑、树莓派或 Docker 容器中。除了大模型 API 自身的调用费用外，没有任何额外开销；所有数据完全保存在本地，绝不向外回传。

---

## 整体架构

```
 渠道层  Telegram · Discord · Slack · 钉钉 · 飞书 · 企业微信 · WhatsApp · Webhook · CLI
      │
      ▼
 ┌──────────────────────────────────────────────────┐
 │                 Message Bus                      │
 │      mpsc（点对点）  +  broadcast（广播）          │
 └───────────┬──────────────────────┬───────────────┘
             │                      │
       ┌─────▼──────┐        ┌──────▼──────┐
       │   Agent    │◄─派发──│  Sub-Agent  │
       │   Engine   │        │  （异步）    │
       └─────┬──────┘        └─────────────┘
             │
  ┌──────────┼─────────────────────┐
  │          │                     │
┌─▼────┐  ┌──▼─────┐  ┌───────────▼──────────────┐
│Memory│  │ Tools  │  │  Security Layer（7 层）    │
│ RRF  │  │ + MCP  │  │ 网络→鉴权→白名单→沙箱      │
└──────┘  └────────┘  │  →estop→脱敏→审计          │
                       └──────────────────────────┘
             │
       ┌─────▼──────┐
       │  Providers │  ReliabilityChain · circuit breaker
       │  OpenAI · Anthropic · DeepSeek · Ollama · …
       └────────────┘
```

---

## 快速开始

```bash
# Linux / macOS — 一行安装
curl -fsSL https://raw.githubusercontent.com/worldflat21-lang/AdaClaw/main/scripts/install.sh | bash
adaclaw onboard   # 交互式向导：API Key → 渠道 → 工作区
adaclaw chat
```

```powershell
# Windows
irm https://raw.githubusercontent.com/worldflat21-lang/AdaClaw/main/scripts/install.ps1 | iex
adaclaw onboard
adaclaw chat
```

从源码构建：

```bash
git clone https://github.com/worldflat21-lang/AdaClaw.git
cd AdaClaw
cargo build --release
./target/release/adaclaw onboard
```

---

## 安装方式

| 平台 | 安装方式 |
|--|--|
| Linux / macOS | `curl -fsSL https://raw.githubusercontent.com/worldflat21-lang/AdaClaw/main/scripts/install.sh \| bash` |
| Windows（PowerShell） | `irm https://raw.githubusercontent.com/worldflat21-lang/AdaClaw/main/scripts/install.ps1 \| iex` |
| macOS Homebrew | `brew tap worldflat21-lang/adaclaw && brew install adaclaw` |
| 任意平台 | `cargo install --locked --git https://github.com/worldflat21-lang/AdaClaw` |

每个 Release 发布 `x86_64`、`aarch64`（ARM64）、`armv7` 预编译二进制，支持 Linux、macOS 及树莓派。

### Docker

在 `autonomy_level = "full"` 场景下推荐使用 Docker：

```bash
cp config.example.toml config.toml
# 填入 API Key 等配置项
docker compose up -d
docker compose logs -f
```

内置 `docker-compose.yml` 已加固：只读根文件系统、降权（`cap_drop=ALL`）、`tmpfs /tmp`、仅监听 `127.0.0.1`。

---

## 渠道接入

| 渠道 | 传输方式 | 鉴权 |
|--|--|--|
| **Telegram** | 长轮询 + Webhook | HMAC-SHA256 |
| **Discord** | Gateway WebSocket | Bot token |
| **Slack** | Events API Webhook | HMAC-SHA256 + 重放保护 |
| **钉钉（DingTalk）** | Outgoing Webhook | HMAC-SHA256 |
| **飞书 / Lark** | 事件订阅 | Verification token |
| **WhatsApp** | Cloud API Webhook（HTTPS）| HMAC-SHA256（X-Hub-Signature-256）|
| **企业微信（WeCom）** | AIBot Webhook | SHA1 + AES-256-CBC |
| **通用 Webhook** | HTTP POST | HMAC-SHA256（可选） |
| **CLI** | 交互式 REPL | 仅本地 |

---

## 接入大模型

| Provider | 模型 | 说明 |
|--|--|--|
| **OpenRouter** | 200+ 模型 | 单 Key 接入所有模型 |
| **OpenAI** | GPT-4o, GPT-5, o3, o4-mini, … | 原生工具调用 + 推理模型（`developer` 角色） |
| **Anthropic** | Claude Sonnet 4, Opus 4, … | 原生工具调用 + Prompt Caching + Extended Thinking |
| **Google Gemini** | Gemini 2.5 Flash / Pro, … | 原生 Gemini REST + 思维链 + 视觉 |
| **Grok（xAI）** | Grok-3, Grok-4, … | OpenAI 兼容 |
| **DeepSeek** | deepseek-chat, deepseek-reasoner, DeepSeek-V3, DeepSeek-R1, … | 性价比高 |
| **Ollama** | llama3, qwen3, mistral, … | 原生 NDJSON 流式，无需 API Key |
| **通义千问（Qwen）** | qwen3, qwen-max, qwen-plus, … | OpenAI 兼容 |
| **Kimi（Moonshot）** | kimi-k2.5, kimi-latest, … | OpenAI 兼容 |
| **智谱 GLM** | glm-4.6, glm-4-flash, … | OpenAI 兼容 |
| **Mistral · Groq · MiniMax** | — | OpenAI 兼容 |
| **任意 OpenAI 兼容端点** | — | 自定义 `base_url` |

模型名**原样**发给 API，所以任意当前模型都能直接用、无需更新 AdaClaw——用 `adaclaw models --provider <name>` 可列出某 Provider 的实时模型清单。Key 可写在 `config.toml`（支持 `${ENV_VAR}` 展开），也可用环境变量（`OPENAI_API_KEY`、`ANTHROPIC_API_KEY`、`GEMINI_API_KEY`、`DEEPSEEK_API_KEY`、Qwen 用 `DASHSCOPE_API_KEY`、GLM 用 `ZAI_API_KEY`、Kimi 用 `MOONSHOT_API_KEY`，或 `ADACLAW_<NAME>_API_KEY`）。

所有 Provider 都支持**逐 token 流式输出**（Server-Sent Events）。`ReliabilityChain` 对任意 Provider 序列提供**指数退避 + circuit breaker**：某个 Provider 故障时自动切换到下一个，退避节奏为 1/5/25/60 分钟。

---

## 核心特性

### ⚡ 极致的性能与轻量化

单个 Rust 二进制文件，无任何运行时依赖。内存占用 < 5 MB，冷启动 < 50 ms——树莓派、旧笔记本、5 美元 VPS 均可流畅运行。使用 `opt-level = "z"` 编译，兼顾体积与性能。

### 🧠 RRF 混合记忆（默认极轻量 + 可选本地向量档位）

默认构建保持极轻量：**SQLite FTS5**（`unicode61` + 中日韩 `trigram` 双索引）+ 可选远程 API Embedding（`openai-embed`）。如需纯离线本地语义检索，可通过 `cargo build --release --features local-vector` 显式启用本地 ONNX（`fastembed` 多语言 E5）+ `sqlite-vec` 档位。内置支持中文分词的话题切换检测，在每次 recall 前自动裁剪无关上下文。

### 🌊 流式输出、OpenAI 兼容端点 & 👁️ 视觉输入

内置 Gateway 提供标准 **OpenAI 兼容接口**（`POST /v1/chat/completions` 同步与 SSE 流式、`GET /v1/models`）及 `POST /v1/chat/stream`，可直接接入 Open WebUI、Continue、Cursor 或任意 OpenAI SDK 客户端：

```bash
curl http://127.0.0.1:8080/v1/chat/completions \
  -H "Authorization: Bearer $ADACLAW_BEARER_TOKEN" \
  -H "Content-Type: application/json" \
  -d '{"model":"assistant","stream":true,"messages":[{"role":"user","content":"你好"}]}'
```

全系 Provider 支持**逐 token 流式输出**（含思维链 delta）、原生工具调用与模型级视觉能力检测，支持通过 HTTP（`image_url` / `images`）、Telegram 或 CLI（`/img <path>`）传入图片。

### 🧠 现代化 Agent 内核与内置代码工具

- **只读工具并发批处理**：所有工具声明 `ToolAnnotations`（`read_only` / `destructive` / `open_world`），只读工具并发执行、变更工具严格串行，并带单工具超时与 panic 隔离。
- **开箱即用的工作区工具集**：`file_read`、`file_edit`（精确替换）、`file_write`（原子写入）、`file_list`、`glob`、`grep`、`shell`（环境清洗）、`http_request`（SSRF 连接钉扎）以及 `load_skill`（渐进式按需加载 `SKILL.md`）。
- **Turn 边界安全压缩 & 死循环熔断**：Tier-0 零成本裁剪旧工具输出 + Tier-1 模型窗口感知滚动摘要（绝不拆散 `tool_calls`/`tool_result` 配对），内置跨轮次 Doom-loop 引导与中止。

### 🧩 模块化与原生生态支持

#### 🔌 基于官方 Rust MCP SDK（`rmcp`）

基于官方 Rust `rmcp` SDK 实现 [Model Context Protocol](https://modelcontextprotocol.io/)，完整支持 **stdio** 与 **Streamable HTTP** 传输层（兼容 Claude Desktop 配置格式），并映射 MCP `ToolAnnotations`（只读/并发安全属性）及非信任输出隔离。在 `config.toml` 加入任意 MCP Server，即可让 Agent 直接操作 GitHub、浏览器或数据库。

#### 📨 Message Bus 解耦

`mpsc`（点对点）+ `broadcast`（广播）双总线。Channel 与 Agent 完全独立——接入新渠道或新 Agent，不需要改动任何已有代码。

### ⚡ Provider Circuit Breaker

`ReliabilityChain` 按优先级串联多个 Provider。持续失败后断路器打开（指数退避），随后半开探测恢复。Agent 不会因为单个 Provider 宕机而卡死。

### 🛡️ 工业级安全防御（7 层）

```
第 1 层  网络边界    Gateway 默认绑定 127.0.0.1；SSRF 连接时 IP 钉扎 + 出口域名白名单
第 2 层  身份鉴权    本地控制台配对码（POST /v1/pair/exchange）+ Bearer + Webhook HMAC
第 3 层  用户白名单  非 CLI 渠道默认拒绝陌生发送者（Deny-by-default）
第 4 层  工具授权    ReadOnly / Supervised / Full 三级自治；支持 Telegram inline 审批
第 5 层  文件系统    工作区隔离 + 符号链接拒绝 + Landlock LSM（Linux）
第 6 层  输出脱敏    工具输出与流式响应凭据脱敏 + 非信任外部内容隔离标签
第 7 层  紧急停止    4 级 estop（KillAll / NetworkKill / DomainBlock / ToolFreeze）+ TOTP
```

此外：请求速率限制、ChaCha20-Poly1305（支持 AAD）密钥存储、JSONL 审计日志（可对接 SIEM）通过统一的 `SecurityContext` 接入运行时。

### 🏗️ 可拔插架构——换任何部分，不影响其他

一行配置切换大模型供应商、消息渠道或记忆后端——无需重新编译，不影响其他任何子系统。每个子系统（`Provider`、`Channel`、`Memory`、`Tool`、`Observer`、`Tunnel`）均为 Rust Trait，全部 7 个核心库 crate——`adaclaw-core`、`adaclaw-providers`、`adaclaw-memory`、`adaclaw-tools`、`adaclaw-channels`、`adaclaw-security`、`adaclaw-server`——独立版本管理、独立测试。

### 🤝 Multi-Agent 委托——并行大脑，统一对话

将复杂任务分配给专职 Sub-Agent。主 Agent 始终保持对话响应，工作 Agent 在后台**并行**执行文件操作、Shell 命令或调研任务——全部通过配置文件协调，无需编写任何编排代码。

```toml
[agents.assistant]
provider = "openrouter"
model    = "anthropic/claude-sonnet-4"

[agents.assistant.subagents]
allow = ["coder"]   # assistant 可将编码任务委托给 coder

[agents.coder]
provider    = "anthropic"
model       = "claude-sonnet-4-5"
temperature = 0.2
tools       = ["shell", "file_read", "file_edit", "file_write", "glob", "grep"]
```

`DelegateTool` 同时支持同步（`mode = "sync"`）与异步（`mode = "async"`）子代理调用，来源会话与渠道由可信运行时上下文强制绑定。

---

## 配置

最小 `config.toml`（仅 CLI 对话）：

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

运行 `adaclaw onboard` 启动交互式配置向导，或复制 [`config.example.toml`](config.example.toml) 查看带完整注释的参考配置。

---

## CLI 命令

```
adaclaw [--config <PATH>] <COMMAND>

Commands:
  run      启动守护进程（渠道 + gateway）
  chat     交互式流式 CLI 对话（完整复用 AgentInstance + 记忆 + Skills）
  models   列出某 Provider 的实时模型  [--provider <name>]
  onboard  首次运行配置向导
  doctor   系统健康检查
  config   校验 / 查看配置  (check [--file] | version)
  status   查询守护进程状态（HTTP，支持 Bearer 鉴权）
  stop     触发紧急停止或优雅停机  [--level | --domain | --clear | --otp | --shutdown]
  skill    技能管理  (list | install | remove | audit)
  help     帮助
```

首次使用建议先运行 `adaclaw doctor`，验证所有子系统就绪。

---

## 参与贡献

```bash
git clone https://github.com/worldflat21-lang/AdaClaw.git
cd AdaClaw
cargo test --all
cargo clippy -- -D warnings
```

详见 [CONTRIBUTING.md](CONTRIBUTING.md)，包括分支规范、如何新增 Channel、Provider 或 Memory backend。

---

## 常见问题

### Windows：脚本被执行策略阻止

如果看到类似 `running scripts is disabled on this system` 的错误，请在 PowerShell 中**先运行以下命令**再安装：

```powershell
Set-ExecutionPolicy Bypass -Scope Process -Force
irm https://raw.githubusercontent.com/worldflat21-lang/AdaClaw/main/scripts/install.ps1 | iex
```

此命令仅对当前 PowerShell 会话生效，不会修改系统级别的执行策略设置。

---

## 开源协议

[Apache License 2.0](LICENSE)

---

<div align="center">
  <sub>用 ⚡ Rust 构建 · 轻量高性能、为可靠性而设计</sub>
</div>
