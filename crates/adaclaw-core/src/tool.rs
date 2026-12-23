use anyhow::Result;
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio_util::sync::CancellationToken;

/// Declarative safety and concurrency hints for a tool.
///
/// Mirrors MCP Tool Annotations (`readOnlyHint`, `destructiveHint`,
/// `openWorldHint`) so the agent harness can safely parallelize read-only tools
/// while serializing and approval-gating mutating / destructive tools.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct ToolAnnotations {
    /// Tool does not modify local or external state.
    pub read_only: bool,
    /// Tool may perform destructive or irreversible state changes (shell, delete, write).
    pub destructive: bool,
    /// Safe to execute concurrently with other `concurrency_safe` tools in the same turn.
    pub concurrency_safe: bool,
    /// Tool interacts with external networks or open-world entities.
    pub open_world: bool,
}

impl ToolAnnotations {
    pub const fn read_only() -> Self {
        Self {
            read_only: true,
            destructive: false,
            concurrency_safe: true,
            open_world: false,
        }
    }

    pub const fn read_only_network() -> Self {
        Self {
            read_only: true,
            destructive: false,
            concurrency_safe: true,
            open_world: true,
        }
    }

    pub const fn mutating() -> Self {
        Self {
            read_only: false,
            destructive: false,
            concurrency_safe: false,
            open_world: false,
        }
    }

    pub const fn destructive() -> Self {
        Self {
            read_only: false,
            destructive: true,
            concurrency_safe: false,
            open_world: true,
        }
    }
}

/// Trusted execution context supplied by the agent harness (never controllable by the LLM).
#[derive(Debug, Clone, Default)]
pub struct ToolContext {
    /// Cooperative cancellation token (triggered on disconnect, estop, or shutdown).
    pub cancel: CancellationToken,
    /// Originating channel name (e.g. `"telegram"`, `"http"`, `"cli"`).
    pub channel: String,
    /// Originating session / chat ID.
    pub session_id: String,
    /// Active agent ID executing this tool.
    pub agent_id: String,
    /// Authenticated sender ID.
    pub sender_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolSpec {
    pub name: String,
    pub description: String,
    pub parameters: Value,
    #[serde(default, skip_serializing)]
    pub annotations: ToolAnnotations,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolResult {
    pub success: bool,
    pub output: String,
    pub error: Option<String>,
}

#[async_trait]
pub trait Tool: Send + Sync {
    fn name(&self) -> &str;
    fn description(&self) -> &str;
    fn parameters_schema(&self) -> Value;

    fn annotations(&self) -> ToolAnnotations {
        ToolAnnotations::default()
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: self.name().to_string(),
            description: self.description().to_string(),
            parameters: self.parameters_schema(),
            annotations: self.annotations(),
        }
    }

    async fn execute(&self, args: Value) -> Result<ToolResult>;

    /// Context-aware execution hook with cancellation token and trusted session
    /// identity. Tools that support cancellation or need trusted origin routing
    /// (e.g. `shell`, `http_request`, `delegate`, MCP tools) should override this.
    async fn execute_with_context(&self, args: Value, ctx: &ToolContext) -> Result<ToolResult> {
        let _ = ctx;
        self.execute(args).await
    }
}
