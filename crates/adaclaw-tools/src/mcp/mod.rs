//! Model Context Protocol (MCP) client powered by the official Rust SDK (`rmcp`).
//!
//! Supports:
//! - **Stdio** child processes via `rmcp::transport::TokioChildProcess` (`process-wrap`
//!   process-group / Windows Job Object cleanup on drop, sanitized environment)
//! - **Streamable HTTP** (MCP `2025-03-26` / `2025-06-18` / `2025-11-25`+) via
//!   `rmcp::transport::StreamableHttpClientTransport` (SSE streaming, session IDs,
//!   protocol version negotiation, automatic `notifications/initialized`)
//! - Full paginated tool discovery (`list_all_tools`), MCP Tool Annotations mapping,
//!   namespaced tool identifiers (`mcp__<server>__<tool>`), rich content extraction
//!   with output truncation & untrusted-data framing, and cooperative cancellation.

pub mod loader;

use crate::shell::truncate_output;
use adaclaw_core::tool::{Tool, ToolAnnotations, ToolContext, ToolResult};
use adaclaw_security::context::wrap_untrusted_content;
use anyhow::Result;
use async_trait::async_trait;
use rmcp::model::{CallToolRequestParams, CallToolResult, ContentBlock, ResourceContents};
use rmcp::service::{RoleClient, RunningService};
use serde_json::Value;
use std::sync::Arc;
use std::time::Duration;
use tracing::{debug, warn};

/// Shared handle to a running `rmcp` client session.
///
/// Dropping the last `Arc<McpSession>` drops `RunningService<RoleClient, ()>`,
/// which cleanly terminates stdio process groups or closes Streamable HTTP sessions.
pub struct McpSession {
    pub server_name: String,
    service: RunningService<RoleClient, ()>,
}

impl McpSession {
    pub fn new(server_name: impl Into<String>, service: RunningService<RoleClient, ()>) -> Self {
        Self {
            server_name: server_name.into(),
            service,
        }
    }

    /// Fetch every tool advertised by the server across all pagination pages.
    pub async fn list_all_tools(&self) -> Result<Vec<rmcp::model::Tool>> {
        let tools = self.service.list_all_tools().await.map_err(|e| {
            anyhow::anyhow!("MCP '{}' list_all_tools failed: {}", self.server_name, e)
        })?;
        Ok(tools)
    }

    /// Invoke a tool by its raw MCP server name.
    pub async fn call_tool(&self, tool_name: &str, args: Value) -> Result<CallToolResult> {
        let mut params = CallToolRequestParams::new(tool_name.to_string());
        if let Value::Object(map) = args {
            params = params.with_arguments(map);
        }
        let result = self.service.call_tool(params).await.map_err(|e| {
            anyhow::anyhow!(
                "MCP '{}' call_tool '{}' failed: {}",
                self.server_name,
                tool_name,
                e
            )
        })?;
        Ok(result)
    }
}

/// Convert an MCP `Tool` wrapped in a shared [`McpSession`] into a first-class
/// AdaClaw [`Tool`].
///
/// Tool names are namespaced as `mcp__<server>__<tool>` to prevent silent
/// collisions between multiple MCP servers or built-in AdaClaw tools.
#[derive(Clone)]
pub struct McpTool {
    server_name: String,
    /// Exposed namespaced tool name (`mcp__<server>__<tool>`).
    namespaced_name: String,
    /// Raw tool name expected by the remote MCP server.
    raw_tool_name: String,
    description: String,
    parameters_schema: Value,
    annotations: ToolAnnotations,
    session: Arc<McpSession>,
    timeout_secs: u64,
}

impl McpTool {
    pub fn from_rmcp(
        server_name: &str,
        tool: &rmcp::model::Tool,
        session: Arc<McpSession>,
        timeout_secs: u64,
    ) -> Self {
        let raw_tool_name = tool.name.to_string();
        let safe_server = sanitize_ident(server_name);
        let safe_tool = sanitize_ident(&raw_tool_name);
        let namespaced_name = format!("mcp__{}__{}", safe_server, safe_tool);

        let desc_body = tool.description.as_deref().unwrap_or("MCP external tool");
        let description = format!("[MCP:{}] {}", server_name, desc_body);

        let parameters_schema = Value::Object((*tool.input_schema).clone());

        // Map MCP ToolAnnotations hints conservatively (default non-read-only, open-world).
        let annotations = match &tool.annotations {
            Some(a) => {
                let read_only = a.read_only_hint.unwrap_or(false);
                ToolAnnotations {
                    read_only,
                    destructive: !read_only && a.destructive_hint.unwrap_or(true),
                    concurrency_safe: read_only,
                    open_world: a.open_world_hint.unwrap_or(true),
                }
            }
            None => ToolAnnotations {
                read_only: false,
                destructive: true,
                concurrency_safe: false,
                open_world: true,
            },
        };

        Self {
            server_name: server_name.to_string(),
            namespaced_name,
            raw_tool_name,
            description,
            parameters_schema,
            annotations,
            session,
            timeout_secs,
        }
    }

