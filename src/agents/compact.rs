//! Two-tier, turn-boundary-safe context compaction.
//!
//! - **Tier 0 (zero-LLM-cost tool-output pruning)**: Before calling an LLM
//!   summarizer, clears bulky old `role == "tool"` outputs beyond the recent
//!   tail (`RECENT_TOOL_KEEP`), preserving tool names/IDs while recovering tens
//!   of thousands of tokens instantly.
//! - **Tier 1 (model-context-window-aware rolling summary)**: Triggered when
//!   message count >= `ROLLING_THRESHOLD` OR reported `prompt_tokens` exceeds
//!   65% of the model's context window. Always aligns cut indices to **turn
//!   boundaries** so an `assistant(tool_calls)` is never separated from its
//!   matching `role == "tool"` results (preventing HTTP 400s). Includes tool
//!   call names/args in the archivist transcript, and writes the checkpoint as
//!   a `user` summary message (compatible with OpenAI, Anthropic, and Gemini).

use adaclaw_core::provider::{ChatMessage, Provider};
use anyhow::Result;

const HARD_MAX_HISTORY: usize = 60;
const ROLLING_THRESHOLD: usize = 30;
const ROLLING_KEEP: usize = 15;
const HARD_KEEP_RECENT: usize = 20;
const RECENT_TOOL_KEEP: usize = 6;
const PRUNE_TOOL_CHAR_THRESHOLD: usize = 800;

/// Move a cut index forward/backward so it never lands inside an
/// `assistant(tool_calls)` -> `tool` result group.
///
/// Guarantees that `history[cut]` is NOT a `role == "tool"` message (so nothing
/// kept at the tail is an orphaned tool result without its parent assistant call).
pub fn align_cut_to_turn_boundary(history: &[ChatMessage], mut cut: usize) -> usize {
    let len = history.len();
    if cut >= len {
        return len;
    }
    // Advance past any trailing `role == "tool"` messages whose assistant call was cut.
    while cut < len && (history[cut].role == "tool" || history[cut].tool_call_id.is_some()) {
        cut += 1;
    }
    // Also don't leave a lone `assistant` with `tool_calls` at the exact end of the dropped slice
    // if its tools would be kept (handled above), or at the start of the kept slice without tools.
    cut
}

/// Tier-0 micro-compaction: prune bulky old tool outputs (zero LLM cost).
///
/// Returns the number of tool results pruned.
pub fn prune_old_tool_outputs(history: &mut [ChatMessage]) -> usize {
    if history.len() <= RECENT_TOOL_KEEP {
        return 0;
    }
    let cutoff = history.len() - RECENT_TOOL_KEEP;
    let mut pruned = 0usize;
    for msg in &mut history[..cutoff] {
        if (msg.role == "tool" || msg.tool_call_id.is_some())
            && msg.content.len() > PRUNE_TOOL_CHAR_THRESHOLD
            && !msg.content.starts_with("[Tool output pruned:")
        {
            let orig_chars = msg.content.chars().count();
            let preview: String = msg.content.chars().take(160).collect();
            msg.content = format!(
                "[Tool output pruned: {} chars omitted; preview: {}…]",
                orig_chars,
                preview.replace('\n', " ")
            );
            pruned += 1;
        }
    }
    pruned
}

/// Turn-boundary-safe hard trim fallback (no LLM call).
pub fn trim_history(history: &mut Vec<ChatMessage>) {
    if history.len() > HARD_MAX_HISTORY {
        let raw_end = history.len() - HARD_KEEP_RECENT;
        let drain_end = align_cut_to_turn_boundary(history, raw_end).min(history.len());
        if drain_end > 1 && drain_end < history.len() {
            history.drain(1..drain_end);
        }
    }
}

/// Compute soft compaction token threshold from the model's context window
/// (65% of context window, clamped to `[20_000, 120_000]`).
fn token_threshold_for(provider: &dyn Provider, model: &str) -> u32 {
    let cw = provider.context_window_for(model);
    ((cw as f64 * 0.65) as u32).clamp(20_000, 120_000)
}

