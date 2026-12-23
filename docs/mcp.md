# MCP 工具集成指南

AdaClaw 基于官方 Rust MCP SDK（[`rmcp`](https://crates.io/crates/rmcp)）内置 Model Context Protocol (MCP) 客户端，可将任意外部 MCP Server 的工具**透明接入**，与原生工具（`shell` / `file_*` / `glob` / `grep` / `http_request`）同等对待并受同一套安全上下文与工具白名单管控。

## 概述

MCP（Model Context Protocol）是开放的 AI 工具协议，允许模型通过统一接口调用外部工具与资源。AdaClaw 作为 MCP **客户端**，原生支持：

- **Stdio transport**（`TokioChildProcess`）：启动本地进程（`npx` / `uvx` / 可执行文件），默认清洗子进程环境变量（仅透传安全基础变量与显式配置的 `env`），并在 drop 时清理进程树。
- **Streamable HTTP transport**（`StreamableHttpClientTransport`）：连接远程 MCP Server，支持标准 Streamable HTTP 协议、Bearer Auth 与自定义请求头。
- **安全与能力映射**：
  - 命名空间隔离：工具自动注册为 `mcp__<server>__<tool>`，避免与内置工具或其他 Server 冲突。
  - 注解映射：自动将 MCP `ToolAnnotations`（`readOnlyHint` / `destructiveHint` / `openWorldHint`）映射为 AdaClaw 调度属性，只读 MCP 工具支持并发执行。
  - 非信任输出隔离：提取文本、结构化 JSON、内嵌资源与媒体摘要，截断超长内容并包裹非信任外部数据边界标签后再交给 LLM。
  - 权限控制：每个 Agent 的 `tools = [...]` 白名单同样过滤 MCP 工具，不再绕过限制。

## 与 Claude Desktop 配置兼容

AdaClaw 的 MCP 配置格式与 Claude Desktop 兼容，可直接复用现有配置。

## 快速开始

### 1. Filesystem MCP Server（本地进程 / Stdio）

```toml
[tools.mcp_servers.filesystem]
command = "npx"
args    = ["-y", "@modelcontextprotocol/server-filesystem", "/workspace"]
```

启动后，Agent 可调用 `mcp__filesystem__read_file`、`mcp__filesystem__list_directory` 等工具。

### 2. 远程 MCP Server（Streamable HTTP）

```toml
[tools.mcp_servers.my-service]
url          = "https://mcp.example.com/mcp"
tool_timeout = 30

[tools.mcp_servers.my-secure-service]
url     = "https://secure-mcp.example.com/mcp"
headers = { Authorization = "Bearer ${MY_MCP_TOKEN}" }
```

### 3. 本地可执行文件

```toml
[tools.mcp_servers.my-tool]
command = "/usr/local/bin/my-mcp-server"
args    = ["--config", "/etc/my-config.json"]
env     = { MY_API_KEY = "${MY_API_KEY}" }
```

## 配置字段说明

### Stdio Transport

| 字段 | 类型 | 必填 | 说明 |
|------|------|------|------|
| `command` | string | ✅ | 可执行命令（如 `npx`、`uvx`、`/path/to/binary`） |
| `args` | string[] | — | 命令行参数 |
| `env` | object | — | 额外注入给子进程的环境变量（支持 `${ENV_VAR}` 展开） |
| `tool_timeout` | integer | — | 单次工具调用超时（秒，默认 30） |

### Streamable HTTP Transport

| 字段 | 类型 | 必填 | 说明 |
|------|------|------|------|
| `url` | string | ✅ | MCP Server Streamable HTTP 端点 URL |
| `headers` | object | — | 自定义 HTTP 请求头（支持 `Authorization: Bearer ...`） |
| `tool_timeout` | integer | — | 单次工具调用超时（秒，默认 30） |

## 工作原理

1. **启动自动发现**：daemon 启动时并发连接所有配置的 MCP Server 并完成 `rmcp` 协议握手（`initialize`）。
2. **完整工具列举**：调用 `list_all_tools()`（自动处理分页）发现工具清单及其 `ToolAnnotations`。
3. **白名单与命名空间注入**：注册为 `mcp__<server>__<tool>`，按各 Agent 的 `tools` 配置过滤注入。
4. **受控代理调用**：执行前经由 `SecurityContext`（Estop / 限流 / 审批）校验，并透传 `CancellationToken` 与超时控制。

```
Agent 调用 "mcp__filesystem__read_file"
    ↓
SecurityContext 校验 → McpTool::execute_with_context()
    ↓
rmcp RunningService::call_tool() (Stdio / Streamable HTTP)
    ↓
多模态/结构化结果提取 + 截断 + 非信任内容边界包裹 + 凭据脱敏
    ↓
返回给 AgentEngine
```

## 故障处理

- **启动连接失败跳过**：某个 MCP Server 不可达或握手失败时，打印 `WARN` 日志并跳过，不阻塞其余 Server 与 daemon 启动。
- **超时与取消**：支持单次调用超时与 SSE 客户端断开取消，避免慢速外部服务拖死会话。

## 常用 MCP Servers

| Server | 安装/运行命令 | 用途 |
|--------|---------------|------|
| `@modelcontextprotocol/server-filesystem` | `npx -y @modelcontextprotocol/server-filesystem <dir>` | 文件读写 |
| `@modelcontextprotocol/server-github` | `npx -y @modelcontextprotocol/server-github` | GitHub API |
| `@modelcontextprotocol/server-sqlite` | `npx -y @modelcontextprotocol/server-sqlite <db>` | SQLite 查询 |
| `@modelcontextprotocol/server-brave-search` | `npx -y @modelcontextprotocol/server-brave-search` | 网页搜索 |
| `mcp-server-fetch` | `uvx mcp-server-fetch` | 网页抓取 |

完整列表见：[MCP Servers 官方目录](https://modelcontextprotocol.io/examples)
