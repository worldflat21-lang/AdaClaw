//! SKILL.md / SKILL.toml loader with YAML frontmatter parsing and progressive disclosure.
//!
//! Modern Agent Skills best practice (2025–2026):
//! - Parse YAML frontmatter (`--- ... ---`) from `SKILL.md` (`name`, `description`, `version`, `tags`).
//! - Inject ONLY a compact `<available_skills>` index (~30–50 tokens per skill) into the
//!   cached static system prompt instead of dumping 32 KB of full skill bodies every turn.
//! - Provide [`LoadSkillTool`] (`load_skill`) so the agent loads full instructions on demand.

use adaclaw_core::tool::{Tool, ToolAnnotations, ToolResult};
use anyhow::Result;
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tracing::{debug, warn};

const MAX_SKILL_INDEX_BYTES: usize = 8 * 1024;
const MAX_SINGLE_SKILL_BYTES: usize = 32 * 1024;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Skill {
    pub name: String,
    pub description: String,
    #[serde(default = "default_version")]
    pub version: String,
    #[serde(default)]
    pub author: Option<String>,
    #[serde(default)]
    pub tags: Vec<String>,
    /// Full text of the SKILL.md body (stripped of frontmatter).
    #[serde(skip)]
    pub instructions: String,
    /// Path to the skill directory.
    #[serde(skip)]
    pub location: Option<PathBuf>,
}

fn default_version() -> String {
    "0.1.0".to_string()
}

#[derive(Debug, Deserialize)]
struct SkillManifest {
    skill: SkillMeta,
}

#[derive(Debug, Deserialize)]
struct SkillMeta {
    name: String,
    description: String,
    #[serde(default = "default_version")]
    version: String,
    #[serde(default)]
    author: Option<String>,
    #[serde(default)]
    tags: Vec<String>,
}

/// Load all skills from `workspace_dir/skills/`.
pub fn load_skills(workspace_dir: &Path) -> Vec<Skill> {
    let skills_dir = workspace_dir.join("skills");
    if !skills_dir.exists() {
        debug!("skills directory not found: {}", skills_dir.display());
        return Vec::new();
    }

    let mut skills = Vec::new();
    let entries = match std::fs::read_dir(&skills_dir) {
        Ok(e) => e,
        Err(err) => {
            warn!(
                "failed to read skills directory {}: {}",
                skills_dir.display(),
                err
            );
            return Vec::new();
        }
    };

    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        if is_symlink(&path) {
            warn!("rejecting symlinked skill directory: {}", path.display());
            continue;
        }
        let dir_name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
        if !is_valid_skill_name(dir_name) {
            warn!(
                "rejecting skill with invalid directory name: {:?}",
                dir_name
            );
            continue;
        }
        if let Some(skill) = load_skill_from_dir(&path, dir_name) {
            debug!("loaded skill: {} from {}", skill.name, path.display());
            skills.push(skill);
        }
    }

    skills.sort_by(|a, b| a.name.cmp(&b.name));
    skills
}

fn load_skill_from_dir(dir: &Path, dir_name: &str) -> Option<Skill> {
    let toml_path = dir.join("SKILL.toml");
    let md_path = dir.join("SKILL.md");

    let raw_md = if md_path.exists() {
        if is_symlink(&md_path) {
            warn!("rejecting symlinked SKILL.md in {}", dir.display());
            return None;
        }
        match std::fs::read_to_string(&md_path) {
            Ok(s) => s,
            Err(e) => {
                warn!("failed to read SKILL.md in {}: {}", dir.display(), e);
                return None;
            }
        }
    } else {
        String::new()
    };

    let (frontmatter, body) = parse_yaml_frontmatter(&raw_md);

    // 1. Optional SKILL.toml manifest
    if toml_path.exists() {
        if is_symlink(&toml_path) {
            warn!("rejecting symlinked SKILL.toml in {}", dir.display());
            return None;
        }
        if let Ok(toml_str) = std::fs::read_to_string(&toml_path)
            && let Ok(manifest) = toml::from_str::<SkillManifest>(&toml_str)
        {
            return Some(Skill {
                name: manifest.skill.name,
                description: manifest.skill.description,
                version: manifest.skill.version,
                author: manifest.skill.author,
                tags: manifest.skill.tags,
                instructions: body.to_string(),
                location: Some(dir.to_path_buf()),
            });
        }
    }

    if raw_md.is_empty() {
        return None;
    }

    // 2. Standard SKILL.md with YAML frontmatter (preferred) or plain Markdown fallback
    let name = frontmatter
        .name
        .filter(|n| is_valid_skill_name(n))
        .unwrap_or_else(|| dir_name.to_string());
    let description = frontmatter
        .description
        .filter(|d| !d.is_empty())
        .unwrap_or_else(|| extract_description(body));
    let version = frontmatter.version.unwrap_or_else(default_version);

    Some(Skill {
        name,
        description,
        version,
        author: frontmatter.author,
        tags: frontmatter.tags,
        instructions: body.to_string(),
        location: Some(dir.to_path_buf()),
    })
}

