//! Workspace-scoped file tools: `file_read`, `file_write`, `file_edit`,
//! `file_list`, `glob`, and `grep`.

use crate::shell::{safe_path, truncate_output, workspace_root};
use adaclaw_core::tool::{Tool, ToolAnnotations, ToolResult};
use anyhow::{Result, anyhow};
use async_trait::async_trait;
use regex::Regex;
use serde_json::Value;
use std::path::{Path, PathBuf};

/// Hard size cap for `file_read` (512 KiB) to prevent OOM / context bombing.
const MAX_READ_FILE_BYTES: u64 = 512 * 1024;
const MAX_LIST_ENTRIES: usize = 500;
const MAX_GLOB_MATCHES: usize = 200;
const MAX_GREP_MATCHES: usize = 100;
const SKIP_DIRS: &[&str] = &[".git", "target", "node_modules", ".venv", "__pycache__"];

// ── FileReadTool ──────────────────────────────────────────────────────────────

pub struct FileReadTool {
    workspace: PathBuf,
}

impl Default for FileReadTool {
    fn default() -> Self {
        Self::new()
    }
}

impl FileReadTool {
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
impl Tool for FileReadTool {
    fn name(&self) -> &str {
        "file_read"
    }

    fn description(&self) -> &str {
        "Read a file within the workspace. Supports optional 1-based line `offset` and `limit` for reading large files cleanly."
    }

    fn annotations(&self) -> ToolAnnotations {
        ToolAnnotations::read_only()
    }

    fn parameters_schema(&self) -> Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "path": {
                    "type": "string",
                    "description": "File path relative to workspace root"
                },
                "offset": {
                    "type": "integer",
                    "description": "Optional 1-based starting line number",
                    "minimum": 1
                },
                "limit": {
                    "type": "integer",
                    "description": "Optional maximum number of lines to return",
                    "minimum": 1
                }
            },
            "required": ["path"]
        })
    }

    async fn execute(&self, args: Value) -> Result<ToolResult> {
        let path_str = args["path"]
            .as_str()
            .ok_or_else(|| anyhow!("Missing 'path' argument"))?;

        let offset = match args.get("offset") {
            None | Some(Value::Null) => None,
            Some(v) => match v.as_u64() {
                Some(n) if n >= 1 => Some(n as usize),
                _ => {
                    return Ok(ToolResult {
                        success: false,
                        output: String::new(),
                        error: Some("'offset' must be an integer >= 1".into()),
                    });
                }
            },
        };

        let limit = match args.get("limit") {
            None | Some(Value::Null) => None,
            Some(v) => match v.as_u64() {
                Some(n) if n >= 1 => Some(n as usize),
                _ => {
                    return Ok(ToolResult {
                        success: false,
                        output: String::new(),
                        error: Some("'limit' must be an integer >= 1".into()),
                    });
                }
            },
        };

        let abs_path = match safe_path(&self.workspace, path_str) {
            Ok(p) => p,
            Err(e) => {
                return Ok(ToolResult {
                    success: false,
                    output: String::new(),
                    error: Some(e.to_string()),
                });
            }
        };

        let meta = match tokio::fs::metadata(&abs_path).await {
            Ok(m) => m,
            Err(e) => {
                return Ok(ToolResult {
                    success: false,
                    output: String::new(),
                    error: Some(format!("Failed to stat '{}': {}", path_str, e)),
                });
            }
        };

        if meta.len() > MAX_READ_FILE_BYTES && offset.is_none() && limit.is_none() {
            return Ok(ToolResult {
                success: false,
                output: String::new(),
                error: Some(format!(
                    "File '{}' is too large ({} bytes > {} byte limit). Specify `offset` and `limit` to read a slice.",
                    path_str,
                    meta.len(),
                    MAX_READ_FILE_BYTES
                )),
            });
        }

        match tokio::fs::read_to_string(&abs_path).await {
            Ok(content) => {
                let output = if offset.is_some() || limit.is_some() {
                    let start = offset.unwrap_or(1).saturating_sub(1);
                    let max_lines = limit.unwrap_or(200);
                    let lines: Vec<&str> = content.lines().collect();
                    let total = lines.len();
                    let slice = lines
                        .iter()
                        .enumerate()
                        .skip(start)
                        .take(max_lines)
                        .map(|(i, line)| format!("{}: {}", i + 1, line))
                        .collect::<Vec<_>>()
                        .join("\n");
                    truncate_output(&format!(
                        "[Showing lines {}–{} of {}]\n{}",
                        (start + 1).min(total),
                        (start + max_lines).min(total),
                        total,
                        slice
                    ))
                } else {
                    truncate_output(&content)
                };
                Ok(ToolResult {
                    success: true,
                    output,
                    error: None,
                })
            }
            Err(e) => Ok(ToolResult {
                success: false,
                output: String::new(),
                error: Some(format!("Failed to read '{}': {}", path_str, e)),
            }),
        }
    }
}

