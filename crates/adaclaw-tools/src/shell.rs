use adaclaw_core::tool::{Tool, ToolAnnotations, ToolContext, ToolResult};
use adaclaw_security::sandbox::workspace::{WorkspaceSandbox, normalize_verbatim};
use anyhow::{Result, anyhow};
use async_trait::async_trait;
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use tokio::io::AsyncReadExt;
use tokio::process::Command;

/// Maximum combined output length (chars) returned to the LLM.
pub const MAX_OUTPUT_CHARS: usize = 10_000;

/// Hard cap on raw bytes read from stdout / stderr per stream (1 MiB) so noisy
/// or infinite commands cannot OOM the daemon before timeout.
const MAX_STREAM_READ_BYTES: u64 = 1024 * 1024;

/// Maximum allowed `timeout_secs` for a single shell invocation.
const MAX_TIMEOUT_SECS: u64 = 300;

/// Minimal environment variables forwarded into child shell processes.
/// Deliberately excludes all API keys (`OPENAI_API_KEY`, `ANTHROPIC_API_KEY`,
/// `ADACLAW_*`, cloud credentials, etc.) so shell commands cannot trivially
/// exfiltrate host secrets.
const SAFE_ENV_ALLOWLIST: &[&str] = &[
    "PATH",
    "HOME",
    "USER",
    "LOGNAME",
    "SHELL",
    "TERM",
    "LANG",
    "LC_ALL",
    "LC_CTYPE",
    "TMPDIR",
    "TEMP",
    "TMP",
    "USERPROFILE",
    "SYSTEMROOT",
    "WINDIR",
    "COMSPEC",
    "PATHEXT",
    "CARGO_HOME",
    "RUSTUP_HOME",
];

pub(crate) fn truncate_output(raw: &str) -> String {
    let char_count = raw.chars().count();
    if char_count <= MAX_OUTPUT_CHARS {
        return raw.to_string();
    }
    let truncated: String = raw.chars().take(MAX_OUTPUT_CHARS).collect();
    format!(
        "{}\n... [output truncated: showing {}/{} chars]",
        truncated, MAX_OUTPUT_CHARS, char_count
    )
}

/// Resolve the workspace root (`ADACLAW_WORKSPACE` env var or `./workspace`).
pub fn workspace_root() -> PathBuf {
    if let Ok(p) = std::env::var("ADACLAW_WORKSPACE") {
        let pb = PathBuf::from(p);
        if pb.exists() {
            return normalize_verbatim(&pb.canonicalize().unwrap_or(pb));
        }
        return normalize_verbatim(&pb);
    }
    let default = std::env::current_dir()
        .unwrap_or_else(|_| PathBuf::from("."))
        .join("workspace");
    if default.exists() {
        normalize_verbatim(&default.canonicalize().unwrap_or(default))
    } else {
        normalize_verbatim(&default)
    }
}

/// Lexically normalize `.` and `..` without touching the filesystem.
pub fn normalize_path(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            std::path::Component::ParentDir => {
                out.pop();
            }
            std::path::Component::CurDir => {}
            c => out.push(c),
        }
    }
    out
}

/// Ensure `user_path` stays strictly inside `workspace`.
///
/// Delegates to [`WorkspaceSandbox::validate_path`] when the workspace exists
/// (which canonicalizes the deepest existing ancestor, blocks dangling symlinks,
/// and normalizes Windows `\\?\` verbatim prefixes). Falls back to strict lexical
/// containment + system-directory checks if the workspace hasn't been created yet.
pub fn safe_path(workspace: &Path, user_path: &str) -> Result<PathBuf> {
    if user_path.contains('\0') {
        return Err(anyhow!("Path contains null byte"));
    }

    if workspace.exists() {
        let sandbox = WorkspaceSandbox::new(workspace)?;
        return sandbox.validate_path(user_path);
    }

    // Workspace does not exist on disk yet (unit tests / first write).
    let ws_norm = normalize_verbatim(&normalize_path(workspace));
    let candidate = if Path::new(user_path).is_absolute() {
        normalize_verbatim(&normalize_path(Path::new(user_path)))
    } else {
        normalize_verbatim(&normalize_path(&ws_norm.join(user_path)))
    };

    if !candidate.starts_with(&ws_norm) {
        return Err(anyhow!(
            "Path escape detected: '{}' is outside workspace",
            user_path
        ));
    }

    Ok(candidate)
}

/// Apply safe minimal environment variables to a child `Command` (scrubbing secrets).
pub(crate) fn apply_sanitized_env(
    cmd: &mut Command,
    extra_env: Option<&std::collections::HashMap<String, String>>,
) {
    cmd.env_clear();
    for key in SAFE_ENV_ALLOWLIST {
        if let Ok(val) = std::env::var(key) {
            cmd.env(key, val);
        }
    }
    if let Some(extra) = extra_env {
        for (k, v) in extra {
            cmd.env(k, v);
        }
    }
}

// ── ShellTool ─────────────────────────────────────────────────────────────────

pub struct ShellTool {
    workspace: PathBuf,
}

impl Default for ShellTool {
    fn default() -> Self {
        Self::new()
    }
}

impl ShellTool {
    pub fn new() -> Self {
        Self {
            workspace: workspace_root(),
        }
    }

    pub fn with_workspace(workspace: PathBuf) -> Self {
        Self { workspace }
    }
}

#[async_trait]
impl Tool for ShellTool {
    fn name(&self) -> &str {
        "shell"
    }

    fn description(&self) -> &str {
        "Execute a shell command in the workspace directory with sanitized environment, bounded output, and timeout."
    }

    fn annotations(&self) -> ToolAnnotations {
        ToolAnnotations::destructive()
    }

