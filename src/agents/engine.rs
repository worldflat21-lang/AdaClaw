//! `AgentEngine` — Modern 2026 Agent Harness.
//!
//! Key capabilities:
//! - Writes rolling compaction results back into in-memory `history` (prevents every-turn re-compaction & RAM leaks)
//! - Turn-boundary-safe compaction & emergency compression (never splits `tool_calls`/`tool` pairs)
//! - Native tool calling strictly gated from legacy text tool parsing
//! - Read/write partitioned tool execution: bounded parallel execution (`Semaphore`) for `concurrency_safe`
//!   tools, sequential execution with `SecurityContext` (Approval + Estop + RateLimit + Audit) for mutating tools,
//!   per-tool timeout, and panic isolation
//! - Cooperative `CancellationToken` threaded across LLM streams and tool executions
//! - Cross-iteration doom-loop detection & steering
//! - Prompt-caching-friendly static/dynamic `SystemBlock` assembly with real `memory.recall()` injection
//! - Extended Thinking / `thinking_blocks` preservation across tool-call iterations
//! - Streaming credential scrubbing via `StreamingScrubber` + tool output scrubbing
//! - Atomic turn history commit (no dangling `user` messages on error)

use adaclaw_core::memory::{Category, Memory, RecallScope};
use adaclaw_core::provider::{
    ChatMessage, ChatRequest, ChatResponse, ImageData, Provider, RequestOptions, StreamChunk, Usage,
};
use adaclaw_core::tool::{Tool, ToolContext, ToolSpec};
use adaclaw_memory::session_store::SessionStore;
use adaclaw_security::context::SecurityContext;
use adaclaw_security::scrub::{StreamingScrubber, scrub_credentials};
use anyhow::{Result, anyhow};
use futures_util::FutureExt;
use futures_util::future::join_all;
use std::collections::{HashMap, HashSet};
use std::panic::AssertUnwindSafe;
use std::sync::Arc;
use tokio::sync::{Semaphore, mpsc};
use tracing::{debug, warn};

const DEFAULT_MAX_ITERATIONS: usize = 10;
const MIN_INDEX_LEN: usize = 40;
const MAX_PARALLEL_READ_TOOLS: usize = 8;
const DEFAULT_TOOL_TIMEOUT_SECS: u64 = 120;
const DOOM_LOOP_STEER_THRESHOLD: u32 = 3;
const DOOM_LOOP_ABORT_THRESHOLD: u32 = 4;

// ── Streaming & Turn I/O types ────────────────────────────────────────────────

/// Structured streaming event emitted by [`AgentEngine::run_turn`].
#[derive(Debug, Clone)]
pub enum AgentStreamEvent {
    TextDelta(String),
    ReasoningDelta(String),
}

/// Complete output of one agent turn, including accumulated token usage and reasoning.
#[derive(Debug, Clone, Default)]
pub struct TurnOutput {
    pub content: String,
    pub reasoning_content: Option<String>,
    pub usage: Option<Usage>,
    pub iterations: usize,
}

/// Full execution options for [`AgentEngine::run_turn`].
pub struct TurnOptions<'a> {
    pub system: Option<&'a str>,
    pub max_iterations: Option<usize>,
    pub images: &'a [ImageData],
    pub deltas: Option<&'a mpsc::Sender<AgentStreamEvent>>,
    pub tool_context: ToolContext,
    pub request_options: RequestOptions,
}

impl Default for TurnOptions<'_> {
    fn default() -> Self {
        Self {
            system: None,
            max_iterations: None,
            images: &[],
            deltas: None,
            tool_context: ToolContext::default(),
            request_options: RequestOptions {
                enable_prompt_cache: true,
                ..Default::default()
            },
        }
    }
}

// ── MessageEntry ──────────────────────────────────────────────────────────────

#[derive(Debug, Clone)]
pub struct MessageEntry {
    pub role: String,
    pub content: String,
    pub topic_id: String,
    pub hidden: bool,
}

impl MessageEntry {
    pub fn new(
        role: impl Into<String>,
        content: impl Into<String>,
        topic_id: impl Into<String>,
    ) -> Self {
        Self {
            role: role.into(),
            content: content.into(),
            topic_id: topic_id.into(),
            hidden: false,
        }
    }

    pub fn to_chat_message(&self) -> ChatMessage {
        ChatMessage::new(self.role.clone(), self.content.clone())
    }
}

const SESSION_RESTORE_LIMIT: usize = 60;

// ── AgentEngine ───────────────────────────────────────────────────────────────

pub struct AgentEngine {
    memory: Option<Arc<dyn Memory>>,
    session_id: String,
    topic_manager: adaclaw_memory::topic::TopicManager,
    history: std::sync::Mutex<Vec<MessageEntry>>,
    session_store: Option<Arc<SessionStore>>,
    security: Option<Arc<SecurityContext>>,
}

impl Default for AgentEngine {
    fn default() -> Self {
        Self::new()
    }
}