// ── FileWriteTool ─────────────────────────────────────────────────────────────

pub struct FileWriteTool {
    workspace: PathBuf,
}

impl Default for FileWriteTool {
    fn default() -> Self {
        Self::new()
    }
}

impl FileWriteTool {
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
impl Tool for FileWriteTool {
    fn name(&self) -> &str {
        "file_write"
    }

    fn description(&self) -> &str {
        "Write content to a file within the workspace (atomic overwrite or append). Creates parent directories as needed."
    }

    fn annotations(&self) -> ToolAnnotations {
        ToolAnnotations::mutating()
    }

    fn parameters_schema(&self) -> Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "path": {
                    "type": "string",
                    "description": "File path relative to workspace root"
                },
                "content": {
                    "type": "string",
                    "description": "Content to write to the file"
                },
                "append": {
                    "type": "boolean",
                    "description": "Append to file instead of overwriting (default: false)",
                    "default": false
                }
            },
            "required": ["path", "content"]
        })
    }

    async fn execute(&self, args: Value) -> Result<ToolResult> {
        let path_str = args["path"]
            .as_str()
            .ok_or_else(|| anyhow!("Missing 'path' argument"))?;
        let content = args["content"]
            .as_str()
            .ok_or_else(|| anyhow!("Missing 'content' argument"))?;

        // Strict boolean validation: prevent `"true"` string from silently overwriting a file!
        let append = match args.get("append") {
            None | Some(Value::Null) => false,
            Some(Value::Bool(b)) => *b,
            Some(other) => {
                return Ok(ToolResult {
                    success: false,
                    output: String::new(),
                    error: Some(format!(
                        "Invalid 'append' argument: expected boolean, got {}",
                        other
                    )),
                });
            }
        };

        let abs_path = match safe_path(&self.workspace, path_str) {
            Ok(p) => p,
            Err(e) => {
                return Ok(ToolResult {
                    success: false,
                    output: String::new(),
                    error: Some(e.to_string()),
                });
            }
        };

        if let Some(parent) = abs_path.parent()
            && let Err(e) = tokio::fs::create_dir_all(parent).await
        {
            return Ok(ToolResult {
                success: false,
                output: String::new(),
                error: Some(format!("Failed to create directories: {}", e)),
            });
        }

        let result = if append {
            use tokio::io::AsyncWriteExt;
            let mut file = tokio::fs::OpenOptions::new()
                .append(true)
                .create(true)
                .open(&abs_path)
                .await?;
            file.write_all(content.as_bytes()).await
        } else {
            atomic_write(&abs_path, content.as_bytes()).await
        };

        match result {
            Ok(_) => Ok(ToolResult {
                success: true,
                output: format!("Written {} bytes to '{}'", content.len(), path_str),
                error: None,
            }),
            Err(e) => Ok(ToolResult {
                success: false,
                output: String::new(),
                error: Some(format!("Failed to write '{}': {}", path_str, e)),
            }),
        }
    }
}

/// Write to a sibling temporary file and atomically rename into place.
async fn atomic_write(target: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let parent = target.parent().unwrap_or_else(|| Path::new("."));
    let fname = target
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("file");
    let tmp_name = format!(".{}.adaclaw.tmp.{}", fname, uuid::Uuid::new_v4());
    let tmp_path = parent.join(tmp_name);
    tokio::fs::write(&tmp_path, bytes).await?;
    if let Err(e) = tokio::fs::rename(&tmp_path, target).await {
        let _ = tokio::fs::remove_file(&tmp_path).await;
        return Err(e);
    }
    Ok(())
}