    fn parameters_schema(&self) -> Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "command": {
                    "type": "string",
                    "description": "Shell command to execute"
                },
                "timeout_secs": {
                    "type": "integer",
                    "description": "Optional timeout in seconds (1–300, default: 30)",
                    "minimum": 1,
                    "maximum": 300,
                    "default": 30
                }
            },
            "required": ["command"]
        })
    }

    async fn execute(&self, args: Value) -> Result<ToolResult> {
        self.execute_with_context(args, &ToolContext::default())
            .await
    }

    async fn execute_with_context(&self, args: Value, ctx: &ToolContext) -> Result<ToolResult> {
        let command = args["command"]
            .as_str()
            .ok_or_else(|| anyhow!("Missing 'command' argument"))?;

        let timeout_secs = match args.get("timeout_secs") {
            None | Some(Value::Null) => 30u64,
            Some(v) => match v.as_u64() {
                Some(n) => n.clamp(1, MAX_TIMEOUT_SECS),
                None => {
                    return Ok(ToolResult {
                        success: false,
                        output: String::new(),
                        error: Some("Invalid 'timeout_secs': must be a positive integer".into()),
                    });
                }
            },
        };

        if !self.workspace.exists() {
            tokio::fs::create_dir_all(&self.workspace).await?;
        }

        #[cfg(unix)]
        let mut cmd = {
            let mut c = Command::new("sh");
            c.arg("-c").arg(command);
            c
        };

        #[cfg(windows)]
        let mut cmd = {
            // Switch console code page to UTF-8 (65001) so CJK output is not garbled.
            let mut c = Command::new("cmd");
            c.args(["/C", &format!("chcp 65001 >nul & {}", command)]);
            c
        };

        cmd.current_dir(&self.workspace)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);

        // Scrub host API keys and secrets from child process environment.
        apply_sanitized_env(&mut cmd, None);

        let mut child = match cmd.spawn() {
            Ok(c) => c,
            Err(e) => {
                return Ok(ToolResult {
                    success: false,
                    output: String::new(),
                    error: Some(format!("Failed to spawn process: {}", e)),
                });
            }
        };

        let mut stdout_pipe = child.stdout.take();
        let mut stderr_pipe = child.stderr.take();

        // Stream stdout/stderr with hard 1 MiB caps in parallel so pipes never deadlock or OOM.
        let read_stdout = async move {
            let mut buf = Vec::new();
            if let Some(ref mut pipe) = stdout_pipe {
                let _ = pipe.take(MAX_STREAM_READ_BYTES).read_to_end(&mut buf).await;
            }
            buf
        };
        let read_stderr = async move {
            let mut buf = Vec::new();
            if let Some(ref mut pipe) = stderr_pipe {
                let _ = pipe.take(MAX_STREAM_READ_BYTES).read_to_end(&mut buf).await;
            }
            buf
        };

        let run_fut = async {
            let (out_bytes, err_bytes, status) =
                tokio::join!(read_stdout, read_stderr, child.wait());
            (out_bytes, err_bytes, status)
        };

        let outcome = tokio::select! {
            _ = ctx.cancel.cancelled() => {
                let _ = child.kill().await;
                return Ok(ToolResult {
                    success: false,
                    output: String::new(),
                    error: Some("Command cancelled".into()),
                });
            }
            res = tokio::time::timeout(std::time::Duration::from_secs(timeout_secs), run_fut) => res,
        };

        match outcome {
            Ok((out_bytes, err_bytes, Ok(status))) => {
                let stdout = String::from_utf8_lossy(&out_bytes).to_string();
                let stderr = String::from_utf8_lossy(&err_bytes).to_string();

                let raw_combined = if stderr.is_empty() {
                    stdout
                } else if stdout.is_empty() {
                    format!("[stderr] {}", stderr)
                } else {
                    format!("{}\n[stderr] {}", stdout, stderr)
                };

                let combined = truncate_output(&raw_combined);
                Ok(ToolResult {
                    success: status.success(),
                    output: combined,
                    error: if status.success() {
                        None
                    } else {
                        Some(format!("Exit code: {}", status.code().unwrap_or(-1)))
                    },
                })
            }
            Ok((_, _, Err(e))) => Ok(ToolResult {
                success: false,
                output: String::new(),
                error: Some(format!("Failed waiting for process: {}", e)),
            }),
            Err(_) => {
                let _ = child.kill().await;
                Ok(ToolResult {
                    success: false,
                    output: String::new(),
                    error: Some(format!("Command timed out after {}s", timeout_secs)),
                })
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_truncate_output_unicode_and_limits() {
        let exact: String = std::iter::repeat_n('中', MAX_OUTPUT_CHARS).collect();
        assert_eq!(truncate_output(&exact), exact);

        let over: String = std::iter::repeat_n('字', MAX_OUTPUT_CHARS + 5).collect();
        let res = truncate_output(&over);
        assert!(res.contains(&format!(
            "showing {}/{} chars",
            MAX_OUTPUT_CHARS,
            MAX_OUTPUT_CHARS + 5
        )));
    }

    #[test]
    fn test_safe_path_rejects_null_and_traversal() {
        let dir = tempfile::tempdir().unwrap();
        assert!(safe_path(dir.path(), "file\0name").is_err());
        assert!(safe_path(dir.path(), "../../etc/passwd").is_err());
        assert!(safe_path(dir.path(), "nested/new_file.txt").is_ok());
    }

    #[test]
    fn test_normalize_path() {
        assert_eq!(
            normalize_path(Path::new("/workspace/subdir/../file.txt")),
            PathBuf::from("/workspace/file.txt")
        );
    }
}
