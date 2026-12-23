//! Credential scrubber — removes sensitive values from strings, tool outputs,
//! streaming deltas, and audit logs before returning or persisting them.

use regex::Regex;
use std::sync::LazyLock;

// ── Regexes ───────────────────────────────────────────────────────────────────

/// PEM private key blocks (RSA, EC, OPENSSH, PKCS8, etc.).
static PEM_PRIVATE_KEY_REGEX: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?s)-----BEGIN [A-Z0-9 ]*PRIVATE KEY-----.*?-----END [A-Z0-9 ]*PRIVATE KEY-----")
        .expect("Invalid PEM_PRIVATE_KEY_REGEX")
});

/// Standalone high-confidence vendor secret prefixes (unlabeled tokens/keys).
static VENDOR_TOKEN_REGEX: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"\b(sk-proj-[A-Za-z0-9_\-]{16,}|sk-ant-[A-Za-z0-9_\-]{16,}|sk-or-v1-[A-Za-z0-9]{16,}|ghp_[A-Za-z0-9]{20,}|github_pat_[A-Za-z0-9_]{20,}|gho_[A-Za-z0-9]{20,}|AKIA[0-9A-Z]{16}|xox[baprs]-[A-Za-z0-9\-]{10,}|AIza[0-9A-Za-z\-_]{30,})\b",
    )
    .expect("Invalid VENDOR_TOKEN_REGEX")
});

/// Matches `Authorization: Bearer <token>` and `Basic <base64>`.
static BEARER_REGEX: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)((?:Bearer|Basic)\s+)([A-Za-z0-9\-_\.+/]{10,}=*)")
        .expect("Invalid BEARER_REGEX")
});

/// Matches URL-embedded credentials across HTTP, DB, cache, broker, and FTP schemes.
static URL_CRED_REGEX: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)((?:https?|postgres(?:ql)?|mysql|redis|rediss|amqp|amqps|mongodb(?:\+srv)?|s?ftp)://[^:@\s]+:)([^@\s]{4,})(@)",
    )
    .expect("Invalid URL_CRED_REGEX")
});

/// Matches key=value and key: value pairs for sensitive key names.
static SENSITIVE_KV_REGEX: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"(?i)(token|api[_-]?key|api[_-]?secret|password|passwd|passphrase|secret|credential[s]?|private[_-]?key|access[_-]?key|client[_-]?secret|auth[_\-](?:token|key|secret)|x[_-]?api[_-]?key|webhook[_-]?secret|signing[_-]?secret|session[_-]?(?:token|key|secret)|refresh[_-]?token|encrypt(?:ion)?[_-]?key|database[_-]?(?:url|password|pass)|db[_-]?pass(?:word)?|smtp[_-]?pass(?:word)?)["']?\s*([=:]\s*["']?)([^\s,;"'\n\r]{4,})"#,
    )
    .expect("Invalid SENSITIVE_KV_REGEX")
});

// ── Public API ────────────────────────────────────────────────────────────────

/// Scrub sensitive credentials from a string.
pub fn scrub_credentials(input: &str) -> String {
    if input.is_empty() {
        return String::new();
    }

    // Pass 0: PEM private key blocks
    let after_pem = PEM_PRIVATE_KEY_REGEX.replace_all(input, "[REDACTED_PRIVATE_KEY]");

    // Pass 1: Bearer / Basic auth headers
    let after_bearer = BEARER_REGEX.replace_all(&after_pem, |caps: &regex::Captures| {
        let prefix = safe_prefix(&caps[2], 4);
        format!("{}{}****", &caps[1], prefix)
    });

    // Pass 2: URL-embedded credentials (HTTP, Postgres, Redis, AMQP, etc.)
    let after_url = URL_CRED_REGEX.replace_all(&after_bearer, |caps: &regex::Captures| {
        let prefix = safe_prefix(&caps[2], 4);
        format!("{}{}****{}", &caps[1], prefix, &caps[3])
    });

    // Pass 3: key=value / key: "value" patterns
    let after_kv = SENSITIVE_KV_REGEX.replace_all(&after_url, |caps: &regex::Captures| {
        let key = &caps[1];
        let sep = &caps[2];
        let val = &caps[3];
        let prefix = safe_prefix(val, 4);
        format!("{}{}{}****", key, sep, prefix)
    });

    // Pass 4: Standalone unlabeled vendor tokens (sk-proj-..., ghp_..., AKIA..., xoxb-..., etc.)
    let after_vendor = VENDOR_TOKEN_REGEX.replace_all(&after_kv, |caps: &regex::Captures| {
        let prefix = safe_prefix(&caps[1], 4);
        format!("{}****", prefix)
    });

    after_vendor.into_owned()
}