// ── FileEditTool (NEW) ────────────────────────────────────────────────────────

pub struct FileEditTool {
    workspace: PathBuf,
}

impl Default for FileEditTool {
    fn default() -> Self {
        Self::new()
    }
}

impl FileEditTool {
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
impl Tool for FileEditTool {
    fn name(&self) -> &str {
        "file_edit"
    }

    fn description(&self) -> &str {
        "Perform an exact search-and-replace edit on an existing file within the workspace."
    }

    fn annotations(&self) -> ToolAnnotations {
        ToolAnnotations::mutating()
    }

    fn parameters_schema(&self) -> Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "path": {
                    "type": "string",
                    "description": "File path relative to workspace root"
                },
                "old_text": {
                    "type": "string",
                    "description": "Exact existing text to replace"
                },
                "new_text": {
                    "type": "string",
                    "description": "Replacement text"
                },
                "replace_all": {
                    "type": "boolean",
                    "description": "Replace all occurrences (default: false; errors if ambiguous when false)",
                    "default": false
                }
            },
            "required": ["path", "old_text", "new_text"]
        })
    }

    async fn execute(&self, args: Value) -> Result<ToolResult> {
        let path_str = args["path"]
            .as_str()
            .ok_or_else(|| anyhow!("Missing 'path' argument"))?;
        let old_text = args["old_text"]
            .as_str()
            .ok_or_else(|| anyhow!("Missing 'old_text' argument"))?;
        let new_text = args["new_text"]
            .as_str()
            .ok_or_else(|| anyhow!("Missing 'new_text' argument"))?;

        if old_text.is_empty() {
            return Ok(ToolResult {
                success: false,
                output: String::new(),
                error: Some("'old_text' must not be empty".into()),
            });
        }

        let replace_all = match args.get("replace_all") {
            None | Some(Value::Null) => false,
            Some(Value::Bool(b)) => *b,
            Some(other) => {
                return Ok(ToolResult {
                    success: false,
                    output: String::new(),
                    error: Some(format!("Invalid 'replace_all': expected bool, got {other}")),
                });
            }
        };

        let abs_path = match safe_path(&self.workspace, path_str) {
            Ok(p) => p,
            Err(e) => {
                return Ok(ToolResult {
                    success: false,
                    output: String::new(),
                    error: Some(e.to_string()),
                });
            }
        };

        let content = match tokio::fs::read_to_string(&abs_path).await {
            Ok(c) => c,
            Err(e) => {
                return Ok(ToolResult {
                    success: false,
                    output: String::new(),
                    error: Some(format!("Failed to read '{}': {}", path_str, e)),
                });
            }
        };

        let count = content.matches(old_text).count();
        if count == 0 {
            return Ok(ToolResult {
                success: false,
                output: String::new(),
                error: Some(format!("'old_text' was not found in '{}'", path_str)),
            });
        }
        if count > 1 && !replace_all {
            return Ok(ToolResult {
                success: false,
                output: String::new(),
                error: Some(format!(
                    "'old_text' matched {} times in '{}'. Provide more surrounding context or set `replace_all: true`.",
                    count, path_str
                )),
            });
        }

        let updated = if replace_all {
            content.replace(old_text, new_text)
        } else {
            content.replacen(old_text, new_text, 1)
        };

        match atomic_write(&abs_path, updated.as_bytes()).await {
            Ok(()) => Ok(ToolResult {
                success: true,
                output: format!(
                    "Edited '{}' ({} replacement{})",
                    path_str,
                    if replace_all { count } else { 1 },
                    if replace_all && count > 1 { "s" } else { "" }
                ),
                error: None,
            }),
            Err(e) => Ok(ToolResult {
                success: false,
                output: String::new(),
                error: Some(format!("Failed to save '{}': {}", path_str, e)),
            }),
        }
    }
}

// ── FileListTool ──────────────────────────────────────────────────────────────

pub struct FileListTool {
    workspace: PathBuf,
}

impl Default for FileListTool {
    fn default() -> Self {
        Self::new()
    }
}

impl FileListTool {
    pub fn new() -> Self {
        Self {
            workspace: workspace_root(),
        }
    }
}

#[async_trait]
impl Tool for FileListTool {
    fn name(&self) -> &str {
        "file_list"
    }

