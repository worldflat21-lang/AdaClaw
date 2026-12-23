//! Byte-safe SSE line framing and streaming `<think>...</think>` tag splitter.
//!
//! Calling `String::from_utf8_lossy(&chunk)` on raw TCP/HTTP chunks corrupts
//! multi-byte UTF-8 characters (CJK, emoji) whenever a chunk boundary splits a
//! codepoint. [`SseLineBuffer`] buffers raw bytes and decodes UTF-8 only on
//! complete `\n`-delimited lines, eliminating split-chunk corruption.

/// Hard cap per SSE line (4 MiB) to protect against unbounded memory growth on
/// malformed upstream streams without newlines.
pub const MAX_SSE_LINE_BYTES: usize = 4 * 1024 * 1024;

/// Byte-level line buffer for Server-Sent Events and NDJSON streams.
#[derive(Default)]
pub struct SseLineBuffer {
    buf: Vec<u8>,
}

impl SseLineBuffer {
    pub fn new() -> Self {
        Self { buf: Vec::new() }
    }

    /// Append incoming raw bytes from the network. Returns `Err` if a single
    /// unterminated line exceeds [`MAX_SSE_LINE_BYTES`].
    pub fn push_bytes(&mut self, bytes: &[u8]) -> anyhow::Result<()> {
        if self.buf.len().saturating_add(bytes.len()) > MAX_SSE_LINE_BYTES {
            anyhow::bail!(
                "SSE line exceeded maximum buffer size ({} bytes)",
                MAX_SSE_LINE_BYTES
            );
        }
        self.buf.extend_from_slice(bytes);
        Ok(())
    }

    /// Pop the next complete line (terminated by `\n`), stripping any trailing `\r`.
    pub fn next_line(&mut self) -> Option<String> {
        let pos = self.buf.iter().position(|&b| b == b'\n')?;
        let mut line_bytes = self.buf.drain(..=pos).collect::<Vec<u8>>();
        // Drop trailing '\n'
        if line_bytes.last() == Some(&b'\n') {
            line_bytes.pop();
        }
        // Drop trailing '\r' (CRLF)
        if line_bytes.last() == Some(&b'\r') {
            line_bytes.pop();
        }
        Some(String::from_utf8_lossy(&line_bytes).into_owned())
    }

    /// Flush any remaining non-empty trailing line at stream EOF.
    pub fn flush_eof(&mut self) -> Option<String> {
        if self.buf.is_empty() {
            return None;
        }
        let mut line_bytes = std::mem::take(&mut self.buf);
        while matches!(line_bytes.last(), Some(b'\r' | b'\n')) {
            line_bytes.pop();
        }
        if line_bytes.is_empty() {
            None
        } else {
            Some(String::from_utf8_lossy(&line_bytes).into_owned())
        }
    }
}

/// Incremental state machine that separates `<think>...</think>` reasoning blocks
/// from visible assistant text across arbitrary streaming chunk boundaries.
#[derive(Default)]
pub struct ThinkTagStreamFilter {
    in_think: bool,
    pending: String,
    saw_visible: bool,
}

/// Output produced by feeding a text delta into [`ThinkTagStreamFilter`].
#[derive(Debug, Default, PartialEq, Eq)]
pub struct FilteredDelta {
    pub visible: String,
    pub reasoning: String,
}

impl ThinkTagStreamFilter {
    const OPEN_TAG: &'static str = "<think>";
    const CLOSE_TAG: &'static str = "</think>";

    pub fn push(&mut self, chunk: &str) -> FilteredDelta {
        let mut out = FilteredDelta::default();
        self.pending.push_str(chunk);

        loop {
            let tag = if self.in_think {
                Self::CLOSE_TAG
            } else {
                Self::OPEN_TAG
            };

            if let Some(pos) = self.pending.find(tag) {
                let before = self.pending[..pos].to_string();
                self.emit_segment(&before, &mut out);
                self.pending.drain(..pos + tag.len());
                self.in_think = !self.in_think;
                continue;
            }

            // Keep any trailing prefix that could be the start of `tag`.
            let keep = longest_tag_prefix_suffix(&self.pending, tag);
            let flush_len = self.pending.len() - keep;
            if flush_len > 0 {
                let safe = self.pending[..flush_len].to_string();
                self.emit_segment(&safe, &mut out);
                self.pending.drain(..flush_len);
            }
            break;
        }

        out
    }

    /// Flush any buffered tail once the stream ends.
    pub fn finish(&mut self) -> FilteredDelta {
        let mut out = FilteredDelta::default();
        if !self.pending.is_empty() {
            let tail = std::mem::take(&mut self.pending);
            self.emit_segment(&tail, &mut out);
        }
        out
    }

    fn emit_segment(&mut self, text: &str, out: &mut FilteredDelta) {
        if text.is_empty() {
            return;
        }
        if self.in_think {
            out.reasoning.push_str(text);
        } else {
            // Trim leading whitespace immediately after a closing </think> tag
            // before any visible text has been emitted.
            let slice = if !self.saw_visible {
                text.trim_start()
            } else {
                text
            };
            if !slice.is_empty() {
                self.saw_visible = true;
                out.visible.push_str(slice);
            }
        }
    }
}

/// Find the length (in bytes) of the longest suffix of `s` that is a proper
/// prefix of `tag` (ASCII tag, so byte slicing at suffix start is always valid UTF-8).
fn longest_tag_prefix_suffix(s: &str, tag: &str) -> usize {
    let max_len = s.len().min(tag.len().saturating_sub(1));
    for len in (1..=max_len).rev() {
        let start = s.len() - len;
        if s.is_char_boundary(start) && tag.starts_with(&s[start..]) {
            return len;
        }
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sse_line_buffer_preserves_split_multibyte_utf8() {
        let mut buf = SseLineBuffer::new();
        let line = "data: {\"text\":\"你好世界🚀\"}\r\n";
        let bytes = line.as_bytes();
        // Feed 1 byte at a time — guarantees every Chinese char and emoji is split across chunks.
        let mut out = Vec::new();
        for b in bytes {
            buf.push_bytes(&[*b]).unwrap();
            while let Some(l) = buf.next_line() {
                out.push(l);
            }
        }
        assert_eq!(out, vec!["data: {\"text\":\"你好世界🚀\"}"]);
    }

    #[test]
    fn sse_line_buffer_flushes_eof_without_trailing_newline() {
        let mut buf = SseLineBuffer::new();
        buf.push_bytes(b"data: [DONE]").unwrap();
        assert_eq!(buf.next_line(), None);
        assert_eq!(buf.flush_eof().as_deref(), Some("data: [DONE]"));
        assert_eq!(buf.flush_eof(), None);
    }

    #[test]
    fn think_tag_filter_handles_split_tags_and_cjk() {
        let mut f = ThinkTagStreamFilter::default();
        let mut vis = String::new();
        let mut rsn = String::new();
        for piece in ["<thi", "nk>先想", "一想</th", "ink>\n\n答", "案是 42"] {
            let d = f.push(piece);
            vis.push_str(&d.visible);
            rsn.push_str(&d.reasoning);
        }
        let tail = f.finish();
        vis.push_str(&tail.visible);
        rsn.push_str(&tail.reasoning);

        assert_eq!(rsn, "先想一想");
        assert_eq!(vis, "答案是 42");
    }
}
