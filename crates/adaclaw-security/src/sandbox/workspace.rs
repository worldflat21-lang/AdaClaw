//! Workspace Sandbox — strict path isolation, ancestor symlink validation,
//! Windows `\\?\` normalization, and system directory blocklist.

use adaclaw_core::sandbox::Sandbox;
use anyhow::{Result, bail};
use async_trait::async_trait;
use std::path::{Component, Path, PathBuf};
use tracing::warn;

#[cfg(unix)]
const BLOCKED_UNIX_ROOTS: &[&str] = &[
    "/etc",
    "/proc",
    "/sys",
    "/dev",
    "/boot",
    "/sbin",
    "/bin",
    "/usr/bin",
    "/usr/sbin",
    "/lib",
    "/lib64",
    "/var/log",
    "/root",
];

#[cfg(windows)]
const BLOCKED_WINDOWS_ROOTS: &[&str] = &[
    "c:\\windows",
    "c:\\program files",
    "c:\\program files (x86)",
    "c:\\programdata",
];

/// Strip the Windows verbatim `\\?\` prefix for consistent comparison and blocklist matching.
pub fn normalize_verbatim(path: &Path) -> PathBuf {
    #[cfg(windows)]
    {
        let s = path.to_string_lossy();
        if let Some(stripped) = s.strip_prefix(r"\\?\") {
            return PathBuf::from(stripped);
        }
    }
    path.to_path_buf()
}

/// Lexically normalize `.` and `..` components without touching the filesystem.
fn lexical_normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

pub struct WorkspaceSandbox {
    pub workspace_root: PathBuf,
}

impl WorkspaceSandbox {
    pub fn new(workspace: impl AsRef<Path>) -> Result<Self> {
        let path = workspace.as_ref();
        std::fs::create_dir_all(path)?;
        let canonical = normalize_verbatim(&path.canonicalize().map_err(|e| {
            anyhow::anyhow!("Failed to canonicalize workspace path {:?}: {}", path, e)
        })?);
        Ok(Self {
            workspace_root: canonical,
        })
    }

    pub fn from_env_or_default() -> Self {
        let path = std::env::var("ADACLAW_WORKSPACE").unwrap_or_else(|_| "./workspace".to_string());
        Self::new(&path).unwrap_or_else(|_| Self {
            workspace_root: PathBuf::from("./workspace"),
        })
    }

    /// Validate that `path` (relative or absolute) stays strictly inside `self.workspace_root`.
    ///
    /// Handles non-existent target files safely by walking up to the **deepest existing
    /// ancestor**, canonicalizing it (which resolves any intermediate symlinks!), rejecting
    /// dangling symlinks at the target itself, and verifying the reconstructed path stays
    /// inside `self.workspace_root`.
    pub fn validate_path(&self, path: impl AsRef<Path>) -> Result<PathBuf> {
        let input = path.as_ref();

        // Reject raw path if it targets a blocked system directory.
        self.check_blocklist(input)?;

        // Resolve relative paths against workspace_root.
        let candidate = if input.is_absolute() {
            lexical_normalize(input)
        } else {
            lexical_normalize(&self.workspace_root.join(input))
        };

        self.check_blocklist(&candidate)?;

        // Reject dangling symlinks explicitly (`symlink_metadata` succeeds even when target doesn't exist).
        if let Ok(meta) = std::fs::symlink_metadata(&candidate)
            && meta.file_type().is_symlink()
        {
            match candidate.canonicalize() {
                Ok(resolved) => {
                    let norm = normalize_verbatim(&resolved);
                    if !norm.starts_with(&self.workspace_root) {
                        warn!(path = ?candidate, resolved = ?norm, "Symlink escape attempt blocked");
                        bail!(
                            "Security: symlink '{}' resolves outside workspace '{}'",
                            candidate.display(),
                            self.workspace_root.display()
                        );
                    }
                    self.check_blocklist(&norm)?;
                    return Ok(norm);
                }
                Err(_) => {
                    bail!(
                        "Security: dangling symlink '{}' is not permitted",
                        candidate.display()
                    );
                }
            }
        }

        // Fast path: path exists.
        if candidate.exists() {
            let resolved = normalize_verbatim(&candidate.canonicalize().map_err(|e| {
                anyhow::anyhow!("Failed to canonicalize '{}': {}", candidate.display(), e)
            })?);
            self.check_blocklist(&resolved)?;
            if !resolved.starts_with(&self.workspace_root) {
                bail!(
                    "Security: path '{}' is outside the workspace '{}'. Access denied.",
                    resolved.display(),
                    self.workspace_root.display()
                );
            }
            return Ok(resolved);
        }

        // Non-existent path: walk upward to deepest existing ancestor and canonicalize it
        // so symlinks in any parent directory cannot escape the workspace.
        let mut tail: Vec<std::ffi::OsString> = Vec::new();
        let mut cursor = candidate.as_path();
        let existing_ancestor = loop {
            if cursor.exists() {
                break cursor;
            }
            let Some(name) = cursor.file_name() else {
                bail!(
                    "Security: path '{}' has no valid existing ancestor inside workspace",
                    candidate.display()
                );
            };
            tail.push(name.to_os_string());
            let Some(parent) = cursor.parent() else {
                bail!(
                    "Security: path '{}' escapes workspace root",
                    candidate.display()
                );
            };
            cursor = parent;
        };

        let mut resolved = normalize_verbatim(&existing_ancestor.canonicalize().map_err(|e| {
            anyhow::anyhow!(
                "Failed to canonicalize ancestor '{}': {}",
                existing_ancestor.display(),
                e
            )
        })?);

        if !resolved.starts_with(&self.workspace_root) {
            bail!(
                "Security: path '{}' escapes workspace '{}'. Access denied.",
                candidate.display(),
                self.workspace_root.display()
            );
        }

        for seg in tail.into_iter().rev() {
            resolved.push(seg);
        }

        self.check_blocklist(&resolved)?;
        if !resolved.starts_with(&self.workspace_root) {
            bail!(
                "Security: path '{}' is outside the workspace '{}'. Access denied.",
                resolved.display(),
                self.workspace_root.display()
            );
        }

        Ok(resolved)
    }