    fn description(&self) -> &str {
        "List files and directories within a workspace path (capped at 500 entries)."
    }

    fn annotations(&self) -> ToolAnnotations {
        ToolAnnotations::read_only()
    }

    fn parameters_schema(&self) -> Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "path": {
                    "type": "string",
                    "description": "Directory path relative to workspace root (default: '.')",
                    "default": "."
                }
            }
        })
    }

    async fn execute(&self, args: Value) -> Result<ToolResult> {
        let path_str = args["path"].as_str().unwrap_or(".");

        let abs_path = match safe_path(&self.workspace, path_str) {
            Ok(p) => p,
            Err(e) => {
                return Ok(ToolResult {
                    success: false,
                    output: String::new(),
                    error: Some(e.to_string()),
                });
            }
        };

        let mut read_dir = match tokio::fs::read_dir(&abs_path).await {
            Ok(rd) => rd,
            Err(e) => {
                return Ok(ToolResult {
                    success: false,
                    output: String::new(),
                    error: Some(format!("Failed to list '{}': {}", path_str, e)),
                });
            }
        };

        let mut entries: Vec<String> = Vec::new();
        let mut truncated = false;
        while let Ok(Some(entry)) = read_dir.next_entry().await {
            if entries.len() >= MAX_LIST_ENTRIES {
                truncated = true;
                break;
            }
            let name = entry.file_name().to_string_lossy().to_string();
            let metadata = entry.metadata().await;
            let suffix = match metadata {
                Ok(m) if m.is_dir() => "/",
                Ok(m) if m.is_symlink() => "@",
                _ => "",
            };
            entries.push(format!("{}{}", name, suffix));
        }

        entries.sort();
        let mut out = entries.join("\n");
        if truncated {
            out.push_str(&format!(
                "\n... [truncated at {} entries]",
                MAX_LIST_ENTRIES
            ));
        }
        Ok(ToolResult {
            success: true,
            output: out,
            error: None,
        })
    }
}

// ── GlobTool (NEW) ────────────────────────────────────────────────────────────

pub struct GlobTool {
    workspace: PathBuf,
}

impl Default for GlobTool {
    fn default() -> Self {
        Self::new()
    }
}

impl GlobTool {
    pub fn new() -> Self {
        Self {
            workspace: workspace_root(),
        }
    }

    pub fn with_workspace(workspace: PathBuf) -> Self {
        Self { workspace }
    }
}

/// Convert a glob pattern (`*`, `**`, `?`) into a compiled `Regex`.
fn glob_to_regex(pattern: &str) -> Result<Regex> {
    let mut re = String::from("^");
    let chars: Vec<char> = pattern.replace('\\', "/").chars().collect();
    let mut i = 0;
    while i < chars.len() {
        match chars[i] {
            '*' => {
                if i + 1 < chars.len() && chars[i + 1] == '*' {
                    // `**/` matches zero or more directories
                    if i + 2 < chars.len() && chars[i + 2] == '/' {
                        re.push_str("(?:.*/)?");
                        i += 3;
                    } else {
                        re.push_str(".*");
                        i += 2;
                    }
                } else {
                    re.push_str("[^/]*");
                    i += 1;
                }
            }
            '?' => {
                re.push_str("[^/]");
                i += 1;
            }
            c => {
                re.push_str(&regex::escape(&c.to_string()));
                i += 1;
            }
        }
    }
    re.push('$');
    Regex::new(&re).map_err(|e| anyhow!("Invalid glob pattern '{}': {}", pattern, e))
}

fn walk_files(root: &Path, out: &mut Vec<PathBuf>, max_files: usize) {
    if out.len() >= max_files {
        return;
    }
    let Ok(rd) = std::fs::read_dir(root) else {
        return;
    };
    for entry in rd.flatten() {
        if out.len() >= max_files {
            break;
        }
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().to_string();
        if let Ok(ft) = entry.file_type() {
            if ft.is_symlink() {
                continue;
            }
            if ft.is_dir() {
                if SKIP_DIRS.contains(&name.as_str()) {
                    continue;
                }
                walk_files(&path, out, max_files);
            } else if ft.is_file() {
                out.push(path);
            }
        }
    }
}

#[async_trait]
impl Tool for GlobTool {
    fn name(&self) -> &str {
        "glob"
    }

