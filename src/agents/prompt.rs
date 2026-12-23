//! System-prompt assembly with static/dynamic Prompt Caching block separation.

use adaclaw_core::provider::SystemBlock;
use adaclaw_core::tool::Tool;

const TOOL_PROTOCOL: &str = r#"## Using tools

You can call tools to gather information or take actions. To call a tool, emit a
tool call wrapped in `<tool_call>` tags containing a JSON object with a `name`
and an `arguments` object:

<tool_call>{"name": "<tool_name>", "arguments": {"<param>": "<value>"}}</tool_call>

Rules:
- Emit a `<tool_call>` block only for a tool listed in "Available tools" below.
- `arguments` must match that tool's parameter schema exactly (valid JSON).
- You may emit several `<tool_call>` blocks in one turn to run tools in parallel.
- After emitting tool calls, STOP and wait. Each result is returned to you on the
  next turn as `[<tool_name>]: <result>`.
- When you have everything you need and the task is done, reply to the user in
  plain language with NO `<tool_call>` tags."#;

pub fn render_tool_catalog(tools: &[Box<dyn Tool>]) -> String {
    if tools.is_empty() {
        return String::new();
    }

    let mut out = String::from("## Available tools\n\n");
    for tool in tools {
        out.push_str(&format!("### {}\n", tool.name()));
        let desc = tool.description().trim();
        if !desc.is_empty() {
            out.push_str(desc);
            out.push('\n');
        }
        let schema = tool.parameters_schema();
        let schema_str = serde_json::to_string(&schema).unwrap_or_else(|_| "{}".to_string());
        out.push_str("Parameters (JSON schema): ");
        out.push_str(&schema_str);
        out.push_str("\n\n");
    }
    out
}

pub fn assemble_system_prompt(
    identity: &str,
    tool_catalog: &str,
    skills_section: &str,
    system_extra: Option<&str>,
) -> String {
    let mut sections: Vec<&str> = Vec::new();

    let identity = identity.trim();
    if !identity.is_empty() {
        sections.push(identity);
    }

    let tool_catalog = tool_catalog.trim();
    if !tool_catalog.is_empty() {
        sections.push(TOOL_PROTOCOL);
        sections.push(tool_catalog);
    }

    let skills_section = skills_section.trim();
    if !skills_section.is_empty() {
        sections.push(skills_section);
    }

    let extra = system_extra.map(str::trim).unwrap_or("");
    if !extra.is_empty() {
        sections.push(extra);
    }

    sections.join("\n\n")
}

/// Build cache-aware [`SystemBlock`]s separating deterministic static prompt
/// content (`cache_control = true`) from per-turn dynamic context such as
/// recalled memories (`cache_control = false`).
pub fn build_system_blocks(
    static_prompt: Option<&str>,
    dynamic_context: Option<&str>,
) -> Vec<SystemBlock> {
    let mut blocks = Vec::new();
    if let Some(s) = static_prompt.map(str::trim).filter(|s| !s.is_empty()) {
        blocks.push(SystemBlock::cached(s));
    }
    if let Some(d) = dynamic_context.map(str::trim).filter(|s| !s.is_empty()) {
        blocks.push(SystemBlock::dynamic(d));
    }
    blocks
}

#[cfg(test)]
mod tests {
    use super::*;
    use adaclaw_core::tool::Tool;

    struct FakeTool {
        name: &'static str,
        desc: &'static str,
    }

    #[async_trait::async_trait]
    impl Tool for FakeTool {
        fn name(&self) -> &str {
            self.name
        }
        fn description(&self) -> &str {
            self.desc
        }
        fn parameters_schema(&self) -> serde_json::Value {
            serde_json::json!({
                "type": "object",
                "properties": {"path": {"type": "string"}},
                "required": ["path"]
            })
        }
        async fn execute(
            &self,
            _args: serde_json::Value,
        ) -> anyhow::Result<adaclaw_core::tool::ToolResult> {
            Ok(adaclaw_core::tool::ToolResult {
                success: true,
                output: String::new(),
                error: None,
            })
        }
    }

    #[test]
    fn system_blocks_separate_cached_static_from_dynamic_memory() {
        let blocks = build_system_blocks(Some("You are Ada."), Some("Recalled: user likes Rust."));
        assert_eq!(blocks.len(), 2);
        assert!(blocks[0].cache_control);
        assert!(!blocks[1].cache_control);
    }

    #[test]
    fn catalog_and_assemble_behave_as_expected() {
        let tools: Vec<Box<dyn Tool>> = vec![Box::new(FakeTool {
            name: "file_read",
            desc: "Read a file.",
        })];
        let catalog = render_tool_catalog(&tools);
        let with = assemble_system_prompt("You are Ada.", &catalog, "", Some("Be concise."));
        assert!(with.contains("## Using tools"));
        assert!(with.contains("### file_read"));
        assert!(with.ends_with("Be concise."));
    }
}