    fn check_blocklist(&self, path: &Path) -> Result<()> {
        let norm = normalize_verbatim(path);
        #[cfg(unix)]
        {
            let path_str = norm.to_string_lossy();
            for blocked in BLOCKED_UNIX_ROOTS {
                if path_str == *blocked || path_str.starts_with(&format!("{}/", blocked)) {
                    bail!("Security: access to system path '{}' is blocked.", path_str);
                }
            }
        }

        #[cfg(windows)]
        {
            let path_str = norm.to_string_lossy().to_lowercase();
            for blocked in BLOCKED_WINDOWS_ROOTS {
                if path_str == *blocked || path_str.starts_with(&format!("{}\\", blocked)) {
                    bail!(
                        "Security: access to system path '{}' is blocked.",
                        norm.display()
                    );
                }
            }
        }

        Ok(())
    }

    pub fn workspace_str(&self) -> &str {
        self.workspace_root.to_str().unwrap_or("./workspace")
    }
}

#[async_trait]
impl Sandbox for WorkspaceSandbox {
    fn name(&self) -> &str {
        "workspace"
    }

    async fn setup(&self) -> Result<()> {
        std::fs::create_dir_all(&self.workspace_root)?;
        tracing::info!(workspace = ?self.workspace_root, "WorkspaceSandbox initialized");
        Ok(())
    }

    async fn teardown(&self) -> Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn setup() -> (WorkspaceSandbox, TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let sandbox = WorkspaceSandbox::new(dir.path()).unwrap();
        (sandbox, dir)
    }

    #[test]
    fn test_valid_path_within_workspace() {
        let (sandbox, dir) = setup();
        let path = dir.path().join("test.txt");
        assert!(sandbox.validate_path(&path).is_ok());
    }

    #[test]
    fn test_path_outside_workspace_denied() {
        let (sandbox, _dir) = setup();
        let outside_dir = tempfile::tempdir().unwrap();
        let outside_existing = outside_dir.path().join("secret.txt");
        std::fs::write(&outside_existing, "nope").unwrap();
        assert!(sandbox.validate_path(&outside_existing).is_err());

        // Non-existent nested path outside workspace MUST ALSO be rejected!
        let outside_nested = outside_dir.path().join("nonexistent_dir").join("pwn.txt");
        assert!(sandbox.validate_path(&outside_nested).is_err());
    }

    #[test]
    fn test_parent_traversal_denied() {
        let (sandbox, _dir) = setup();
        assert!(sandbox.validate_path("../../etc/passwd").is_err());
    }

    #[test]
    fn test_nonexistent_nested_file_within_workspace() {
        let (sandbox, dir) = setup();
        let path = dir.path().join("sub").join("deep").join("new_file.txt");
        assert!(sandbox.validate_path(&path).is_ok());
    }
}