    fn description(&self) -> &str {
        "Recursively find files matching a glob pattern (e.g. '**/*.rs', 'src/*.toml') inside the workspace."
    }

    fn annotations(&self) -> ToolAnnotations {
        ToolAnnotations::read_only()
    }

    fn parameters_schema(&self) -> Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "pattern": {
                    "type": "string",
                    "description": "Glob pattern relative to search path (e.g. '**/*.rs')"
                },
                "path": {
                    "type": "string",
                    "description": "Optional starting directory relative to workspace (default: '.')",
                    "default": "."
                }
            },
            "required": ["pattern"]
        })
    }

    async fn execute(&self, args: Value) -> Result<ToolResult> {
        let pattern = args["pattern"]
            .as_str()
            .ok_or_else(|| anyhow!("Missing 'pattern' argument"))?;
        let path_str = args["path"].as_str().unwrap_or(".");
        let re = match glob_to_regex(pattern) {
            Ok(r) => r,
            Err(e) => {
                return Ok(ToolResult {
                    success: false,
                    output: String::new(),
                    error: Some(e.to_string()),
                });
            }
        };

        let abs_dir = match safe_path(&self.workspace, path_str) {
            Ok(p) => p,
            Err(e) => {
                return Ok(ToolResult {
                    success: false,
                    output: String::new(),
                    error: Some(e.to_string()),
                });
            }
        };

        let matches = tokio::task::spawn_blocking(move || {
            let mut files = Vec::new();
            walk_files(&abs_dir, &mut files, 5_000);
            let mut matched = Vec::new();
            for f in files {
                if let Ok(rel) = f.strip_prefix(&abs_dir) {
                    let rel_str = rel.to_string_lossy().replace('\\', "/");
                    if re.is_match(&rel_str) {
                        matched.push(rel_str);
                        if matched.len() >= MAX_GLOB_MATCHES {
                            break;
                        }
                    }
                }
            }
            matched.sort();
            matched
        })
        .await?;

        Ok(ToolResult {
            success: true,
            output: if matches.is_empty() {
                "No files matched.".to_string()
            } else {
                matches.join("\n")
            },
            error: None,
        })
    }
}

// ── GrepTool (NEW) ────────────────────────────────────────────────────────────

pub struct GrepTool {
    workspace: PathBuf,
}

impl Default for GrepTool {
    fn default() -> Self {
        Self::new()
    }
}

impl GrepTool {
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
impl Tool for GrepTool {
    fn name(&self) -> &str {
        "grep"
    }

    fn description(&self) -> &str {
        "Search text files in the workspace using a regular expression. Returns `file:line: content` matches (capped at 100)."
    }

    fn annotations(&self) -> ToolAnnotations {
        ToolAnnotations::read_only()
    }

