use adaclaw_core::memory::Memory;
use adaclaw_core::tool::Tool;
use adaclaw_security::context::SecurityContext;
use std::sync::Arc;

/// Build the full list of built-in tools, optionally wiring a memory backend.
pub fn all_tools(memory: Option<Arc<dyn Memory>>) -> Vec<Box<dyn Tool>> {
    all_tools_with_security(memory, None)
}

/// Build the full list of built-in tools with optional memory backend and
/// runtime [`SecurityContext`] (enforcing Estop NetworkKill/DomainBlock and
/// egress domain allowlisting inside `http_request`).
pub fn all_tools_with_security(
    memory: Option<Arc<dyn Memory>>,
    security: Option<Arc<SecurityContext>>,
) -> Vec<Box<dyn Tool>> {
    let http_tool = match security {
        Some(sec) => crate::http::HttpRequestTool::with_security(sec),
        None => crate::http::HttpRequestTool::new(),
    };

    vec![
        Box::new(crate::shell::ShellTool::new()),
        Box::new(crate::file::FileReadTool::new()),
        Box::new(crate::file::FileWriteTool::new()),
        Box::new(crate::file::FileEditTool::new()),
        Box::new(crate::file::FileListTool::new()),
        Box::new(crate::file::GlobTool::new()),
        Box::new(crate::file::GrepTool::new()),
        Box::new(match &memory {
            Some(m) => crate::memory_tools::MemoryStoreTool::with_memory(Arc::clone(m)),
            None => crate::memory_tools::MemoryStoreTool::new(),
        }),
        Box::new(match &memory {
            Some(m) => crate::memory_tools::MemoryRecallTool::with_memory(Arc::clone(m)),
            None => crate::memory_tools::MemoryRecallTool::new(),
        }),
        Box::new(match &memory {
            Some(m) => crate::memory_tools::MemoryForgetTool::with_memory(Arc::clone(m)),
            None => crate::memory_tools::MemoryForgetTool::new(),
        }),
        Box::new(http_tool),
    ]
}