#[derive(Default)]
struct FrontmatterMeta {
    name: Option<String>,
    description: Option<String>,
    version: Option<String>,
    author: Option<String>,
    tags: Vec<String>,
}

/// Lightweight YAML frontmatter parser (`---\nkey: value\n---\n<body>`) — zero extra crates.
fn parse_yaml_frontmatter(raw: &str) -> (FrontmatterMeta, &str) {
    let normalized_check = raw.trim_start_matches('\u{feff}');
    let rest = if let Some(r) = normalized_check.strip_prefix("---\r\n") {
        r
    } else if let Some(r) = normalized_check.strip_prefix("---\n") {
        r
    } else {
        return (FrontmatterMeta::default(), raw);
    };

    // Locate closing `---` line
    let mut offset = 0usize;
    let mut fm_end: Option<(usize, usize)> = None;
    for line in rest.split_inclusive('\n') {
        let trimmed = line.trim();
        if trimmed == "---" || trimmed == "..." {
            fm_end = Some((offset, offset + line.len()));
            break;
        }
        offset += line.len();
    }

    let Some((end, body_start)) = fm_end else {
        return (FrontmatterMeta::default(), raw);
    };

    let fm_text = &rest[..end];
    let body = rest[body_start..].trim_start_matches(['\r', '\n']);

    let mut meta = FrontmatterMeta::default();
    for line in fm_text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let Some((k, v)) = trimmed.split_once(':') else {
            continue;
        };
        let key = k.trim().to_ascii_lowercase();
        let val = unquote_yaml(v.trim());
        match key.as_str() {
            "name" => meta.name = Some(val),
            "description" => meta.description = Some(val),
            "version" => meta.version = Some(val),
            "author" => meta.author = Some(val),
            "tags" => {
                let inner = val.trim_start_matches('[').trim_end_matches(']');
                meta.tags = inner
                    .split(',')
                    .map(|t| unquote_yaml(t.trim()))
                    .filter(|t| !t.is_empty())
                    .collect();
            }
            _ => {}
        }
    }

    (meta, body)
}

fn unquote_yaml(s: &str) -> String {
    let s = s.trim();
    if (s.starts_with('"') && s.ends_with('"') && s.len() >= 2)
        || (s.starts_with('\'') && s.ends_with('\'') && s.len() >= 2)
    {
        s[1..s.len() - 1].to_string()
    } else {
        s.to_string()
    }
}

fn extract_description(content: &str) -> String {
    content
        .lines()
        .find(|line| {
            let trimmed = line.trim();
            !trimmed.is_empty() && !trimmed.starts_with('#') && trimmed != "---"
        })
        .unwrap_or("No description")
        .trim()
        .chars()
        .take(200)
        .collect()
}

fn is_valid_skill_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

fn is_symlink(path: &Path) -> bool {
    std::fs::symlink_metadata(path)
        .map(|m| m.file_type().is_symlink())
        .unwrap_or(false)
}

// ── Progressive-disclosure Prompt Index ───────────────────────────────────────

/// Render a compact **progressive-disclosure** `<available_skills>` index for
/// the static cached system prompt (name + description only).
///
/// The model calls `load_skill(name)` when a task matches a skill's description.
pub fn skills_to_prompt(skills: &[Skill]) -> String {
    if skills.is_empty() {
        return String::new();
    }

    let mut out = String::from(
        "## Available Skills\n\n\
         When a task matches one of the skills below, call the `load_skill` tool with its `name` \
         to read its full step-by-step instructions before acting.\n\n\
         <available_skills>\n",
    );

    let mut total_bytes = out.len();
    for skill in skills {
        let entry = format!(
            "  <skill>\n    <name>{}</name>\n    <description>{}</description>\n  </skill>\n",
            xml_escape(&skill.name),
            xml_escape(&skill.description),
        );
        if total_bytes + entry.len() > MAX_SKILL_INDEX_BYTES {
            warn!(
                "skills index size limit reached, skipping skill '{}' and subsequent skills",
                skill.name
            );
            break;
        }
        out.push_str(&entry);
        total_bytes += entry.len();
    }

    out.push_str("</available_skills>\n");
    out
}

