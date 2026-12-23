//! `AgentInstance` — Per-agent runtime instance with bounded session LRU/TTL,
//! cached identity & progressive-disclosure skills, security wiring, and MCP allowlist filtering.

use adaclaw_core::memory::Memory;
use adaclaw_core::provider::Provider;
use adaclaw_core::tool::Tool;
use adaclaw_memory::session_store::SessionStore;
use adaclaw_security::context::SecurityContext;
use adaclaw_tools::mcp::McpTool;
use anyhow::Result;
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};
use tokio::sync::Mutex as AsyncMutex;

use crate::agents::engine::AgentEngine;
use crate::config::schema::AgentConfig;
use crate::skills::{LoadSkillTool, Skill};

const MAX_ACTIVE_SESSIONS: usize = 512;
const SESSION_IDLE_TTL: Duration = Duration::from_secs(6 * 3600);

// ── ToolRegistry ──────────────────────────────────────────────────────────────

pub struct ToolRegistry {
    tools: Vec<Box<dyn Tool>>,
}

impl ToolRegistry {
    pub fn new(tools: Vec<Box<dyn Tool>>) -> Self {
        Self { tools }
    }

    pub fn tools(&self) -> &[Box<dyn Tool>] {
        &self.tools
    }

    pub fn tool_names(&self) -> Vec<&str> {
        self.tools.iter().map(|t| t.name()).collect()
    }

    pub fn len(&self) -> usize {
        self.tools.len()
    }

    pub fn is_empty(&self) -> bool {
        self.tools.is_empty()
    }
}

// ── SessionManager (bounded LRU + idle TTL) ──────────────────────────────────

struct SessionEntry {
    engine: Arc<AsyncMutex<AgentEngine>>,
    last_used: Instant,
}

/// Bounded per-agent session manager preventing unbounded RAM growth on
/// long-running daemons.
pub struct SessionManager {
    sessions: Mutex<HashMap<String, SessionEntry>>,
}

impl SessionManager {
    pub fn new() -> Self {
        Self {
            sessions: Mutex::new(HashMap::new()),
        }
    }

    pub fn get_or_create(
        &self,
        session_id: &str,
        memory: Option<Arc<dyn Memory>>,
        session_store: Option<Arc<SessionStore>>,
        security: Option<Arc<SecurityContext>>,
    ) -> Arc<AsyncMutex<AgentEngine>> {
        let mut sessions = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
        let now = Instant::now();

        if let Some(entry) = sessions.get_mut(session_id) {
            entry.last_used = now;
            return Arc::clone(&entry.engine);
        }

        // Evict idle / oldest entries when above cap
        if sessions.len() >= MAX_ACTIVE_SESSIONS {
            sessions.retain(|_, v| now.duration_since(v.last_used) < SESSION_IDLE_TTL);
            while sessions.len() >= MAX_ACTIVE_SESSIONS {
                if let Some(oldest_key) = sessions
                    .iter()
                    .min_by_key(|(_, v)| v.last_used)
                    .map(|(k, _)| k.clone())
                {
                    sessions.remove(&oldest_key);
                } else {
                    break;
                }
            }
        }

        let mut engine = AgentEngine::new();
        if let Some(mem) = memory {
            engine = engine.with_memory(mem, session_id.to_string());
        } else {
            engine = engine.with_session_id(session_id.to_string());
        }
        if let Some(store) = session_store {
            engine = engine.with_session_store(store);
        }
        if let Some(sec) = security {
            engine = engine.with_security(sec);
        }
        let arc = Arc::new(AsyncMutex::new(engine));
        sessions.insert(
            session_id.to_string(),
            SessionEntry {
                engine: Arc::clone(&arc),
                last_used: now,
            },
        );
        arc
    }

    pub fn session_count(&self) -> usize {
        self.sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .len()
    }
}

impl Default for SessionManager {
    fn default() -> Self {
        Self::new()
    }
}

// ── Prompt Asset Cache (avoids blocking disk I/O per inbound message) ────────

struct CachedPromptAssets {
    identity_section: String,
    skills: Arc<Vec<Skill>>,
    skills_index_section: String,
}

// ── AgentInstance ─────────────────────────────────────────────────────────────

