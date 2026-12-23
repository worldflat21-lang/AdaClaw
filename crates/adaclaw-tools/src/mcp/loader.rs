//! MCP Server discovery and registration powered by `rmcp`.
//!
//! Connects configured stdio (`TokioChildProcess`) and Streamable HTTP
//! (`StreamableHttpClientTransport`) MCP servers, negotiates protocol versions,
//! discovers all tools across pagination pages, and wraps them as cloneable
//! [`McpTool`] instances.

use super::{McpSession, McpTool};
use crate::shell::apply_sanitized_env;
use adaclaw_core::tool::Tool;
use anyhow::{Context, Result};
use http::{HeaderName, HeaderValue};
use rmcp::ServiceExt;
use rmcp::transport::child_process::TokioChildProcess;
use rmcp::transport::child_process::process_wrap::tokio::CommandWrap;
use rmcp::transport::streamable_http_client::{
    StreamableHttpClientTransport, StreamableHttpClientTransportConfig,
};
use std::collections::HashMap;
use std::process::Stdio;
use std::sync::Arc;
use tracing::{info, warn};

/// MCP Server configuration (compatible with Claude Desktop / Streamable HTTP).
#[derive(Debug, Clone, serde::Deserialize, serde::Serialize)]
#[serde(untagged)]
pub enum McpServerConfig {
    /// Stdio transport: spawns a local MCP server process.
    Stdio {
        command: String,
        #[serde(default)]
        args: Vec<String>,
        #[serde(default)]
        env: Option<HashMap<String, String>>,
        #[serde(default)]
        tool_timeout: Option<u64>,
    },
    /// Streamable HTTP transport (MCP 2025-03-26 / 2025-06-18+).
    Http {
        url: String,
        #[serde(default)]
        headers: Option<HashMap<String, String>>,
        #[serde(default)]
        tool_timeout: Option<u64>,
    },
}

pub struct McpLoader;

impl McpLoader {
    /// Connect all configured MCP servers, returning cloneable [`McpTool`] handles.
    ///
    /// Individual server connection failures are logged and skipped so one offline
    /// MCP server never blocks daemon startup.
    pub async fn load_all_clonable(mcp_servers: &HashMap<String, McpServerConfig>) -> Vec<McpTool> {
        let mut tools: Vec<McpTool> = Vec::new();

        for (server_name, config) in mcp_servers {
            match Self::load_server_clonable(server_name, config).await {
                Ok(server_tools) => {
                    info!(
                        server = %server_name,
                        tools = server_tools.len(),
                        "MCP server loaded via rmcp"
                    );
                    tools.extend(server_tools);
                }
                Err(e) => {
                    warn!(
                        server = %server_name,
                        error = %e,
                        "Failed to load MCP server, skipping"
                    );
                }
            }
        }

        tools
    }

    pub async fn load_all(mcp_servers: &HashMap<String, McpServerConfig>) -> Vec<Box<dyn Tool>> {
        Self::load_all_clonable(mcp_servers)
            .await
            .into_iter()
            .map(|t| Box::new(t) as Box<dyn Tool>)
            .collect()
    }

    async fn load_server_clonable(
        server_name: &str,
        config: &McpServerConfig,
    ) -> Result<Vec<McpTool>> {
        match config {
            McpServerConfig::Stdio {
                command,
                args,
                env,
                tool_timeout,
            } => {
                let timeout = tool_timeout.unwrap_or(30);
                let args_clone = args.clone();
                let env_clone = env.clone();

                // Build child command with sanitized environment (never leaks host LLM API keys!)
                // and process-group / Windows Job Object cleanup via `rmcp` + `process-wrap`.
                let cmd_wrap = CommandWrap::with_new(command, move |cmd| {
                    cmd.args(&args_clone);
                    apply_sanitized_env(cmd, env_clone.as_ref());
                });

                let (transport, _stderr) = TokioChildProcess::builder(cmd_wrap)
                    .stderr(Stdio::null())
                    .spawn()
                    .with_context(|| {
                        format!(
                            "Failed to spawn stdio MCP server '{}' ({})",
                            server_name, command
                        )
                    })?;

                let service = ().serve(transport).await.map_err(|e| {
                    anyhow::anyhow!("MCP stdio handshake failed for '{}': {}", server_name, e)
                })?;

                Self::register_tools(server_name, service, timeout).await
            }

            McpServerConfig::Http {
                url,
                headers,
                tool_timeout,
            } => {
                let timeout = tool_timeout.unwrap_or(30);

                // Preserve exact user URL (do NOT append trailing slash which breaks `/mcp`).
                let mut cfg = StreamableHttpClientTransportConfig::with_uri(url.as_str());

                if let Some(hdrs) = headers {
                    let mut custom = HashMap::new();
                    for (k, v) in hdrs {
                        if k.eq_ignore_ascii_case("authorization") {
                            let token = v
                                .strip_prefix("Bearer ")
                                .or_else(|| v.strip_prefix("bearer "))
                                .unwrap_or(v);
                            cfg = cfg.auth_header(token.to_string());
                        } else if let (Ok(name), Ok(val)) = (
                            HeaderName::from_bytes(k.as_bytes()),
                            HeaderValue::from_str(v),
                        ) {
                            custom.insert(name, val);
                        } else {
                            warn!(
                                server = %server_name,
                                header = %k,
                                "Ignoring invalid MCP HTTP header"
                            );
                        }
                    }
                    if !custom.is_empty() {
                        cfg = cfg.custom_headers(custom);
                    }
                }

                let transport = StreamableHttpClientTransport::from_config(cfg);
                let service = ().serve(transport).await.map_err(|e| {
                    anyhow::anyhow!(
                        "MCP Streamable HTTP handshake failed for '{}' ({}): {}",
                        server_name,
                        url,
                        e
                    )
                })?;

                Self::register_tools(server_name, service, timeout).await
            }
        }
    }

    async fn register_tools(
        server_name: &str,
        service: rmcp::service::RunningService<rmcp::service::RoleClient, ()>,
        timeout_secs: u64,
    ) -> Result<Vec<McpTool>> {
        let session = Arc::new(McpSession::new(server_name, service));
        let remote_tools = session.list_all_tools().await?;

        let wrapped = remote_tools
            .iter()
            .map(|t| {
                let tool = McpTool::from_rmcp(server_name, t, Arc::clone(&session), timeout_secs);
                info!(
                    server = %server_name,
                    tool = %tool.name(),
                    raw = %tool.raw_tool_name(),
                    "MCP tool registered"
                );
                tool
            })
            .collect();

        Ok(wrapped)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_stdio_config_deserializes() {
        let toml = r#"
command = "npx"
args = ["-y", "@modelcontextprotocol/server-filesystem", "/workspace"]
"#;
        let cfg: McpServerConfig = toml::from_str(toml).unwrap();
        assert!(matches!(cfg, McpServerConfig::Stdio { .. }));
    }

    #[test]
    fn test_http_config_deserializes() {
        let toml = r#"
url = "https://example.com/mcp"
tool_timeout = 60
"#;
        let cfg: McpServerConfig = toml::from_str(toml).unwrap();
        assert!(matches!(cfg, McpServerConfig::Http { .. }));
    }
}