fn xml_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            c => out.push(c),
        }
    }
    out
}

// ── LoadSkillTool (on-demand progressive disclosure) ─────────────────────────

pub struct LoadSkillTool {
    skills: Arc<Vec<Skill>>,
}

impl LoadSkillTool {
    pub fn new(skills: Arc<Vec<Skill>>) -> Self {
        Self { skills }
    }
}

#[async_trait]
impl Tool for LoadSkillTool {
    fn name(&self) -> &str {
        "load_skill"
    }

    fn description(&self) -> &str {
        "Load the full instructions for an available skill by name (progressive disclosure)."
    }

    fn annotations(&self) -> ToolAnnotations {
        ToolAnnotations::read_only()
    }

    fn parameters_schema(&self) -> Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "name": {
                    "type": "string",
                    "description": "Exact name of the skill from <available_skills>"
                }
            },
            "required": ["name"]
        })
    }

    async fn execute(&self, args: Value) -> Result<ToolResult> {
        let Some(name) = args["name"].as_str().filter(|s| !s.is_empty()) else {
            return Ok(ToolResult {
                success: false,
                output: String::new(),
                error: Some("load_skill: 'name' is required".into()),
            });
        };

        let Some(skill) = self.skills.iter().find(|s| s.name == name) else {
            let names: Vec<&str> = self.skills.iter().map(|s| s.name.as_str()).collect();
            return Ok(ToolResult {
                success: false,
                output: String::new(),
                error: Some(format!(
                    "Skill '{}' not found. Available skills: {}",
                    name,
                    names.join(", ")
                )),
            });
        };

        let body = if skill.instructions.len() > MAX_SINGLE_SKILL_BYTES {
            let end = skill
                .instructions
                .char_indices()
                .take_while(|(i, _)| *i < MAX_SINGLE_SKILL_BYTES)
                .last()
                .map(|(i, c)| i + c.len_utf8())
                .unwrap_or(0);
            format!(
                "{}\n... [skill truncated at {} bytes]",
                &skill.instructions[..end],
                MAX_SINGLE_SKILL_BYTES
            )
        } else {
            skill.instructions.clone()
        };

        Ok(ToolResult {
            success: true,
            output: format!("# Skill: {}\n{}\n\n{}", skill.name, skill.description, body),
            error: None,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::tempdir;

    #[test]
    fn parses_yaml_frontmatter_skill_md() {
        let dir = tempdir().unwrap();
        let skill_dir = dir.path().join("skills").join("code-review");
        fs::create_dir_all(&skill_dir).unwrap();
        fs::write(
            skill_dir.join("SKILL.md"),
            "---\nname: code-review\ndescription: \"Thorough Rust code review checklist\"\nversion: 1.2.0\ntags: [rust, review]\n---\n\nStep 1: Check error handling.\n",
        )
        .unwrap();

        let skills = load_skills(dir.path());
        assert_eq!(skills.len(), 1);
        assert_eq!(skills[0].name, "code-review");
        assert_eq!(skills[0].description, "Thorough Rust code review checklist");
        assert_eq!(skills[0].version, "1.2.0");
        assert_eq!(skills[0].tags, vec!["rust", "review"]);
        assert!(skills[0].instructions.starts_with("Step 1:"));

        // Progressive disclosure: index omits full body!
        let index = skills_to_prompt(&skills);
        assert!(index.contains("<name>code-review</name>"));
        assert!(index.contains("Thorough Rust code review checklist"));
        assert!(!index.contains("Step 1: Check error handling."));
    }

    #[tokio::test]
    async fn load_skill_tool_fetches_full_body_on_demand() {
        let skills = Arc::new(vec![Skill {
            name: "deploy".into(),
            description: "Deploy workflow".into(),
            version: "1.0.0".into(),
            author: None,
            tags: vec![],
            instructions: "Run cargo build --release.".into(),
            location: None,
        }]);
        let tool = LoadSkillTool::new(skills);
        let res = tool
            .execute(serde_json::json!({"name": "deploy"}))
            .await
            .unwrap();
        assert!(res.success);
        assert!(res.output.contains("Run cargo build --release."));
    }
}