pub struct AgentInstance {
    pub agent_id: String,
    pub provider: Arc<dyn Provider>,
    pub tool_registry: ToolRegistry,
    pub memory: Option<Arc<dyn Memory>>,
    pub allowed_tools: Vec<String>,
    pub allow_delegate: Vec<String>,
    pub workspace: PathBuf,
    pub model: String,
    pub temperature: f64,
    pub max_iterations: usize,
    pub system_extra: Option<String>,
    pub session_manager: SessionManager,
    pub session_store: Option<Arc<SessionStore>>,
    pub security: Option<Arc<SecurityContext>>,
    prompt_cache: RwLock<CachedPromptAssets>,
}

impl AgentInstance {
    pub fn new(agent_id: &str, config: &AgentConfig, provider: Arc<dyn Provider>) -> Result<Self> {
        let all = adaclaw_tools::registry::all_tools(None);
        let filtered: Vec<Box<dyn Tool>> = if config.tools.is_empty() {
            all
        } else {
            let whitelist: HashSet<&str> = config.tools.iter().map(|s| s.as_str()).collect();
            all.into_iter()
                .filter(|t| whitelist.contains(t.name()))
                .collect()
        };
        let tool_registry = ToolRegistry::new(filtered);

        let workspace = if let Some(ws) = &config.workspace {
            PathBuf::from(expand_tilde(ws))
        } else {
            default_workspace(agent_id)
        };

        if !workspace.exists() {
            std::fs::create_dir_all(&workspace).map_err(|e| {
                anyhow::anyhow!(
                    "Failed to create workspace '{}': {}",
                    workspace.display(),
                    e
                )
            })?;
        }

        let assets = load_prompt_assets(&workspace, agent_id);

        Ok(Self {
            agent_id: agent_id.to_string(),
            provider,
            tool_registry,
            memory: None,
            allowed_tools: config.tools.clone(),
            allow_delegate: config.subagents.allow.clone(),
            workspace,
            model: config.model.clone(),
            temperature: config.temperature,
            max_iterations: config.max_iterations,
            system_extra: config.system_extra.clone(),
            session_manager: SessionManager::new(),
            session_store: None,
            security: None,
            prompt_cache: RwLock::new(assets),
        })
    }

    /// Reload `IDENTITY.md` and `workspace/skills/` from disk (e.g. on config reload).
    pub fn reload_prompt_assets(&self) {
        let fresh = load_prompt_assets(&self.workspace, &self.agent_id);
        let mut guard = self.prompt_cache.write().unwrap_or_else(|e| e.into_inner());
        *guard = fresh;
    }

    /// Build a fresh list of built-in tools filtered by `allowed_tools`, wiring
    /// `memory`, `security`, and progressive-disclosure `load_skill` (when skills exist).
    pub fn build_tools(&self) -> Vec<Box<dyn Tool>> {
        let mut all = adaclaw_tools::registry::all_tools_with_security(
            self.memory.clone(),
            self.security.clone(),
        );

        let skills = {
            let guard = self.prompt_cache.read().unwrap_or_else(|e| e.into_inner());
            Arc::clone(&guard.skills)
        };
        if !skills.is_empty() {
            all.push(Box::new(LoadSkillTool::new(skills)));
        }

        if self.allowed_tools.is_empty() {
            return all;
        }
        let allowed: HashSet<&str> = self.allowed_tools.iter().map(|s| s.as_str()).collect();
        all.into_iter()
            .filter(|t| allowed.contains(t.name()) || t.name() == "load_skill")
            .collect()
    }

    /// Filter MCP tools against `self.allowed_tools` so restricted agents never
    /// bypass their tool whitelist!
    ///
    /// Supports exact names (`mcp__github__list_issues`), raw tool names
    /// (`list_issues`), server wildcards (`mcp__github__*` or `mcp:github:*`),
    /// or `mcp:*` for all MCP tools.
    pub fn filter_mcp_tools(&self, mcp_tools: &[McpTool]) -> Vec<Box<dyn Tool>> {
        if self.allowed_tools.is_empty() {
            return mcp_tools
                .iter()
                .cloned()
                .map(|t| Box::new(t) as Box<dyn Tool>)
                .collect();
        }
        mcp_tools
            .iter()
            .filter(|t| self.is_mcp_tool_allowed(t))
            .cloned()
            .map(|t| Box::new(t) as Box<dyn Tool>)
            .collect()
    }

