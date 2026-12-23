//! `DelegateTool` — Secure sync/async multi-agent task delegation.
//!
//! Security & correctness upgrades:
//! - Binds `origin_channel` and `origin_session` from trusted [`ToolContext`]
//!   (removed from LLM parameters — eliminates cross-session spoofing AND fixes
//!   non-CLI replies silently dropping to `cli:default`).
//! - Calls `target.build_system_prompt(&sub_tools)` so delegated sub-agents
//!   receive their `IDENTITY.md`, progressive skills, and non-native tool catalog.
//! - Supports `mode: "sync"` (returns sub-agent result inline as `ToolResult`)
//!   and `mode: "async"` (spawns background task, propagates parent `CancellationToken`,
//!   and routes final answer back to the bound origin channel/session).
//! - Attaches `target.memory`, `target.security`, and filtered MCP tools.

use adaclaw_core::channel::{InboundMessage, MessageContent};
use adaclaw_core::tool::{Tool, ToolAnnotations, ToolContext, ToolResult};
use adaclaw_tools::mcp::McpTool;
use anyhow::Result;
use async_trait::async_trait;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::Arc;
use tracing::{info, warn};
use uuid::Uuid;

use crate::agents::engine::{AgentEngine, TurnOptions};
use crate::agents::registry::AgentRegistry;
use crate::bus::queue::AppMessageBus;

const DEFAULT_DELEGATE_TIMEOUT_SECS: u64 = 300;

pub struct DelegateTool {
    parent_agent_id: String,
    registry: Arc<AgentRegistry>,
    bus: Arc<AppMessageBus>,
    mcp_tools: Arc<Vec<McpTool>>,
    timeout_secs: u64,
}

impl DelegateTool {
    pub fn new(
        parent_agent_id: String,
        registry: Arc<AgentRegistry>,
        bus: Arc<AppMessageBus>,
    ) -> Self {
        Self {
            parent_agent_id,
            registry,
            bus,
            mcp_tools: Arc::new(Vec::new()),
            timeout_secs: DEFAULT_DELEGATE_TIMEOUT_SECS,
        }
    }

    pub fn with_mcp_tools(mut self, mcp_tools: Arc<Vec<McpTool>>) -> Self {
        self.mcp_tools = mcp_tools;
        self
    }

    pub fn with_timeout_secs(mut self, secs: u64) -> Self {
        self.timeout_secs = secs;
        self
    }
}

#[async_trait]
impl Tool for DelegateTool {
    fn name(&self) -> &str {
        "delegate"
    }

    fn description(&self) -> &str {
        "Delegate a self-contained task to an authorized specialist agent. \
         Use `mode=\"sync\"` (default) to wait and receive the sub-agent's result directly \
         in this turn, or `mode=\"async\"` to run it in the background."
    }

    fn annotations(&self) -> ToolAnnotations {
        ToolAnnotations {
            read_only: false,
            destructive: false,
            concurrency_safe: true,
            open_world: true,
        }
    }

    fn parameters_schema(&self) -> Value {
        json!({
            "type": "object",
            "required": ["agent", "task"],
            "properties": {
                "agent": {
                    "type": "string",
                    "description": "Target agent ID to delegate to (e.g. 'coder', 'researcher')"
                },
                "task": {
                    "type": "string",
                    "description": "Complete, self-contained task description for the sub-agent"
                },
                "mode": {
                    "type": "string",
                    "enum": ["sync", "async"],
                    "default": "sync",
                    "description": "'sync' waits for the sub-agent and returns its result directly; 'async' runs in the background."
                }
            }
        })
    }

    async fn execute(&self, args: Value) -> Result<ToolResult> {
        self.execute_with_context(args, &ToolContext::default())
            .await
    }