/// Two-tier rolling compaction. Returns `Ok(Some(summary))` when a new summary
/// checkpoint was produced, or `Ok(None)` when no LLM compaction occurred.
pub async fn rolling_compact(
    history: &mut Vec<ChatMessage>,
    provider: &dyn Provider,
    model: &str,
    prompt_tokens: Option<u32>,
) -> Result<Option<String>> {
    let token_threshold = token_threshold_for(provider, model);
    let over_count = history.len() >= ROLLING_THRESHOLD;
    let over_tokens = prompt_tokens.is_some_and(|t| t >= token_threshold);

    if !over_count && !over_tokens {
        return Ok(None);
    }

    // Tier 0: Prune bulky old tool outputs first (zero LLM cost).
    let pruned = prune_old_tool_outputs(history);
    if pruned > 0 {
        tracing::debug!(
            pruned,
            "Tier-0 micro-compaction pruned bulky old tool outputs"
        );
        // If triggered solely by tokens (not message count), let the next turn re-measure.
        if !over_count && history.len() < ROLLING_THRESHOLD {
            return Ok(None);
        }
    }

    let raw_end = history.len().saturating_sub(ROLLING_KEEP).max(2);
    let sum_end = align_cut_to_turn_boundary(history, raw_end);

    if sum_end <= 1 || sum_end >= history.len() {
        return Ok(None);
    }

    let to_summarise = &history[1..sum_end];

    if to_summarise.len() == 1
        && to_summarise[0]
            .content
            .starts_with("[Conversation summary]")
    {
        return Ok(None);
    }

    // Include tool_calls metadata so the archivist knows which commands/queries ran.
    let text_to_summarise: String = to_summarise
        .iter()
        .map(|m| {
            if !m.tool_calls.is_empty() {
                let calls = m
                    .tool_calls
                    .iter()
                    .map(|c| format!("{}({})", c.name, c.arguments))
                    .collect::<Vec<_>>()
                    .join(", ");
                if m.content.is_empty() {
                    format!("[assistant tool_calls]: {}", calls)
                } else {
                    format!("[assistant]: {} | tool_calls: {}", m.content, calls)
                }
            } else {
                format!("[{}]: {}", m.role, m.content)
            }
        })
        .collect::<Vec<_>>()
        .join("\n");

    let prompt = format!(
        "Produce a structured summary of the conversation segment below with these headings:\n\
         - **Goals & User Preferences**\n\
         - **Key Decisions & Facts**\n\
         - **Files / Commands / Tool Findings**\n\
         - **Open Tasks**\n\n\
         Be dense, factual, and brief.\n\n{}",
        text_to_summarise
    );

    match provider
        .chat_with_system(
            Some(
                "You are a precise conversation archivist. Capture every key fact, file path, \
                 decision, and tool outcome concisely.",
            ),
            &prompt,
            model,
            0.2,
        )
        .await
    {
        Ok(summary) => {
            let formatted = format!("[Conversation summary]: {}", summary.trim());
            let before = history.len();
            history.drain(1..sum_end);
            // Insert as a `user` checkpoint rather than mid-conversation `system`
            // so Anthropic, Gemini, and strict OpenAI endpoints accept it cleanly.
            history.insert(1, ChatMessage::new("user", formatted.clone()));
            tracing::debug!(
                before,
                after = history.len(),
                summarised = sum_end - 1,
                "rolling_compact: history compacted cleanly at turn boundary"
            );
            Ok(Some(formatted))
        }
        Err(e) => {
            tracing::warn!(
                error = %e,
                "rolling_compact: LLM summarisation failed, falling back to hard trim"
            );
            trim_history(history);
            Ok(None)
        }
    }
}

/// Convenience wrapper: runs two-tier compaction + hard-trim safety net.
/// Returns `Ok(Some(summary))` when a new summary checkpoint was generated.
pub async fn auto_compact_history(
    history: &mut Vec<ChatMessage>,
    provider: &dyn Provider,
    model: &str,
    prompt_tokens: Option<u32>,
) -> Result<Option<String>> {
    let summary = rolling_compact(history, provider, model, prompt_tokens).await?;
    if history.len() > HARD_MAX_HISTORY {
        trim_history(history);
    }
    Ok(summary)
}

#[cfg(test)]
mod tests {
    use super::*;
    use adaclaw_core::provider::ToolCall;

    #[test]
    fn align_cut_never_orphans_tool_results() {
        let h = vec![
            ChatMessage::new("user", "hi"),
            ChatMessage::assistant_tool_calls(
                "",
                vec![ToolCall {
                    id: "c1".into(),
                    name: "shell".into(),
                    arguments: serde_json::json!({"command": "ls"}),
                }],
            ),
            ChatMessage::tool_result("c1", "file1"),
            ChatMessage::new("assistant", "done"),
            ChatMessage::new("user", "next"),
        ];
        // Cut at index 2 (on the tool_result) must advance past it to index 3!
        assert_eq!(align_cut_to_turn_boundary(&h, 2), 3);
    }

    #[test]
    fn tier0_prunes_old_bulky_tool_outputs_only() {
        let mut h = Vec::new();
        for i in 0..10 {
            h.push(ChatMessage::tool_result(
                format!("c{i}"),
                "x".repeat(PRUNE_TOOL_CHAR_THRESHOLD + 200),
            ));
        }
        let pruned = prune_old_tool_outputs(&mut h);
        assert_eq!(pruned, 10 - RECENT_TOOL_KEEP);
        assert!(h[0].content.starts_with("[Tool output pruned:"));
        assert!(!h[9].content.starts_with("[Tool output pruned:"));
    }
}