/// Sliding-window streaming credential scrubber for SSE text deltas.
///
/// Holds back a small tail buffer (`HOLD_BACK_BYTES`) so secrets split across
/// adjacent SSE tokens are scrubbed before being emitted to clients.
pub struct StreamingScrubber {
    buf: String,
    hold_back: usize,
}

impl Default for StreamingScrubber {
    fn default() -> Self {
        Self::new(96)
    }
}

impl StreamingScrubber {
    pub fn new(hold_back: usize) -> Self {
        Self {
            buf: String::new(),
            hold_back,
        }
    }

    /// Feed a streaming delta and return the scrubbed safe prefix ready to emit.
    pub fn push(&mut self, delta: &str) -> String {
        self.buf.push_str(delta);
        if self.buf.len() <= self.hold_back {
            return String::new();
        }
        // Scrub the entire window so patterns spanning the boundary are caught.
        let scrubbed = scrub_credentials(&self.buf);
        if scrubbed.len() <= self.hold_back {
            self.buf = scrubbed;
            return String::new();
        }
        // Find a safe UTF-8 char boundary (preferably whitespace/newline) before the tail.
        let mut split_at = scrubbed.len() - self.hold_back;
        while split_at > 0 && !scrubbed.is_char_boundary(split_at) {
            split_at -= 1;
        }
        // Prefer splitting on whitespace/newline inside the safe zone so we don't bisect a token.
        if let Some(ws) = scrubbed[..split_at].rfind(|c: char| c.is_whitespace()) {
            split_at = ws + 1;
        }
        let emit = scrubbed[..split_at].to_string();
        self.buf = scrubbed[split_at..].to_string();
        emit
    }

    /// Flush all remaining buffered text at the end of the stream (scrubbed).
    pub fn finish(&mut self) -> String {
        let tail = std::mem::take(&mut self.buf);
        scrub_credentials(&tail)
    }
}

fn safe_prefix(s: &str, n: usize) -> &str {
    let end = s
        .char_indices()
        .nth(n)
        .map(|(idx, _)| idx)
        .unwrap_or(s.len());
    &s[..end]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_api_key_and_bearer_and_url() {
        let out = scrub_credentials("api_key=sk-abcdefghijklmnop");
        assert!(out.contains("sk-a****"), "got: {out}");
        assert!(!out.contains("sk-abcdefghijklmnop"));

        let b = scrub_credentials("Authorization: Bearer eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9");
        assert!(b.contains("Bearer eyJh****"), "got: {b}");

        let pg = scrub_credentials("postgres://admin:supersecretpw@db.internal:5432/prod");
        assert!(!pg.contains("supersecretpw"), "got: {pg}");
        assert!(pg.contains("admin:supe****@db.internal"), "got: {pg}");
    }

    #[test]
    fn test_standalone_vendor_keys_and_pem() {
        let gh = scrub_credentials("Here is my key ghp_1234567890abcdefghijklmnop");
        assert!(!gh.contains("1234567890"));
        assert!(gh.contains("ghp_****"));

        let aws = scrub_credentials("AWS AKIAIOSFODNN7EXAMPLE leaked");
        assert!(!aws.contains("AKIAIOSFODNN7EXAMPLE"));
        assert!(aws.contains("AKIA****"));

        let pem = scrub_credentials(
            "-----BEGIN RSA PRIVATE KEY-----\nMIIEowIBAAKCAQEA...\n-----END RSA PRIVATE KEY-----",
        );
        assert_eq!(pem, "[REDACTED_PRIVATE_KEY]");
    }

    #[test]
    fn test_streaming_scrubber_catches_split_secret() {
        let mut s = StreamingScrubber::new(32);
        let mut out = String::new();
        for chunk in [
            "Hello ",
            "api_key=",
            "sk-proj-",
            "1234567890abcdef",
            "123456 done.",
        ] {
            out.push_str(&s.push(chunk));
        }
        out.push_str(&s.finish());
        assert!(!out.contains("1234567890abcdef"), "leaked secret: {out}");
        assert!(out.contains("done."), "tail preserved: {out}");
    }
}