    async fn execute_with_context(&self, args: Value, ctx: &ToolContext) -> Result<ToolResult> {
        let target_id = match args.get("agent").and_then(|v| v.as_str()) {
            Some(id) if !id.is_empty() => id.to_string(),
            _ => {
                return Ok(ToolResult {
                    success: false,
                    output: String::new(),
                    error: Some("Missing required argument: 'agent'".to_string()),
                });
            }
        };

        let task = match args.get("task").and_then(|v| v.as_str()) {
            Some(t) if !t.is_empty() => t.to_string(),
            _ => {
                return Ok(ToolResult {
                    success: false,
                    output: String::new(),
                    error: Some("Missing required argument: 'task'".to_string()),
                });
            }
        };

        let mode = args
            .get("mode")
            .and_then(|v| v.as_str())
            .unwrap_or("sync")
            .to_ascii_lowercase();

        // Bind origin strictly from trusted ToolContext (never from LLM arguments).
        let origin_channel = if ctx.channel.is_empty() {
            "cli".to_string()
        } else {
            ctx.channel.clone()
        };
        let origin_session = if ctx.session_id.is_empty() {
            "default".to_string()
        } else {
            ctx.session_id.clone()
        };

        if !self
            .registry
            .can_delegate(&self.parent_agent_id, &target_id)
        {
            return Ok(ToolResult {
                success: false,
                output: String::new(),
                error: Some(format!(
                    "Agent '{}' is not authorized to delegate to '{}'. \
                     Add '{}' to agents.{}.subagents.allow in config.toml.",
                    self.parent_agent_id, target_id, target_id, self.parent_agent_id
                )),
            });
        }

        let Some(target) = self.registry.get(&target_id) else {
            return Ok(ToolResult {
                success: false,
                output: String::new(),
                error: Some(format!(
                    "Target agent '{}' not found in registry",
                    target_id
                )),
            });
        };

        // Build sub-agent tools (built-in + allowed MCP tools, NO DelegateTool to prevent recursion)
        let mut sub_tools = target.build_tools();
        sub_tools.extend(target.filter_mcp_tools(&self.mcp_tools));

        // Full system prompt (IDENTITY.md + progressive skills + tool catalog + system_extra)
        let system_prompt = target.build_system_prompt(&sub_tools);
        let provider = Arc::clone(&target.provider);
        let model = target.model.clone();
        let temperature = target.temperature;
        let max_iterations = target.max_iterations;
        let memory = target.memory.clone();
        let security = target.security.clone();
        let timeout_secs = self.timeout_secs;
        let task_id = Uuid::new_v4().to_string();
        let cancel = ctx.cancel.child_token();

        let sub_ctx = ToolContext {
            cancel: cancel.clone(),
            channel: origin_channel.clone(),
            session_id: format!("sub:{}:{}", target_id, task_id),
            agent_id: target_id.clone(),
            sender_id: ctx.sender_id.clone(),
        };

        info!(
            parent = %self.parent_agent_id,
            target = %target_id,
            mode = %mode,
            task_id = %task_id,
            "Delegating task to sub-agent"
        );

        let build_engine = move || {
            let mut engine = AgentEngine::new();
            if let Some(mem) = memory {
                engine = engine.with_memory(mem, format!("sub:{}:{}", target_id, task_id));
            }
            if let Some(sec) = security {
                engine = engine.with_security(sec);
            }
            engine
        };

        // ── Synchronous delegation: await and return result inline ───────────
        if mode == "sync" {
            let engine = build_engine();
            let opts = TurnOptions {
                system: if system_prompt.is_empty() {
                    None
                } else {
                    Some(system_prompt.as_str())
                },
                max_iterations: Some(max_iterations),
                images: &[],
                deltas: None,
                tool_context: sub_ctx,
                request_options: Default::default(),
            };

            let res = tokio::time::timeout(
                std::time::Duration::from_secs(timeout_secs),
                engine.run_turn(
                    provider.as_ref(),
                    &sub_tools,
                    &task,
                    &model,
                    temperature,
                    opts,
                ),
            )
            .await;

            return match res {
                Ok(Ok(turn_out)) => Ok(ToolResult {
                    success: true,
                    output: turn_out.content,
                    error: None,
                }),
                Ok(Err(e)) => Ok(ToolResult {
                    success: false,
                    output: String::new(),
                    error: Some(format!("Sub-agent '{}' failed: {}", target.agent_id, e)),
                }),
                Err(_) => {
                    cancel.cancel();
                    Ok(ToolResult {
                        success: false,
                        output: String::new(),
                        error: Some(format!(
                            "Sub-agent '{}' timed out after {}s",
                            target.agent_id, timeout_secs
                        )),
                    })
                }
            };
        }

        // ── Asynchronous delegation: run in background & deliver via bus ─────
        let bus = Arc::clone(&self.bus);
        let target_id_bg = target.agent_id.clone();
        let task_id_bg = Uuid::new_v4().to_string();

        tokio::spawn(async move {
            let engine = build_engine();
            let opts = TurnOptions {
                system: if system_prompt.is_empty() {
                    None
                } else {
                    Some(system_prompt.as_str())
                },
                max_iterations: Some(max_iterations),
                images: &[],
                deltas: None,
                tool_context: sub_ctx,
                request_options: Default::default(),
            };

            let result = tokio::time::timeout(
                std::time::Duration::from_secs(timeout_secs),
                engine.run_turn(
                    provider.as_ref(),
                    &sub_tools,
                    &task,
                    &model,
                    temperature,
                    opts,
                ),
            )
            .await;

            let reply_text = match result {
                Ok(Ok(turn_out)) => {
                    info!(target = %target_id_bg, task_id = %task_id_bg, "Async sub-agent completed");
                    format!("[Sub-agent '{}' 完成]:\n{}", target_id_bg, turn_out.content)
                }
                Ok(Err(e)) => {
                    warn!(target = %target_id_bg, error = %e, "Async sub-agent failed");
                    format!("[Sub-agent '{}' 失败]: {}", target_id_bg, e)
                }
                Err(_) => {
                    cancel.cancel();
                    warn!(target = %target_id_bg, timeout_secs, "Async sub-agent timed out");
                    format!(
                        "[Sub-agent '{}' 超时]: 任务执行超过 {} 秒",
                        target_id_bg, timeout_secs
                    )
                }
            };

            let system_msg = InboundMessage {
                id: Uuid::new_v4(),
                channel: "system".to_string(),
                session_id: format!("{}\x1E{}", origin_channel, origin_session),
                sender_id: format!("agent:{}", target_id_bg),
                sender_name: format!("Agent:{}", target_id_bg),
                content: MessageContent::Text(reply_text),
                reply_to: None,
                metadata: {
                    let mut m = HashMap::new();
                    m.insert("task_id".to_string(), Value::String(task_id_bg));
                    m.insert("origin_channel".to_string(), Value::String(origin_channel));
                    m.insert("origin_session".to_string(), Value::String(origin_session));
                    m
                },
            };

            if let Err(e) = bus.send_inbound_bypass(system_msg).await {
                warn!(error = %e, "Failed to deliver sub-agent result to bus");
            }
        });

        Ok(ToolResult {
            success: true,
            output: format!(
                "任务已异步委托给 Agent '{}'。结果将自动回传到当前对话。",
                target.agent_id
            ),
            error: None,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_delegate_schema_hides_origin_routing_from_llm() {
        let registry = Arc::new(AgentRegistry::new("assistant"));
        let (tx, _) = tokio::sync::mpsc::channel(1);
        let (btx, _) = tokio::sync::broadcast::channel(1);
        let bus = Arc::new(AppMessageBus::new(tx, btx, vec![]));
        let tool = DelegateTool::new("assistant".to_string(), registry, bus);

        let schema = tool.parameters_schema();
        let props = schema["properties"].as_object().unwrap();
        assert!(props.contains_key("agent"));
        assert!(props.contains_key("task"));
        assert!(props.contains_key("mode"));
        // Security: origin_channel / origin_session MUST NOT be LLM-controllable!
        assert!(!props.contains_key("origin_channel"));
        assert!(!props.contains_key("origin_session"));
    }
}