    fn is_mcp_tool_allowed(&self, t: &McpTool) -> bool {
        let full = t.name();
        let raw = t.raw_tool_name();
        let server = t.server_name();
        let prefix_dunder = format!("mcp__{}__*", server);
        let prefix_colon = format!("mcp:{}:*", server);

        self.allowed_tools.iter().any(|rule| {
            rule == "*"
                || rule == "mcp:*"
                || rule == "mcp__*"
                || rule == full
                || rule == raw
                || rule == &prefix_dunder
                || rule == &prefix_colon
        })
    }

    /// Assemble the deterministic static system prompt from cached Identity,
    /// progressive-disclosure Skill index, optional non-native tool catalog,
    /// and `system_extra`.
    pub fn build_system_prompt(&self, tools: &[Box<dyn Tool>]) -> String {
        let (identity, skills_section) = {
            let guard = self.prompt_cache.read().unwrap_or_else(|e| e.into_inner());
            (
                guard.identity_section.clone(),
                guard.skills_index_section.clone(),
            )
        };
        let catalog = if self.provider.supports_native_tools_for(&self.model) {
            String::new()
        } else {
            crate::agents::prompt::render_tool_catalog(tools)
        };
        crate::agents::prompt::assemble_system_prompt(
            &identity,
            &catalog,
            &skills_section,
            self.system_extra.as_deref(),
        )
    }

    /// Model-accurate vision check (prevents sending images to text-only models).
    pub fn supports_vision(&self) -> bool {
        self.provider.supports_vision_for(&self.model)
    }

    pub fn with_memory(mut self, memory: Arc<dyn Memory>) -> Self {
        self.memory = Some(memory);
        self
    }

    pub fn with_session_store(mut self, store: Arc<SessionStore>) -> Self {
        self.session_store = Some(store);
        self
    }

    pub fn with_security(mut self, security: Arc<SecurityContext>) -> Self {
        self.security = Some(security);
        self
    }

    pub fn can_delegate(&self) -> bool {
        !self.allow_delegate.is_empty()
    }

    pub fn get_or_create_engine(
        &self,
        session_id: &str,
        memory: Option<Arc<dyn Memory>>,
    ) -> Arc<AsyncMutex<AgentEngine>> {
        self.session_manager.get_or_create(
            session_id,
            memory,
            self.session_store.clone(),
            self.security.clone(),
        )
    }
}

fn load_prompt_assets(workspace: &std::path::Path, agent_id: &str) -> CachedPromptAssets {
    let identity_section =
        crate::identity::load_identity(workspace, Some(agent_id)).to_prompt_section();
    let skills = Arc::new(crate::skills::load_skills(workspace));
    let skills_index_section = crate::skills::skills_to_prompt(&skills);
    CachedPromptAssets {
        identity_section,
        skills,
        skills_index_section,
    }
}

fn expand_tilde(path: &str) -> String {
    if let Some(stripped) = path.strip_prefix('~') {
        let home = home_dir();
        format!("{}{}", home, stripped)
    } else {
        path.to_string()
    }
}

fn default_workspace(agent_id: &str) -> PathBuf {
    PathBuf::from(home_dir())
        .join(".adaclaw")
        .join(format!("workspace-{}", agent_id))
}

fn home_dir() -> String {
    std::env::var("HOME")
        .or_else(|_| std::env::var("USERPROFILE"))
        .or_else(|_| {
            let drive = std::env::var("HOMEDRIVE").unwrap_or_default();
            let path = std::env::var("HOMEPATH").unwrap_or_default();
            if drive.is_empty() && path.is_empty() {
                Err(std::env::VarError::NotPresent)
            } else {
                Ok(format!("{}{}", drive, path))
            }
        })
        .unwrap_or_else(|_| ".".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_session_manager_starts_empty() {
        let sm = SessionManager::new();
        assert_eq!(sm.session_count(), 0);
    }

    #[test]
    fn test_default_workspace_different_agents() {
        assert_ne!(default_workspace("assistant"), default_workspace("coder"));
    }

    #[test]
    fn test_expand_tilde() {
        let expanded = expand_tilde("~/projects");
        assert!(!expanded.starts_with('~'));
        assert!(expanded.ends_with("/projects"));
    }
}