    fn parameters_schema(&self) -> Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "pattern": {
                    "type": "string",
                    "description": "Regular expression pattern to search for"
                },
                "path": {
                    "type": "string",
                    "description": "Directory or file relative to workspace (default: '.')",
                    "default": "."
                },
                "glob": {
                    "type": "string",
                    "description": "Optional filename glob filter (e.g. '*.rs')"
                }
            },
            "required": ["pattern"]
        })
    }

    async fn execute(&self, args: Value) -> Result<ToolResult> {
        let pattern = args["pattern"]
            .as_str()
            .ok_or_else(|| anyhow!("Missing 'pattern' argument"))?;
        let path_str = args["path"].as_str().unwrap_or(".");
        let glob_filter = match args.get("glob").and_then(Value::as_str) {
            Some(g) => match glob_to_regex(g) {
                Ok(r) => Some(r),
                Err(e) => {
                    return Ok(ToolResult {
                        success: false,
                        output: String::new(),
                        error: Some(e.to_string()),
                    });
                }
            },
            None => None,
        };

        let re = match Regex::new(pattern) {
            Ok(r) => r,
            Err(e) => {
                return Ok(ToolResult {
                    success: false,
                    output: String::new(),
                    error: Some(format!("Invalid regex '{}': {}", pattern, e)),
                });
            }
        };

        let abs_target = match safe_path(&self.workspace, path_str) {
            Ok(p) => p,
            Err(e) => {
                return Ok(ToolResult {
                    success: false,
                    output: String::new(),
                    error: Some(e.to_string()),
                });
            }
        };

        let results = tokio::task::spawn_blocking(move || {
            let mut files = Vec::new();
            if abs_target.is_file() {
                files.push(abs_target.clone());
            } else {
                walk_files(&abs_target, &mut files, 3_000);
            }
            let base = if abs_target.is_file() {
                abs_target.parent().unwrap_or(&abs_target).to_path_buf()
            } else {
                abs_target.clone()
            };

            let mut hits = Vec::new();
            for file in files {
                if hits.len() >= MAX_GREP_MATCHES {
                    break;
                }
                let rel = file
                    .strip_prefix(&base)
                    .unwrap_or(&file)
                    .to_string_lossy()
                    .replace('\\', "/");
                if let Some(ref gf) = glob_filter {
                    let fname = file.file_name().and_then(|n| n.to_str()).unwrap_or("");
                    if !gf.is_match(&rel) && !gf.is_match(fname) {
                        continue;
                    }
                }
                // Skip files > 512 KiB or binary files (containing NUL byte)
                if let Ok(meta) = std::fs::metadata(&file)
                    && meta.len() > MAX_READ_FILE_BYTES
                {
                    continue;
                }
                let Ok(bytes) = std::fs::read(&file) else {
                    continue;
                };
                if bytes.contains(&0) {
                    continue;
                }
                let Ok(text) = String::from_utf8(bytes) else {
                    continue;
                };
                for (idx, line) in text.lines().enumerate() {
                    if re.is_match(line) {
                        let snippet: String = line.chars().take(200).collect();
                        hits.push(format!("{}:{}: {}", rel, idx + 1, snippet));
                        if hits.len() >= MAX_GREP_MATCHES {
                            break;
                        }
                    }
                }
            }
            hits
        })
        .await?;

        let output = if results.is_empty() {
            "No matches found.".to_string()
        } else {
            truncate_output(&results.join("\n"))
        };

        Ok(ToolResult {
            success: true,
            output,
            error: None,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn file_edit_replaces_exact_and_rejects_ambiguous() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("demo.txt");
        tokio::fs::write(&file, "foo bar\nfoo baz\n").await.unwrap();

        let editor = FileEditTool::with_workspace(dir.path().to_path_buf());
        // Ambiguous without replace_all
        let r1 = editor
            .execute(serde_json::json!({
                "path": "demo.txt",
                "old_text": "foo",
                "new_text": "qux"
            }))
            .await
            .unwrap();
        assert!(!r1.success);

        // Unique match succeeds
        let r2 = editor
            .execute(serde_json::json!({
                "path": "demo.txt",
                "old_text": "foo bar",
                "new_text": "hello world"
            }))
            .await
            .unwrap();
        assert!(r2.success);
        let after = tokio::fs::read_to_string(&file).await.unwrap();
        assert_eq!(after, "hello world\nfoo baz\n");
    }

    #[tokio::test]
    async fn file_write_rejects_string_append() {
        let dir = tempfile::tempdir().unwrap();
        let writer = FileWriteTool::with_workspace(dir.path().to_path_buf());
        let r = writer
            .execute(serde_json::json!({
                "path": "a.txt",
                "content": "hi",
                "append": "true"
            }))
            .await
            .unwrap();
        assert!(!r.success);
    }

    #[tokio::test]
    async fn glob_and_grep_find_workspace_files() {
        let dir = tempfile::tempdir().unwrap();
        tokio::fs::create_dir_all(dir.path().join("src"))
            .await
            .unwrap();
        tokio::fs::write(
            dir.path().join("src/main.rs"),
            "fn hello() { println!(\"needle\"); }\n",
        )
        .await
        .unwrap();

        let glob = GlobTool::with_workspace(dir.path().to_path_buf());
        let g = glob
            .execute(serde_json::json!({"pattern": "**/*.rs"}))
            .await
            .unwrap();
        assert!(g.success && g.output.contains("src/main.rs"));

        let grep = GrepTool::with_workspace(dir.path().to_path_buf());
        let m = grep
            .execute(serde_json::json!({"pattern": "needle"}))
            .await
            .unwrap();
        assert!(m.success && m.output.contains("src/main.rs:1:"));
    }
}