impl AgentEngine {
    pub fn new() -> Self {
        Self {
            memory: None,
            session_id: "default".to_string(),
            topic_manager: adaclaw_memory::topic::TopicManager::new(),
            history: std::sync::Mutex::new(vec![]),
            session_store: None,
            security: None,
        }
    }

    pub fn with_session_id(mut self, session_id: impl Into<String>) -> Self {
        self.session_id = session_id.into();
        self
    }

    pub fn with_memory(mut self, memory: Arc<dyn Memory>, session_id: impl Into<String>) -> Self {
        self.memory = Some(memory);
        self.session_id = session_id.into();
        self
    }

    pub fn with_security(mut self, security: Arc<SecurityContext>) -> Self {
        self.security = Some(security);
        self
    }

    pub fn with_session_store(mut self, store: Arc<SessionStore>) -> Self {
        match store.load_sync(&self.session_id, SESSION_RESTORE_LIMIT) {
            Ok(entries) if !entries.is_empty() => {
                let mut history = self.history.lock().unwrap_or_else(|e| e.into_inner());
                for entry in &entries {
                    history.push(MessageEntry {
                        role: entry.role.clone(),
                        content: entry.content.clone(),
                        topic_id: "default".to_string(),
                        hidden: false,
                    });
                }
                debug!(
                    session_id = %self.session_id,
                    restored = entries.len(),
                    "Session history restored from SQLite"
                );
            }
            Ok(_) => {}
            Err(e) => {
                warn!(
                    session_id = %self.session_id,
                    error = %e,
                    "Failed to restore session history from SQLite, starting fresh"
                );
            }
        }
        self.session_store = Some(store);
        self
    }

    // ── Backwards-compatible public entry points ──────────────────────────────