    pub fn server_name(&self) -> &str {
        &self.server_name
    }

    pub fn raw_tool_name(&self) -> &str {
        &self.raw_tool_name
    }
}

#[async_trait]
impl Tool for McpTool {
    fn name(&self) -> &str {
        &self.namespaced_name
    }

    fn description(&self) -> &str {
        &self.description
    }

    fn annotations(&self) -> ToolAnnotations {
        self.annotations
    }

    fn parameters_schema(&self) -> Value {
        self.parameters_schema.clone()
    }

    async fn execute(&self, args: Value) -> Result<ToolResult> {
        self.execute_with_context(args, &ToolContext::default())
            .await
    }

    async fn execute_with_context(&self, args: Value, ctx: &ToolContext) -> Result<ToolResult> {
        debug!(
            server = %self.server_name,
            tool = %self.raw_tool_name,
            timeout_secs = self.timeout_secs,
            "Calling MCP tool via rmcp"
        );

        let timeout = Duration::from_secs(self.timeout_secs.clamp(1, 300));
        let call_fut = self.session.call_tool(&self.raw_tool_name, args);

        let outcome = tokio::select! {
            _ = ctx.cancel.cancelled() => {
                return Ok(ToolResult {
                    success: false,
                    output: String::new(),
                    error: Some(format!(
                        "MCP tool '{}/{}' cancelled",
                        self.server_name, self.raw_tool_name
                    )),
                });
            }
            res = tokio::time::timeout(timeout, call_fut) => res,
        };

        match outcome {
            Ok(Ok(call_result)) => {
                let is_err = call_result.is_error.unwrap_or(false);
                let raw_text = extract_call_tool_output(&call_result);
                let bounded = truncate_output(&raw_text);
                let source = format!("mcp:{}:{}", self.server_name, self.raw_tool_name);
                let framed = wrap_untrusted_content(&source, &bounded);

                if is_err {
                    Ok(ToolResult {
                        success: false,
                        output: String::new(),
                        error: Some(framed),
                    })
                } else {
                    Ok(ToolResult {
                        success: true,
                        output: framed,
                        error: None,
                    })
                }
            }
            Ok(Err(e)) => {
                warn!(
                    server = %self.server_name,
                    tool = %self.raw_tool_name,
                    error = %e,
                    "MCP tool call failed"
                );
                Ok(ToolResult {
                    success: false,
                    output: String::new(),
                    error: Some(format!(
                        "MCP tool '{}/{}' failed: {}",
                        self.server_name, self.raw_tool_name, e
                    )),
                })
            }
            Err(_) => Ok(ToolResult {
                success: false,
                output: String::new(),
                error: Some(format!(
                    "MCP tool '{}/{}' timed out after {}s",
                    self.server_name, self.raw_tool_name, self.timeout_secs
                )),
            }),
        }
    }
}

/// Extract text, structured content, resources, and media summaries from an MCP
/// `CallToolResult` so no content block is silently lost.
fn extract_call_tool_output(result: &CallToolResult) -> String {
    let mut parts: Vec<String> = Vec::new();

    for block in &result.content {
        match block {
            ContentBlock::Text(t) if !t.text.is_empty() => {
                parts.push(t.text.clone());
            }
            ContentBlock::Image(img) => {
                parts.push(format!(
                    "[image: {}, {} bytes base64]",
                    img.mime_type,
                    img.data.len()
                ));
            }
            ContentBlock::Audio(aud) => {
                parts.push(format!(
                    "[audio: {}, {} bytes base64]",
                    aud.mime_type,
                    aud.data.len()
                ));
            }
            ContentBlock::Resource(emb) => match &emb.resource {
                ResourceContents::TextResourceContents { uri, text, .. } => {
                    parts.push(format!("[resource {}]\n{}", uri, text));
                }
                ResourceContents::BlobResourceContents {
                    uri,
                    mime_type,
                    blob,
                    ..
                } => {
                    parts.push(format!(
                        "[binary resource {} ({}), {} bytes base64]",
                        uri,
                        mime_type.as_deref().unwrap_or("application/octet-stream"),
                        blob.len()
                    ));
                }
                _ => {}
            },
            ContentBlock::ResourceLink(link) => {
                parts.push(format!("[resource_link: {} ({})]", link.name, link.uri));
            }
            _ => {}
        }
    }

    if let Some(ref structured) = result.structured_content
        && !structured.is_null()
        && let Ok(pretty) = serde_json::to_string_pretty(structured)
    {
        if parts.is_empty() {
            parts.push(pretty);
        } else {
            parts.push(format!("[structured_content]\n{}", pretty));
        }
    }

    if parts.is_empty() {
        "(empty tool result)".to_string()
    } else {
        parts.join("\n")
    }
}

fn sanitize_ident(s: &str) -> String {
    s.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect()
}