    pub async fn run_tool_loop(
        &self,
        provider: &dyn Provider,
        tools: &[Box<dyn Tool>],
        input: &str,
        model: &str,
        temp: f64,
    ) -> Result<String> {
        self.run_tool_loop_with_options(provider, tools, input, model, temp, None, None, &[], None)
            .await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn run_tool_loop_streaming(
        &self,
        provider: &dyn Provider,
        tools: &[Box<dyn Tool>],
        input: &str,
        model: &str,
        temp: f64,
        system: Option<&str>,
        max_iterations: Option<usize>,
        images: &[ImageData],
        deltas: mpsc::Sender<String>,
    ) -> Result<String> {
        self.run_tool_loop_with_options(
            provider,
            tools,
            input,
            model,
            temp,
            system,
            max_iterations,
            images,
            Some(&deltas),
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn run_tool_loop_with_options(
        &self,
        provider: &dyn Provider,
        tools: &[Box<dyn Tool>],
        input: &str,
        model: &str,
        temp: f64,
        system: Option<&str>,
        max_iterations: Option<usize>,
        images: &[ImageData],
        deltas: Option<&mpsc::Sender<String>>,
    ) -> Result<String> {
        // Bridge plain `Sender<String>` to `Sender<AgentStreamEvent>` when streaming.
        let (ev_tx, forward_handle) = if let Some(str_tx) = deltas {
            let (tx, mut rx) = mpsc::channel::<AgentStreamEvent>(64);
            let out_tx = str_tx.clone();
            let h = tokio::spawn(async move {
                while let Some(ev) = rx.recv().await {
                    if let AgentStreamEvent::TextDelta(text) = ev {
                        let _ = out_tx.send(text).await;
                    }
                }
            });
            (Some(tx), Some(h))
        } else {
            (None, None)
        };

        let opts = TurnOptions {
            system,
            max_iterations,
            images,
            deltas: ev_tx.as_ref(),
            tool_context: ToolContext {
                session_id: self.session_id.clone(),
                ..Default::default()
            },
            request_options: RequestOptions {
                enable_prompt_cache: true,
                ..Default::default()
            },
        };

        let res = self
            .run_turn(provider, tools, input, model, temp, opts)
            .await;
        drop(ev_tx);
        if let Some(h) = forward_handle {
            let _ = h.await;
        }
        res.map(|t| t.content)
    }

    // ── Primary 2026 Agent Turn Entry Point ──────────────────────────────────

    pub async fn run_turn(
        &self,
        provider: &dyn Provider,
        tools: &[Box<dyn Tool>],
        input: &str,
        model: &str,
        temp: f64,
        opts: TurnOptions<'_>,
    ) -> Result<TurnOutput> {
        let max_iter = opts.max_iterations.unwrap_or(DEFAULT_MAX_ITERATIONS);
        let cancel = opts.tool_context.cancel.clone();
        let native_tools_enabled = provider.supports_native_tools_for(model);

        if cancel.is_cancelled() {
            return Err(anyhow!("Turn cancelled before start"));
        }

        // ── Step 1: Topic detection & RecallScope ─────────────────────────────
        let scope = if detect_clean_intent(input) {
            debug!(
                input,
                "Clean intent detected via keyword — RecallScope::Clean"
            );
            RecallScope::Clean
        } else {
            let switch_result = self
                .topic_manager
                .check_and_switch(input, None)
                .await
                .unwrap_or(adaclaw_memory::topic::TopicSwitchResult::SameTopic);

            if let adaclaw_memory::topic::TopicSwitchResult::Switched { ref new_topic_id } =
                switch_result
            {
                debug!(
                    new_topic_id,
                    "Topic switch detected — updating topic visibility"
                );
                self.update_history_visibility_for_topic(new_topic_id);
            }
            switch_result.to_recall_scope()
        };

        let current_topic = self.topic_manager.current_topic_id();

        // ── Step 2: Recall long-term memory into dynamic trailing SystemBlock ─
        let dynamic_memory_block = self.recall_context_block(input, &scope).await;
        let system_blocks = crate::agents::prompt::build_system_blocks(
            opts.system,
            dynamic_memory_block.as_deref(),
        );

        // ── Step 3: Build working message list (atomic commit on turn finish) ─
        let mut messages: Vec<ChatMessage> = self.visible_messages();
        let user_msg = if opts.images.is_empty() {
            ChatMessage::new("user", input)
        } else {
            ChatMessage::user_with_images(input, opts.images.to_vec())
        };
        messages.push(user_msg);

        let tool_specs: Vec<ToolSpec> = tools.iter().map(|t| t.spec()).collect();
        let mut last_prompt_tokens: Option<u32> = None;
        let mut total_usage = Usage::default();
        let mut saw_usage = false;
        let mut combined_reasoning = String::new();
        let mut had_tool_error = false;

        // Cross-iteration doom-loop tracker: `(tool_name, args_json) -> consecutive fail count`
        let mut failure_streak: HashMap<String, u32> = HashMap::new();

        for iteration in 0..max_iter {
            if cancel.is_cancelled() {
                return Err(anyhow!("Turn cancelled"));
            }

            // ── Two-tier compaction + sync back to in-memory history ──────────
            match crate::agents::compact::auto_compact_history(
                &mut messages,
                provider,
                model,
                last_prompt_tokens,
            )
            .await
            {
                Ok(Some(summary)) => {
                    // CRITICAL FIX: Write compacted state back into `self.history` so
                    // subsequent turns don't re-compact every turn or leak RAM!
                    self.sync_compacted_history(&messages, &current_topic);
                    if let Some(store) = &self.session_store
                        && let Err(e) = store.compact(&self.session_id, &summary).await
                    {
                        warn!(
                            session_id = %self.session_id,
                            error = %e,
                            "Failed to persist compaction summary to SessionStore"
                        );
                    }
                }
                Ok(None) => {}
                Err(e) => {
                    warn!(error = %e, "auto_compact_history failed, applying hard trim");
                    crate::agents::compact::trim_history(&mut messages);
                }
            }

            // ── LLM call with turn-boundary-safe context-overflow retry ───────
            let mut context_retry = 0u8;
            let response = loop {
                if cancel.is_cancelled() {
                    return Err(anyhow!("Turn cancelled"));
                }
                let req = if !system_blocks.is_empty() {
                    ChatRequest::with_blocks(
                        &messages,
                        &system_blocks,
                        opts.request_options.clone(),
                    )
                } else {
                    let mut r = ChatRequest::new(&messages, opts.system);
                    r.options = opts.request_options.clone();
                    r
                };

                // Only stream directly to client if we aren't on a non-native provider
                // (where raw `<tool_call>` XML could leak before parsing).
                let stream_sink = if native_tools_enabled {
                    opts.deltas
                } else {
                    None
                };

                match stream_or_call(
                    provider,
                    req,
                    &tool_specs,
                    model,
                    temp,
                    stream_sink,
                    &cancel,
                )
                .await
                {
                    Ok(resp) => break Ok(resp),
                    Err(e) if detect_context_window_error(&e) && context_retry < 2 => {
                        warn!(
                            error = %e,
                            retry = context_retry + 1,
                            "Context window error — force-compressing at turn boundary and retrying"
                        );
                        force_compress_messages(&mut messages);
                        context_retry += 1;
                    }
                    Err(e) => break Err(e),
                }
            }?;

            if let Some(u) = response.usage {
                saw_usage = true;
                last_prompt_tokens = Some(u.prompt_tokens);
                total_usage.prompt_tokens =
                    total_usage.prompt_tokens.saturating_add(u.prompt_tokens);
                total_usage.completion_tokens = total_usage
                    .completion_tokens
                    .saturating_add(u.completion_tokens);
                total_usage.total_tokens = total_usage.total_tokens.saturating_add(u.total_tokens);
                total_usage.cached_input_tokens = total_usage
                    .cached_input_tokens
                    .saturating_add(u.cached_input_tokens);
                total_usage.cache_creation_input_tokens = total_usage
                    .cache_creation_input_tokens
                    .saturating_add(u.cache_creation_input_tokens);
                total_usage.reasoning_tokens = total_usage
                    .reasoning_tokens
                    .saturating_add(u.reasoning_tokens);

                // Track estimated spend against daily budget if SecurityContext is wired.
                if let Some(sec) = &self.security {
                    let est_cost = estimate_usage_cost_usd(u);
                    if let Err(budget_err) = sec.record_llm_cost(est_cost) {
                        return Err(anyhow!("Daily LLM cost budget exceeded: {}", budget_err));
                    }
                }
            }

            if let Some(ref r) = response.reasoning_content
                && !r.is_empty()
            {
                if !combined_reasoning.is_empty() {
                    combined_reasoning.push('\n');
                }
                combined_reasoning.push_str(r);
            }

            // ── Collect tool calls (strictly gating text parser to non-native) ─
            let pending: Vec<PendingCall> = if !response.tool_calls.is_empty() {
                messages.push(ChatMessage::assistant_tool_calls_with_thinking(
                    response.content.clone(),
                    response.tool_calls.clone(),
                    response.thinking_blocks.clone(),
                ));
                response
                    .tool_calls
                    .iter()
                    .map(|c| PendingCall {
                        id: Some(c.id.clone()),
                        name: c.name.clone(),
                        args: c.arguments.clone(),
                    })
                    .collect()
            } else if !native_tools_enabled {
                messages.push(ChatMessage::new("assistant", response.content.clone()));
                collect_text_tool_calls(&response.content)?
            } else {
                messages.push(ChatMessage::new("assistant", response.content.clone()));
                Vec::new()
            };

            // ── Final answer (no tool calls) ──────────────────────────────────
            if pending.is_empty() {
                let scrubbed = scrub_credentials(&response.content);

                // For non-native providers where streaming was buffered to avoid
                // leaking `<tool_call>` XML, emit the clean final reply now.
                if !native_tools_enabled
                    && let Some(tx) = opts.deltas
                    && !scrubbed.is_empty()
                {
                    let _ = tx.send(AgentStreamEvent::TextDelta(scrubbed.clone())).await;
                }

                let final_response = if opts.deltas.is_none()
                    && needs_reflection_tier1(input, &scrubbed, had_tool_error, iteration)
                {
                    debug!(iteration, had_tool_error, "Tier-1 reflection triggered");
                    tiered_reflect(provider, model, opts.system, input, scrubbed, &messages).await
                } else {
                    scrubbed
                };

                // Atomic turn commit: write both user + assistant messages together
                // only on successful turn completion (never leaves dangling user turn).
                self.commit_turn(input, &final_response, &current_topic)
                    .await;
                self.index_conversation(input, &final_response, &current_topic)
                    .await;

                return Ok(TurnOutput {
                    content: final_response,
                    reasoning_content: if combined_reasoning.is_empty() {
                        None
                    } else {
                        Some(combined_reasoning)
                    },
                    usage: if saw_usage { Some(total_usage) } else { None },
                    iterations: iteration + 1,
                });
            }

            // ── Partitioned tool execution (parallel read-only, sequential mutating) ─
            let mut slots: Vec<Option<(String, String, bool)>> = vec![None; pending.len()];
            let mut read_indices = Vec::new();
            let mut write_indices = Vec::new();

            for (idx, pc) in pending.iter().enumerate() {
                match tools.iter().find(|t| t.name() == pc.name) {
                    Some(tool) => {
                        if tool.annotations().concurrency_safe {
                            read_indices.push(idx);
                        } else {
                            write_indices.push(idx);
                        }
                    }
                    None => {
                        warn!(tool = %pc.name, "Unknown tool requested");
                        had_tool_error = true;
                        slots[idx] = Some((
                            pc.name.clone(),
                            format!("Error: tool '{}' not found", pc.name),
                            false,
                        ));
                    }
                }
            }

            // 1. Run read-only / concurrency-safe tools in parallel with bounded Semaphore
            if !read_indices.is_empty() {
                let sem = Arc::new(Semaphore::new(MAX_PARALLEL_READ_TOOLS));
                let futs = read_indices.into_iter().map(|idx| {
                    let pc = &pending[idx];
                    let tool = tools
                        .iter()
                        .find(|t| t.name() == pc.name)
                        .expect("tool verified above");
                    let sem = Arc::clone(&sem);
                    let tool_ctx = opts.tool_context.clone();
                    async move {
                        let _permit = sem.acquire_owned().await;
                        let (content, ok) =
                            self.execute_single_tool(tool.as_ref(), pc, &tool_ctx).await;
                        (idx, pc.name.clone(), content, ok)
                    }
                });
                for (idx, name, content, ok) in join_all(futs).await {
                    if !ok {
                        had_tool_error = true;
                    }
                    slots[idx] = Some((name, content, ok));
                }
            }

            // 2. Run mutating / approval-gated tools sequentially
            for idx in write_indices {
                if cancel.is_cancelled() {
                    return Err(anyhow!("Turn cancelled during tool execution"));
                }
                let pc = &pending[idx];
                let tool = tools
                    .iter()
                    .find(|t| t.name() == pc.name)
                    .expect("tool verified above");
                let (content, ok) = self
                    .execute_single_tool(tool.as_ref(), pc, &opts.tool_context)
                    .await;
                if !ok {
                    had_tool_error = true;
                }
                slots[idx] = Some((pc.name.clone(), content, ok));
            }

            // ── Append scrubbed tool results & check doom-loop ────────────────
            let mut doom_loop_steering = false;
            for (pc, slot) in pending.iter().zip(slots) {
                if let Some((name, content, ok)) = slot {
                    // Always scrub secrets from tool outputs before sending back to LLM!
                    let safe_content = scrub_credentials(&content);

                    let sig = format!("{}:{}", name, pc.args);
                    if ok {
                        failure_streak.remove(&sig);
                    } else {
                        let count = failure_streak.entry(sig).or_insert(0);
                        *count += 1;
                        if *count >= DOOM_LOOP_ABORT_THRESHOLD {
                            return Err(anyhow!(
                                "Aborted: doom-loop detected (tool '{}' failed {} consecutive times with identical arguments).",
                                name,
                                count
                            ));
                        }
                        if *count == DOOM_LOOP_STEER_THRESHOLD {
                            doom_loop_steering = true;
                        }
                    }

                    match &pc.id {
                        Some(id) => messages.push(ChatMessage::tool_result(id, safe_content)),
                        None => messages.push(ChatMessage::new(
                            "tool",
                            format!("[{}]: {}", name, safe_content),
                        )),
                    }
                }
            }

            if doom_loop_steering {
                messages.push(ChatMessage::new(
                    "user",
                    "[System notice]: You have repeated the exact same failing tool call multiple times. \
                     Stop repeating it — either change your approach/arguments or explain the blocker to the user.",
                ));
            }
        }

        Err(anyhow!(
            "Exceeded maximum tool call iterations ({}). Possible infinite loop.",
            max_iter
        ))
    }

    // ── Single-tool execution with SecurityContext, timeout & panic isolation ─

    async fn execute_single_tool(
        &self,
        tool: &dyn Tool,
        pc: &PendingCall,
        ctx: &ToolContext,
    ) -> (String, bool) {
        let args_preview = pc.args.to_string();
        let annotations = tool.annotations();

        // Enforce Estop + RateLimiter + ApprovalManager before executing
        if let Some(sec) = &self.security
            && let Err(denied) = sec.authorize_tool(
                &ctx.agent_id,
                &ctx.channel,
                &ctx.sender_id,
                &ctx.session_id,
                tool.name(),
                &args_preview,
                annotations.read_only,
            )
        {
            warn!(tool = %tool.name(), reason = %denied, "Tool execution blocked by SecurityContext");
            return (format!("Error: {}", denied), false);
        }

        // Per-tool timeout + panic isolation so a panicking/hung tool cannot crash or deadlock the session
        let fut = AssertUnwindSafe(tool.execute_with_context(pc.args.clone(), ctx)).catch_unwind();
        let outcome = tokio::time::timeout(
            std::time::Duration::from_secs(DEFAULT_TOOL_TIMEOUT_SECS),
            fut,
        )
        .await;

        let (content, success) = match outcome {
            Ok(Ok(Ok(res))) => {
                if res.success {
                    (res.output, true)
                } else {
                    (
                        format!(
                            "Error: {}",
                            res.error.unwrap_or_else(|| "unknown error".to_string())
                        ),
                        false,
                    )
                }
            }
            Ok(Ok(Err(e))) => (
                format!("Error executing tool '{}': {}", tool.name(), e),
                false,
            ),
            Ok(Err(_panic)) => {
                warn!(tool = %tool.name(), "Tool panicked during execution (isolated)");
                (
                    format!("Error: tool '{}' panicked unexpectedly", tool.name()),
                    false,
                )
            }
            Err(_) => (
                format!(
                    "Error: tool '{}' timed out after {}s",
                    tool.name(),
                    DEFAULT_TOOL_TIMEOUT_SECS
                ),
                false,
            ),
        };

        if let Some(sec) = &self.security {
            sec.audit_tool(&ctx.agent_id, tool.name(), &args_preview, success);
        }

        debug!(tool = %tool.name(), success, "Tool call completed");
        (content, success)
    }

    // ── Real memory recall wired into trailing dynamic SystemBlock ────────────

    async fn recall_context_block(&self, input: &str, scope: &RecallScope) -> Option<String> {
        if *scope == RecallScope::Clean {
            return None;
        }
        let memory = self.memory.as_ref()?;
        match memory
            .recall(input, 5, Some(&self.session_id), scope.clone())
            .await
        {
            Ok(entries) if !entries.is_empty() => {
                let mut out = String::from(
                    "## Recalled Long-Term Memory\n\
                     Relevant stored facts from previous sessions (use if applicable):\n",
                );
                for entry in entries {
                    let snippet = truncate(&entry.content, 300);
                    out.push_str(&format!("- [{}] {}\n", entry.key, snippet));
                }
                Some(out)
            }
            Ok(_) => None,
            Err(e) => {
                debug!(error = %e, "Auto memory recall skipped due to error");
                None
            }
        }
    }

    // ── History management (compaction writeback + atomic turn commit) ────────

    async fn commit_turn(&self, user_input: &str, assistant_reply: &str, topic_id: &str) {
        {
            let mut history = self.history.lock().unwrap_or_else(|e| e.into_inner());
            history.push(MessageEntry::new("user", user_input, topic_id));
            history.push(MessageEntry::new("assistant", assistant_reply, topic_id));
        }

        // Persist in-order (awaited) so append and compact never race in SQLite!
        if let Some(store) = &self.session_store {
            if let Err(e) = store.append(&self.session_id, "user", user_input).await {
                warn!(session_id = %self.session_id, error = %e, "Failed to persist user turn");
            }
            if let Err(e) = store
                .append(&self.session_id, "assistant", assistant_reply)
                .await
            {
                warn!(session_id = %self.session_id, error = %e, "Failed to persist assistant turn");
            }
        }
    }

    /// Synchronize compacted visible messages back into `self.history`, preserving
    /// hidden messages from other topics while replacing visible ones cleanly.
    fn sync_compacted_history(&self, compacted: &[ChatMessage], topic_id: &str) {
        let mut history = self.history.lock().unwrap_or_else(|e| e.into_inner());
        let hidden: Vec<MessageEntry> = history.iter().filter(|m| m.hidden).cloned().collect();
        history.clear();
        history.extend(hidden);
        // Keep only non-tool textual turns and summary checkpoints from compacted window
        // (excluding the current in-progress user message at the tail, which commit_turn writes).
        let keep_len = compacted.len().saturating_sub(1);
        for msg in &compacted[..keep_len] {
            if msg.tool_call_id.is_none() && msg.tool_calls.is_empty() && !msg.content.is_empty() {
                history.push(MessageEntry::new(
                    msg.role.clone(),
                    msg.content.clone(),
                    topic_id,
                ));
            }
        }
    }

    fn visible_messages(&self) -> Vec<ChatMessage> {
        self.history
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .filter(|m| !m.hidden)
            .map(|m| m.to_chat_message())
            .collect()
    }

    /// Hide messages from other topics and RESTORE messages belonging to `active_topic_id`.
    fn update_history_visibility_for_topic(&self, active_topic_id: &str) {
        let mut history = self.history.lock().unwrap_or_else(|e| e.into_inner());
        for entry in history.iter_mut() {
            entry.hidden = entry.topic_id != active_topic_id;
        }
    }

    async fn index_conversation(&self, user_input: &str, assistant_reply: &str, topic_id: &str) {
        let Some(memory) = self.memory.as_ref() else {
            return;
        };
        if assistant_reply.len() < MIN_INDEX_LEN {
            return;
        }
        let input_snippet = truncate(user_input, 300);
        let reply_snippet = truncate(assistant_reply, 500);
        let content = format!("User: {}\nAssistant: {}", input_snippet, reply_snippet);
        let key = format!("conv:{}:{}", self.session_id, uuid::Uuid::new_v4());
        if let Err(e) = memory
            .store(
                &key,
                &content,
                Category::Conversation,
                Some(&self.session_id),
                Some(topic_id),
            )
            .await
        {
            debug!(error = %e, "Failed to index conversation turn into memory");
        }
    }
}

// ── Cost estimation heuristic ─────────────────────────────────────────────────

/// Conservative USD cost estimate for daily budget enforcement (avoids false
/// zero-cost bypasses; discounted 90% on cached input tokens).
fn estimate_usage_cost_usd(u: Usage) -> f64 {
    let uncached_in = u.prompt_tokens.saturating_sub(u.cached_input_tokens) as f64;
    let cached_in = u.cached_input_tokens as f64;
    let out = u.completion_tokens as f64;
    // Blended reference rate: $3 / 1M uncached input, $0.30 / 1M cached input, $15 / 1M output.
    (uncached_in * 3.0 + cached_in * 0.3 + out * 15.0) / 1_000_000.0
}

// ── Clean intent & Context-window helpers ─────────────────────────────────────

fn detect_clean_intent(input: &str) -> bool {
    let lower = input.to_lowercase();
    let patterns = [
        "不要旧记忆",
        "忘记之前",
        "清空上下文",
        "从头开始聊",
        "重新开始聊",
        "ignore previous context",
        "clean slate",
        "forget previous",
        "reset context",
    ];
    patterns.iter().any(|p| lower.contains(p))
}

pub(crate) fn detect_context_window_error(err: &anyhow::Error) -> bool {
    let msg = err.to_string().to_lowercase();
    msg.contains("context_length_exceeded")
        || msg.contains("context window")
        || msg.contains("maximum context")
        || msg.contains("request_too_large")
        || msg.contains("request too large")
        || msg.contains("input is too long")
        || msg.contains("prompt is too long")
        || (msg.contains("token") && (msg.contains("exceed") || msg.contains("limit")))
        || (msg.contains("context") && msg.contains("length"))
        || (msg.contains("invalidparameter")
            && (msg.contains("token") || msg.contains("length") || msg.contains("context")))
        || msg.contains("exceeds the model's context length")
}

/// Emergency turn-boundary-safe compression (never severs `tool_calls` from `tool` results).
pub(crate) fn force_compress_messages(messages: &mut Vec<ChatMessage>) {
    if messages.len() <= 4 {
        return;
    }

    let has_system = messages
        .first()
        .map(|m| m.role == "system")
        .unwrap_or(false);
    let conv_start = if has_system { 1 } else { 0 };
    let conv_len = messages.len().saturating_sub(conv_start + 1);
    if conv_len == 0 {
        return;
    }

    let raw_end = conv_start + (conv_len / 2).max(1);
    let drain_end = crate::agents::compact::align_cut_to_turn_boundary(messages, raw_end)
        .min(messages.len().saturating_sub(1));

    if drain_end > conv_start {
        messages.drain(conv_start..drain_end);
        debug!(
            dropped = drain_end - conv_start,
            remaining = messages.len(),
            "force_compress_messages: dropped oldest conversation turns at turn boundary"
        );
    }
}

// ── Tiered Reflection (fixed: preserves system prompt & flattens tool turns) ─

pub(crate) fn needs_reflection_tier1(
    user_input: &str,
    response: &str,
    had_tool_error: bool,
    iterations_used: usize,
) -> bool {
    if had_tool_error {
        let lower_resp = response.to_lowercase();
        let acknowledges_failure = lower_resp.contains("error")
            || lower_resp.contains("fail")
            || lower_resp.contains("错误")
            || lower_resp.contains("失败")
            || lower_resp.contains("unable")
            || lower_resp.contains("cannot")
            || lower_resp.contains("无法");
        if !acknowledges_failure {
            return true;
        }
    }
    if iterations_used >= 2 {
        return true;
    }
    let lower_input = user_input.to_lowercase();
    let verification_keywords: &[&str] = &[
        "确认",
        "检查",
        "验证",
        "核实",
        "核查",
        "是否完成",
        "是否成功",
        "verify",
        "confirm",
        "make sure",
        "double check",
        "double-check",
        "validate",
    ];
    verification_keywords
        .iter()
        .any(|kw| lower_input.contains(kw))
}

async fn tiered_reflect(
    provider: &dyn Provider,
    model: &str,
    system: Option<&str>,
    user_input: &str,
    candidate_response: String,
    messages: &[ChatMessage],
) -> String {
    let check_system = "You are a quality-checker for an AI assistant. \
                        Answer ONLY 'YES' or 'NO'. \
                        YES = the assistant's response fully and correctly addressed the user's request. \
                        NO  = the response is incomplete, incorrect, or missed part of the request.";

    let check_prompt = format!(
        "User request: \"{}\"\n\nAssistant response:\n{}\n\nWas the task fully completed?",
        user_input.chars().take(400).collect::<String>(),
        candidate_response.chars().take(600).collect::<String>(),
    );

    let is_complete = match provider
        .chat_with_system(Some(check_system), &check_prompt, model, 0.0)
        .await
    {
        Ok(reply) => reply.trim().to_uppercase().starts_with("YES"),
        Err(_) => return candidate_response,
    };

    if is_complete {
        return candidate_response;
    }

    // Flatten tool turns into plain text messages so calling `provider.chat()` without
    // `tools` never causes Anthropic/OpenAI HTTP 400 errors.
    let mut fix_messages: Vec<ChatMessage> = messages
        .iter()
        .filter(|m| m.role != "system")
        .map(|m| {
            if m.tool_call_id.is_some() {
                ChatMessage::new(
                    "user",
                    format!("[Tool result]: {}", truncate(&m.content, 400)),
                )
            } else if !m.tool_calls.is_empty() {
                let summary = m
                    .tool_calls
                    .iter()
                    .map(|c| format!("{}({})", c.name, c.arguments))
                    .collect::<Vec<_>>()
                    .join(", ");
                ChatMessage::new(
                    "assistant",
                    format!("{} [Called tools: {}]", m.content, summary),
                )
            } else {
                ChatMessage::new(m.role.clone(), m.content.clone())
            }
        })
        .collect();

    fix_messages.push(ChatMessage::new(
        "user",
        format!(
            "Your previous response may be incomplete or incorrect.\n\n\
             User request: \"{}\"\n\n\
             Please provide a complete and accurate response addressing any gaps.",
            user_input.chars().take(300).collect::<String>(),
        ),
    ));

    let fix_req = ChatRequest::new(&fix_messages, system);
    match provider.chat(fix_req, model, 0.3).await {
        Ok(resp) => scrub_credentials(&resp.content),
        Err(_) => candidate_response,
    }
}

// ── Streaming & Tool-call normalization ──────────────────────────────────────

struct PendingCall {
    id: Option<String>,
    name: String,
    args: serde_json::Value,
}

async fn stream_or_call(
    provider: &dyn Provider,
    req: ChatRequest<'_>,
    tools: &[ToolSpec],
    model: &str,
    temp: f64,
    deltas: Option<&mpsc::Sender<AgentStreamEvent>>,
    cancel: &tokio_util::sync::CancellationToken,
) -> Result<ChatResponse> {
    use futures_util::StreamExt;

    let Some(sink) = deltas else {
        return tokio::select! {
            _ = cancel.cancelled() => Err(anyhow!("LLM request cancelled")),
            r = provider.chat_with_tools(req, tools, model, temp) => r,
        };
    };

    let mut stream = tokio::select! {
        _ = cancel.cancelled() => return Err(anyhow!("LLM stream open cancelled")),
        r = provider.chat_stream(req, tools, model, temp) => r?,
    };

    let mut scrubber = StreamingScrubber::default();
    let mut final_resp: Option<ChatResponse> = None;

    while let Some(item) = tokio::select! {
        _ = cancel.cancelled() => return Err(anyhow!("LLM stream cancelled")),
        next = stream.next() => next,
    } {
        match item? {
            StreamChunk::Delta(text) => {
                let safe = scrubber.push(&text);
                if !safe.is_empty() {
                    let _ = sink.send(AgentStreamEvent::TextDelta(safe)).await;
                }
            }
            StreamChunk::ReasoningDelta(reasoning) => {
                let safe = scrub_credentials(&reasoning);
                if !safe.is_empty() {
                    let _ = sink.send(AgentStreamEvent::ReasoningDelta(safe)).await;
                }
            }
            StreamChunk::Done(resp) => {
                let tail = scrubber.finish();
                if !tail.is_empty() {
                    let _ = sink.send(AgentStreamEvent::TextDelta(tail)).await;
                }
                final_resp = Some(resp);
            }
        }
    }

    final_resp.ok_or_else(|| anyhow!("stream ended without a Done chunk"))
}

fn collect_text_tool_calls(content: &str) -> Result<Vec<PendingCall>> {
    let parsed = crate::agents::parser::ToolCallParser::parse(content)?;
    let mut dedup = HashSet::<String>::new();
    let mut out = Vec::new();
    for call in &parsed {
        if !dedup.insert(call.to_string()) {
            warn!("Duplicate tool call skipped: {}", call["name"]);
            continue;
        }
        match call.get("name").and_then(|n| n.as_str()) {
            Some(name) => out.push(PendingCall {
                id: None,
                name: name.to_string(),
                args: call
                    .get("arguments")
                    .cloned()
                    .unwrap_or_else(|| serde_json::Value::Object(Default::default())),
            }),
            None => warn!("Tool call missing 'name' field, skipping"),
        }
    }
    Ok(out)
}

fn truncate(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        s.to_string()
    } else {
        let cut: String = s.chars().take(max_chars).collect();
        format!("{}…", cut)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use adaclaw_core::provider::ToolCall;

    #[test]
    fn context_window_error_does_not_misclassify_plain_invalid_parameter() {
        assert!(!detect_context_window_error(&anyhow!(
            "HTTP 400 InvalidParameter: tool_use_id is missing"
        )));
        assert!(detect_context_window_error(&anyhow!(
            "InvalidParameter: total tokens exceed max context length"
        )));
        assert!(detect_context_window_error(&anyhow!(
            "context_length_exceeded"
        )));
    }

    #[test]
    fn force_compress_never_splits_tool_call_pair() {
        let mut msgs = vec![
            ChatMessage::new("user", "u1"),
            ChatMessage::new("assistant", "a1"),
            ChatMessage::assistant_tool_calls(
                "",
                vec![ToolCall {
                    id: "c1".into(),
                    name: "shell".into(),
                    arguments: serde_json::json!({}),
                }],
            ),
            ChatMessage::tool_result("c1", "out"),
            ChatMessage::new("assistant", "a2"),
            ChatMessage::new("user", "u2"),
        ];
        force_compress_messages(&mut msgs);
        // The first remaining message must NOT be an orphaned tool result!
        assert!(msgs[0].tool_call_id.is_none());
    }

    #[test]
    fn topic_visibility_restores_previous_topic() {
        let engine = AgentEngine::new();
        {
            let mut h = engine.history.lock().unwrap();
            h.push(MessageEntry::new("user", "rust", "t1"));
            h.push(MessageEntry::new("user", "cooking", "t2"));
        }
        engine.update_history_visibility_for_topic("t2");
        assert_eq!(engine.visible_messages().len(), 1);
        assert_eq!(engine.visible_messages()[0].content, "cooking");

        // Switching back to t1 restores t1!
        engine.update_history_visibility_for_topic("t1");
        assert_eq!(engine.visible_messages().len(), 1);
        assert_eq!(engine.visible_messages()[0].content, "rust");
    }
}
