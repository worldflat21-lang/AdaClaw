//! `start_daemon` — AdaClaw 守护进程主入口
//!
//! 启动顺序：
//! 1. 加载配置
//! 2. 安全检查（容器环境检测、Estop 状态恢复、审计日志初始化）
//! 3. 初始化可观察性（Prometheus / log / noop observer + runtime tracer）
//! 4. 初始化记忆后端
//! 5. 初始化 Provider 池
//! 6. 构建 `AgentRegistry`（每个 Agent 创建独立的 `AgentInstance`）
//! 7. 初始化 `MessageBus` + `AgentRouter`
//! 8. 启动渠道管理器
//! 9. 启动 Gateway HTTP 服务器
//! 10. 启动隧道（可选）
//! 11. 启动 Agent 调度循环（含安全检查：Estop / RateLimit / 审计）
//! 12. 等待 Ctrl-C → 优雅关闭

use crate::agents::delegate::DelegateTool;
use crate::agents::engine::{AgentStreamEvent, TurnOptions};
use crate::agents::instance::AgentInstance;
use crate::agents::registry::AgentRegistry;
use crate::bus::queue::AppMessageBus;
use crate::bus::router::AgentRouter;
use crate::config::schema::{AgentConfig, Config, McpServerConfig as SchemaMcpServerConfig};
use crate::cron::scheduler::HeartbeatScheduler;
use crate::observability::{self, ObserverEvent};
use crate::state::StateManager;
use adaclaw_channels::manager::ChannelManager;
use adaclaw_core::channel::{InboundMessage, MessageBus, MessageContent, OutboundMessage};
use adaclaw_core::memory::Memory;
use adaclaw_core::provider::RequestOptions;
use adaclaw_core::tool::ToolContext;
use adaclaw_memory::factory::{MemoryFactoryConfig, create_memory, create_memory_with_config};
use adaclaw_providers::registry::ProviderOptions;
use adaclaw_providers::reliable::{FallbackEntry, ReliabilityChain};
use adaclaw_providers::router::create_provider_with_options;
use adaclaw_security::{
    approval::ApprovalManager,
    audit::{AuditKind, AuditLogger},
    context::SecurityContext,
    estop::EstopController,
    otp::OtpProvider,
    ratelimit::{RateLimitConfig, RateLimiter},
    sandbox::docker::ContainerEnvironment,
};
use adaclaw_server::{AppState, DirectReply, ModelInfo, StreamItem, start_server_with_state};
use anyhow::Result;
use base64::Engine as _;
use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use tokio::sync::{broadcast, mpsc};
use tokio_util::sync::CancellationToken;
use tracing::{error, info, warn};
use uuid::Uuid;

pub async fn start_daemon() -> Result<()> {
    start_daemon_with_config("config.toml").await
}

pub async fn start_daemon_with_config(config_path: &str) -> Result<()> {
    info!(config = config_path, "Starting AdaClaw daemon...");

    // ── 1. Fail-fast config load + validation ─────────────────────────────────
    let config = Config::load_strict(config_path)?;
    info!(
        agents = ?config.agents.keys().collect::<Vec<_>>(),
        memory_backend = %config.memory.backend,
        gateway = %config.gateway.bind,
        autonomy_level = %config.security.autonomy_level,
        observability = %config.observability.backend,
        tunnel = %config.tunnel.provider,
        "Config loaded"
    );

    // Note: ADACLAW_WORKSPACE is set by `pre_runtime_env_init()` in main.rs
    // before the Tokio runtime starts — the only safe context for set_var.

    // ── 2. 安全子系统初始化 ────────────────────────────────────────────────────

    // 2a. 容器环境检测（Full 模式下警告）
    let autonomy_level = config
        .security
        .autonomy_level
        .parse::<adaclaw_security::approval::AutonomyLevel>()
        .unwrap_or(adaclaw_security::approval::AutonomyLevel::Supervised);
    if !config.security.allow_full_outside_container
        && let Some(warning) = ContainerEnvironment::check_autonomy_safety(&autonomy_level)
    {
        ContainerEnvironment::print_warning(&warning);
    }

    // 2b. Estop 控制器（从磁盘恢复状态）
    let estop_path = config
        .security
        .estop_state_path
        .as_deref()
        .unwrap_or(".adaclaw/estop.json");
    let estop = Arc::new(EstopController::new(estop_path));

    if estop.is_active() {
        warn!("⚠️  ESTOP IS ACTIVE — agents will be blocked until estop is cleared");
        warn!("   Run `adaclaw stop --clear` to resume normal operation");
    }

    // 2c. 审计日志
    let audit_logger: Option<Arc<AuditLogger>> =
        if let Some(audit_path) = &config.security.audit_log {
            match AuditLogger::new(audit_path) {
                Ok(logger) => {
                    info!(path = %audit_path, "Audit logger initialized");
                    let logger = Arc::new(logger);
                    logger.log_started(env!("CARGO_PKG_VERSION"), &config.security.autonomy_level);
                    Some(logger)
                }
                Err(e) => {
                    warn!(error = %e, path = %audit_path, "Failed to initialize audit logger");
                    None
                }
            }
        } else {
            None
        };

    // 2d. 速率限制器
    let rate_limiter = Arc::new(RateLimiter::new(RateLimitConfig {
        per_user: config.security.rate_limit.per_user,
        per_channel: config.security.rate_limit.per_channel,
        max_actions_per_hour: config.security.rate_limit.max_actions_per_hour,
        daily_cost_budget_usd: config.security.rate_limit.daily_cost_budget_usd,
    }));

    info!(
        per_user = %config.security.rate_limit.per_user,
        per_channel = %config.security.rate_limit.per_channel,
        max_actions_per_hour = %config.security.rate_limit.max_actions_per_hour,
        "Rate limiter initialized"
    );

    // 2e. ApprovalManager + optional OtpProvider + unified SecurityContext
    let approval_manager = Arc::new(
        ApprovalManager::new(autonomy_level.clone(), false)
            .with_auto_approve(config.security.auto_approve.clone())
            .with_always_ask(config.security.always_ask.clone())
            .with_timeout_minutes(config.security.approval_timeout_minutes as i64),
    );
    let otp_provider: Option<Arc<OtpProvider>> = if config.security.require_otp_for_estop {
        match std::env::var("ADACLAW_OTP_SECRET") {
            Ok(sec) if !sec.trim().is_empty() => match OtpProvider::from_base32(&sec) {
                Ok(p) => {
                    info!("TOTP provider initialized for estop protection");
                    Some(Arc::new(p))
                }
                Err(e) => {
                    warn!(error = %e, "Invalid ADACLAW_OTP_SECRET; estop OTP disabled");
                    None
                }
            },
            _ => {
                warn!("security.require_otp_for_estop=true but ADACLAW_OTP_SECRET is unset");
                None
            }
        }
    } else {
        None
    };

    let security_ctx = Arc::new(SecurityContext::new(
        Arc::clone(&approval_manager),
        Arc::clone(&estop),
        Arc::clone(&rate_limiter),
        audit_logger.clone(),
        otp_provider.clone(),
        Vec::new(),
    ));

    // ── 3. 可观察性初始化（Phase 7） ──────────────────────────────────────────

    let observer = observability::create_observer(&config.observability.backend);
    info!(
        backend = %config.observability.backend,
        observer = %observer.name(),
        "Observability initialized"
    );

    // Register global observer
    observability::init_global(Arc::clone(&observer));

    // If Prometheus, also register the /metrics encoder with the gateway
    if observer.name() == "prometheus" {
        let obs_for_metrics = Arc::clone(&observer);
        adaclaw_server::routes::metrics::set_metrics_encoder(move || {
            if let Some(p) = obs_for_metrics
                .as_any()
                .downcast_ref::<observability::PrometheusObserver>()
            {
                p.encode()
            } else {
                String::from("# prometheus observer type mismatch\n")
            }
        });
    }

    // Runtime tracer (optional JSONL file)
    let runtime_tracer = config
        .observability
        .runtime_trace_path
        .as_ref()
        .map(|path| {
            let max = config.observability.runtime_trace_max_entries;
            let tracer = crate::observability::RuntimeTracer::new(path, max);
            info!(path = %path, max_entries = max, "Runtime tracer initialized");
            Arc::new(tracer)
        });

    // Log daemon start event
    observability::record(ObserverEvent::ChannelMessage {
        channel: "system".to_string(),
        direction: "inbound".to_string(),
    });

    // ── 4. 记忆后端 ────────────────────────────────────────────────────────────
    let mem_cfg = MemoryFactoryConfig {
        backend: &config.memory.backend,
        path: &config.memory.path,
        embedding_provider: &config.memory.embedding_provider,
        embed_api_key: config.memory.embed_api_key.as_deref(),
        embed_base_url: config.memory.embed_base_url.as_deref(),
    };
    // P0-2 Fix: 去掉 `_memory` 下划线前缀，改为有名变量并传入 dispatch loop
    // Arc::from(Box<dyn Memory>) 正确执行 unsized coercion → Arc<dyn Memory>
    let memory: Arc<dyn Memory> = match create_memory_with_config(&mem_cfg) {
        Ok(m) => {
            info!(
                backend = %config.memory.backend,
                path = %config.memory.path,
                embedding = %config.memory.embedding_provider,
                "Memory backend initialised"
            );
            Arc::from(m)
        }
        Err(e) => {
            warn!(
                "Failed to open memory backend: {}. Falling back to none.",
                e
            );
            Arc::from(create_memory("none", "").expect("none memory always succeeds"))
        }
    };

    // ── 5. Provider 池（接入 ProviderOptions + ReliabilityChain 熔断重试）─────
    let mut providers: HashMap<String, Arc<dyn adaclaw_core::provider::Provider>> = HashMap::new();

    for (name, pcfg) in &config.providers {
        let key = pcfg.api_key.as_deref();
        let url = pcfg.base_url.as_deref();
        let opts = ProviderOptions {
            max_tokens: pcfg.max_tokens,
            timeout_secs: (pcfg.timeout_secs > 0).then_some(pcfg.timeout_secs),
        };
        match create_provider_with_options(name, key, url, &opts) {
            Ok(p) => {
                let chain =
                    ReliabilityChain::from_entries(vec![FallbackEntry::new(Arc::from(p), None)]);
                info!(provider = %name, "Provider registered with ReliabilityChain");
                providers.insert(name.clone(), Arc::new(chain));
            }
            Err(e) => {
                warn!("Failed to create provider '{}': {}", name, e);
            }
        }
    }

    if providers.is_empty()
        && (std::env::var("OPENAI_API_KEY").is_ok()
            || std::env::var("ADACLAW_OPENAI_API_KEY").is_ok())
    {
        let key = std::env::var("OPENAI_API_KEY")
            .or_else(|_| std::env::var("ADACLAW_OPENAI_API_KEY"))
            .ok();
        if let Ok(p) = create_provider_with_options(
            "openai",
            key.as_deref(),
            None,
            &ProviderOptions::default(),
        ) {
            let chain =
                ReliabilityChain::from_entries(vec![FallbackEntry::new(Arc::from(p), None)]);
            info!("Auto-detected OpenAI provider from env (wrapped in ReliabilityChain)");
            providers.insert("openai".to_string(), Arc::new(chain));
        }
    }

    // ── Phase 10: MCP 工具加载 ─────────────────────────────────────────────────
    let mcp_tools: Arc<Vec<adaclaw_tools::mcp::McpTool>> = if !config.tools.mcp_servers.is_empty() {
        info!(
            servers = config.tools.mcp_servers.len(),
            "Loading MCP servers..."
        );
        let loader_configs: std::collections::HashMap<
            String,
            adaclaw_tools::mcp::loader::McpServerConfig,
        > = config
            .tools
            .mcp_servers
            .iter()
            .map(|(name, cfg)| {
                let lc = match cfg {
                    SchemaMcpServerConfig::Stdio {
                        command,
                        args,
                        env,
                        tool_timeout,
                    } => adaclaw_tools::mcp::loader::McpServerConfig::Stdio {
                        command: command.clone(),
                        args: args.clone(),
                        env: env.clone(),
                        tool_timeout: *tool_timeout,
                    },
                    SchemaMcpServerConfig::Http {
                        url,
                        headers,
                        tool_timeout,
                    } => adaclaw_tools::mcp::loader::McpServerConfig::Http {
                        url: url.clone(),
                        headers: headers.clone(),
                        tool_timeout: *tool_timeout,
                    },
                };
                (name.clone(), lc)
            })
            .collect();
        let mcp_vec =
            adaclaw_tools::mcp::loader::McpLoader::load_all_clonable(&loader_configs).await;
        info!(tools = mcp_vec.len(), "MCP tools ready");
        Arc::new(mcp_vec)
    } else {
        Arc::new(vec![])
    };

    // ── 5b. SessionStore — 对话历史持久化 ─────────────────────────────────────
    //
    // 独立于 Memory 后端（Memory 用于语义检索，SessionStore 用于顺序历史恢复）。
    // 存储于 workspace/sessions.db，使用 WAL 模式保证写入可靠性。
    // 进程重启后，AgentEngine 会自动从此 DB 恢复对话历史（"记忆续传"）。
    let sessions_db_path = {
        let ws = config.security.workspace.as_deref().unwrap_or("workspace");
        std::path::Path::new(ws).join("sessions.db")
    };
    let session_store = Arc::new(
        adaclaw_memory::session_store::SessionStore::new(&sessions_db_path.to_string_lossy())
            .unwrap_or_else(|e| {
                warn!(
                    path = %sessions_db_path.display(),
                    error = %e,
                    "Failed to open sessions.db, falling back to in-memory SessionStore \
                     (conversation history will NOT persist across restarts)"
                );
                adaclaw_memory::session_store::SessionStore::new_in_memory()
                    .expect("in-memory SessionStore always succeeds")
            }),
    );
    info!(
        path = %sessions_db_path.display(),
        "SessionStore initialized (conversation history persistence enabled)"
    );

    // ── 6. 构建 AgentRegistry（含 AgentInstance） ──────────────────────────────
    let mut agents_map = config.agents.clone();
    if !agents_map.contains_key("assistant") {
        agents_map.insert("assistant".to_string(), AgentConfig::default());
    }

    let mut registry = AgentRegistry::new("assistant");

    for (agent_id, agent_cfg) in &agents_map {
        let provider = providers
            .get(&agent_cfg.provider)
            .cloned()
            .or_else(|| providers.values().next().cloned());

        let provider = match provider {
            Some(p) => p,
            None => {
                warn!(
                    "No provider '{}' available for agent '{}', skipping",
                    agent_cfg.provider, agent_id
                );
                continue;
            }
        };

        match AgentInstance::new(agent_id, agent_cfg, provider) {
            Ok(instance) => {
                let instance = instance
                    .with_memory(Arc::clone(&memory))
                    .with_session_store(Arc::clone(&session_store))
                    .with_security(Arc::clone(&security_ctx));
                info!(
                    agent_id = %agent_id,
                    model = %agent_cfg.model,
                    tools = instance.tool_registry.len(),
                    allow_delegate = ?instance.allow_delegate,
                    workspace = %instance.workspace.display(),
                    "Agent instance created"
                );
                registry.insert(instance);
            }
            Err(e) => {
                warn!("Failed to create agent '{}': {}", agent_id, e);
            }
        }
    }

    if registry.is_empty() {
        warn!("No agents registered! Creating a fallback assistant agent.");
        if let Some(provider) = providers.values().next().cloned() {
            let cfg = AgentConfig::default();
            if let Ok(inst) = AgentInstance::new("assistant", &cfg, provider) {
                registry.insert(
                    inst.with_memory(Arc::clone(&memory))
                        .with_session_store(Arc::clone(&session_store))
                        .with_security(Arc::clone(&security_ctx)),
                );
            }
        }
    }

    info!(
        agents = ?registry.list_agents(),
        default = %registry.default_agent_id(),
        "Agent registry built"
    );

    let registry = Arc::new(registry);

    // ── 7. Message Bus + AgentRouter ───────────────────────────────────────────
    // Phase 14-P2-2: Bounded channels with explicit capacity (1024 messages).
    // Capacity was 256; 1024 provides headroom for burst traffic while still
    // applying meaningful backpressure.  queue.rs adds a 200ms send timeout.
    let (inbound_tx, inbound_rx) = mpsc::channel::<InboundMessage>(1024);
    let (outbound_tx, _) = broadcast::channel::<OutboundMessage>(1024);

    // P0-3 + P0-4: 在 bus 消费 inbound_tx/outbound_tx 之前克隆，供 Gateway 注入
    let inbound_tx_for_gw = inbound_tx.clone();
    let outbound_tx_for_gw = outbound_tx.clone();

    let bus = Arc::new(AppMessageBus::new(
        inbound_tx,
        outbound_tx,
        config.security.allowlist.clone(),
    ));
    let agent_router = Arc::new(AgentRouter::new(config.routing.clone()));

    let cancel = CancellationToken::new();

    // Build Gateway `AppState` (Bearer auth, fail-closed on non-loopback, Estop, OTP, OpenAI /v1/models)
    let gateway_addr: SocketAddr =
        config.gateway.bind.parse().map_err(|e| {
            anyhow::anyhow!("Invalid gateway.bind '{}': {}", config.gateway.bind, e)
        })?;

    let is_loopback = gateway_addr.ip().is_loopback();
    let has_tunnel = !config.tunnel.provider.is_empty() && config.tunnel.provider != "none";
    if !is_loopback
        && !has_tunnel
        && config
            .gateway
            .bearer_token
            .as_deref()
            .unwrap_or("")
            .is_empty()
    {
        warn!(
            bind = %gateway_addr,
            "Gateway bound to non-loopback without bearer_token — strict fail-closed auth enabled (use pairing code below)"
        );
    }

    let model_infos: Vec<ModelInfo> = registry
        .list_agents()
        .into_iter()
        .filter_map(|id| {
            let inst = registry.get(id)?;
            Some(ModelInfo {
                id: inst.agent_id.clone(),
                provider: inst.provider.name().to_string(),
                underlying_model: inst.model.clone(),
            })
        })
        .collect();

    let server_state = AppState {
        bearer_token: Arc::new(std::sync::RwLock::new(
            config
                .gateway
                .bearer_token
                .clone()
                .filter(|t| !t.trim().is_empty()),
        )),
        require_auth_strict: !is_loopback,
        inbound_tx: Some(inbound_tx_for_gw),
        outbound_tx: Some(outbound_tx_for_gw),
        estop: Some(Arc::clone(&estop)),
        otp: otp_provider.clone(),
        shutdown_cancel: cancel.clone(),
        cors_enabled: config.gateway.cors_enabled,
        models: Arc::new(model_infos),
        ..Default::default()
    };

    if config
        .gateway
        .bearer_token
        .as_deref()
        .unwrap_or("")
        .is_empty()
    {
        let code = server_state
            .pairing
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .generate_new();
        info!(
            pairing_code = %code,
            "Gateway pairing code generated (POST to /v1/pair/exchange to obtain a Bearer token)"
        );
    }

    info!("Gateway AppState configured (OpenAI /v1/chat/completions + /v1/models enabled)");

    // ── 8. 渠道管理器 ──────────────────────────────────────────────────────────
    let mut channel_manager = ChannelManager::new();

    for (chan_name, ch_cfg) in &config.channels {
        match ch_cfg.kind.as_str() {
            "telegram" => {
                if let Some(token) = &ch_cfg.token {
                    let mut ch = adaclaw_channels::telegram::TelegramChannel::new(token.clone())
                        .with_allow_from(ch_cfg.allow_from.clone())
                        .with_group_config(
                            ch_cfg.allow_from_groups.clone(),
                            ch_cfg.require_mention,
                        );
                    if let Some(proxy) = ch_cfg.extra.get("proxy") {
                        ch = ch.with_proxy(proxy.clone());
                    }
                    // Optional Groq Whisper voice transcription
                    // (`[channels.telegram.extra] groq_transcription = "true"`).
                    if ch_cfg.extra.get("groq_transcription").map(String::as_str) == Some("true") {
                        match config.providers.get("groq").and_then(|p| p.api_key.clone()) {
                            Some(groq_key) => {
                                let whisper =
                                    adaclaw_providers::groq::GroqWhisper::new(groq_key, None);
                                let lang = ch_cfg.extra.get("transcription_language").cloned();
                                ch = ch.with_transcriber(Arc::new(whisper), lang);
                                info!(
                                    "Telegram '{}': Groq Whisper transcription enabled",
                                    chan_name
                                );
                            }
                            None => warn!(
                                "Telegram '{}': groq_transcription=true but no Groq API key \
                                 (set [providers.groq].api_key or GROQ_API_KEY)",
                                chan_name
                            ),
                        }
                    }
                    channel_manager.register(Arc::new(ch));
                    info!("Registered telegram channel '{}'", chan_name);
                } else {
                    warn!("Telegram channel '{}' has no token, skipping", chan_name);
                }
            }
            "cli" | "" => {
                let ch = Arc::new(adaclaw_channels::cli::CliChannel::new());
                channel_manager.register(ch);
                info!("Registered CLI channel '{}'", chan_name);
            }
            "dingtalk" => {
                let port: u16 = ch_cfg
                    .extra
                    .get("webhook_port")
                    .and_then(|s| s.parse().ok())
                    .unwrap_or(9001);
                let path = ch_cfg
                    .extra
                    .get("webhook_path")
                    .cloned()
                    .unwrap_or_else(|| "/webhook/dingtalk".to_string());
                let ch = Arc::new(adaclaw_channels::dingtalk::DingTalkChannel::new(
                    ch_cfg.webhook_secret.clone(),
                    ch_cfg.allow_from.clone(),
                    port,
                    path,
                ));
                channel_manager.register(ch);
                info!(
                    "Registered DingTalk channel '{}' on port {}",
                    chan_name, port
                );
            }
            "feishu" => {
                let app_id = ch_cfg.extra.get("app_id").cloned().unwrap_or_default();
                let app_secret = ch_cfg.extra.get("app_secret").cloned().unwrap_or_default();
                let vtoken = ch_cfg.extra.get("verification_token").cloned();
                let port: u16 = ch_cfg
                    .extra
                    .get("webhook_port")
                    .and_then(|s| s.parse().ok())
                    .unwrap_or(9002);
                let path = ch_cfg
                    .extra
                    .get("webhook_path")
                    .cloned()
                    .unwrap_or_else(|| "/webhook/feishu".to_string());
                let ch = Arc::new(adaclaw_channels::feishu::FeishuChannel::new(
                    app_id,
                    app_secret,
                    vtoken,
                    ch_cfg.allow_from.clone(),
                    port,
                    path,
                ));
                channel_manager.register(ch);
                info!("Registered Feishu channel '{}' on port {}", chan_name, port);
            }
            "wechat_work" | "wecom" => {
                let token = ch_cfg.token.clone().unwrap_or_default();
                let aes_key = ch_cfg.extra.get("encoding_aes_key").cloned();
                let port: u16 = ch_cfg
                    .extra
                    .get("webhook_port")
                    .and_then(|s| s.parse().ok())
                    .unwrap_or(9003);
                let path = ch_cfg
                    .extra
                    .get("webhook_path")
                    .cloned()
                    .unwrap_or_else(|| "/webhook/wecom".to_string());
                let ch = Arc::new(adaclaw_channels::wechat_work::WeComChannel::new(
                    token,
                    aes_key,
                    ch_cfg.allow_from.clone(),
                    port,
                    path,
                ));
                channel_manager.register(ch);
                info!("Registered WeCom channel '{}' on port {}", chan_name, port);
            }
            "discord" => {
                if let Some(token) = &ch_cfg.token {
                    let intents: Option<u64> =
                        ch_cfg.extra.get("intents").and_then(|s| s.parse().ok());
                    let ch = Arc::new(adaclaw_channels::discord::DiscordChannel::new(
                        token.clone(),
                        ch_cfg.allow_from.clone(),
                        intents,
                    ));
                    channel_manager.register(ch);
                    info!("Registered Discord channel '{}'", chan_name);
                } else {
                    warn!("Discord channel '{}' has no token, skipping", chan_name);
                }
            }
            "slack" => {
                if let Some(token) = &ch_cfg.token {
                    let signing_secret = ch_cfg
                        .webhook_secret
                        .clone()
                        .or_else(|| ch_cfg.extra.get("signing_secret").cloned());
                    let port: u16 = ch_cfg
                        .extra
                        .get("webhook_port")
                        .and_then(|s| s.parse().ok())
                        .unwrap_or(9004);
                    let path = ch_cfg
                        .extra
                        .get("webhook_path")
                        .cloned()
                        .unwrap_or_else(|| "/webhook/slack".to_string());
                    let ch = Arc::new(adaclaw_channels::slack::SlackChannel::new(
                        token.clone(),
                        signing_secret,
                        ch_cfg.allow_from.clone(),
                        port,
                        path,
                    ));
                    channel_manager.register(ch);
                    info!("Registered Slack channel '{}' on port {}", chan_name, port);
                } else {
                    warn!("Slack channel '{}' has no token, skipping", chan_name);
                }
            }
            "webhook" => {
                let port: u16 = ch_cfg
                    .extra
                    .get("webhook_port")
                    .and_then(|s| s.parse().ok())
                    .unwrap_or(9005);
                let path = ch_cfg
                    .extra
                    .get("webhook_path")
                    .cloned()
                    .unwrap_or_else(|| "/webhook/custom".to_string());
                let outbound_url = ch_cfg.extra.get("outbound_url").cloned();
                let ch = Arc::new(adaclaw_channels::webhook::WebhookChannel::new(
                    ch_cfg.webhook_secret.clone(),
                    ch_cfg.allow_from.clone(),
                    port,
                    path,
                    outbound_url,
                ));
                channel_manager.register(ch);
                info!(
                    "Registered Webhook channel '{}' on port {}",
                    chan_name, port
                );
            }
            // P1-1 Fix: WhatsApp 渠道注册（之前遗漏）
            "whatsapp" => {
                if let Some(access_token) = &ch_cfg.token {
                    let phone_number_id = ch_cfg
                        .extra
                        .get("phone_number_id")
                        .cloned()
                        .unwrap_or_default();
                    let verify_token = ch_cfg
                        .extra
                        .get("verify_token")
                        .cloned()
                        .unwrap_or_default();
                    let app_secret = ch_cfg.webhook_secret.clone();
                    let port: u16 = ch_cfg
                        .extra
                        .get("webhook_port")
                        .and_then(|s| s.parse().ok())
                        .unwrap_or(9006);
                    let path = ch_cfg
                        .extra
                        .get("webhook_path")
                        .cloned()
                        .unwrap_or_else(|| "/whatsapp".to_string());
                    let ch = Arc::new(adaclaw_channels::whatsapp::WhatsAppChannel::new(
                        access_token.clone(),
                        phone_number_id,
                        verify_token,
                        app_secret,
                        ch_cfg.allow_from.clone(),
                        port,
                        path,
                    ));
                    channel_manager.register(ch);
                    info!(
                        "Registered WhatsApp channel '{}' on port {}",
                        chan_name, port
                    );
                } else {
                    warn!(
                        "WhatsApp channel '{}' has no token (access_token), skipping",
                        chan_name
                    );
                }
            }
            other => {
                warn!(
                    "Unknown channel kind '{}' for '{}', skipping",
                    other, chan_name
                );
            }
        }
    }

    // ── 9. Gateway HTTP 服务器 ──────────────────────────────────────────────────
    let server_state_gw = server_state.clone();
    tokio::spawn(async move {
        if let Err(e) = start_server_with_state(gateway_addr, server_state_gw, None).await {
            error!("Gateway error: {}", e);
        }
    });
    info!(
        "Gateway listening on http://{} (OpenAI API: http://{}/v1/chat/completions)",
        gateway_addr, gateway_addr
    );
    if config.observability.backend == "prometheus" {
        info!("Metrics available at http://{}/metrics", gateway_addr);
    }

    // ── 渠道管理器 ──────────────────────────────────────────────────────────────
    let outbound_rx = bus.subscribe_outbound();
    let bus_dyn: Arc<dyn MessageBus> = Arc::clone(&bus) as Arc<dyn MessageBus>;
    let cancel_ch = cancel.clone();
    let channel_manager = Arc::new(channel_manager);
    let cm_run = Arc::clone(&channel_manager);
    tokio::spawn(async move {
        tokio::select! {
            res = cm_run.start_all(bus_dyn, outbound_rx) => {
                if let Err(e) = res {
                    error!("Channel manager error: {}", e);
                }
            }
            _ = cancel_ch.cancelled() => {
                info!("Channels shutting down");
                let _ = cm_run.stop_all().await;
            }
        }
    });

    // ── 10. 隧道启动（Phase 7） ─────────────────────────────────────────────────
    let gateway_port: u16 = gateway_addr.port();
    let _tunnel_handle = if config.tunnel.provider != "none" && !config.tunnel.provider.is_empty() {
        let handle = crate::tunnel::start_tunnel(
            &config.tunnel.provider,
            gateway_port,
            config.tunnel.cloudflare_token.as_deref(),
            config.tunnel.ngrok_token.as_deref(),
            config.tunnel.ngrok_domain.as_deref(),
            config.tunnel.tailscale_funnel,
        );
        if let Some(ref h) = handle {
            info!(
                provider = %h.provider,
                public_url = ?h.public_url,
                "Tunnel started"
            );
        }
        handle
    } else {
        None
    };

    // ── Phase 10+: StateManager — 持久化最近活跃渠道追踪 ──────────────────────
    //
    // 对标 picoclaw pkg/state/state.go。
    // 追踪最近一次真实用户消息的 (channel, session_id)，
    // 供 Heartbeat 在 target_channel 未配置时动态回传结果。
    let workspace_path =
        std::path::Path::new(config.security.workspace.as_deref().unwrap_or("workspace"));
    let state_manager = Arc::new(StateManager::new(workspace_path));
    info!(
        path = %workspace_path.join("state").join("state.json").display(),
        last_channel = ?state_manager.get_last_channel(),
        "StateManager initialized"
    );

    // ── Phase 10: Heartbeat 调度器 ─────────────────────────────────────────────
    if config.heartbeat.enabled {
        let heartbeat_scheduler = HeartbeatScheduler::new(
            config.heartbeat.clone(),
            config
                .security
                .workspace
                .as_deref()
                .unwrap_or("workspace")
                .to_string(),
        )
        // 注入 StateManager：当 target_channel 未配置时动态解析最近活跃渠道
        .with_state(Arc::clone(&state_manager))
        // 注入 AgentRegistry + AppMessageBus 以支持 Long task 子 Agent 生成
        // （HEARTBEAT.md 中 `## Long Tasks` 下的任务将在独立 Tokio 任务中执行）
        .with_registry(Arc::clone(&registry))
        .with_spawn_bus(Arc::clone(&bus));

        let bus_heartbeat: Arc<dyn MessageBus> = Arc::clone(&bus) as Arc<dyn MessageBus>;
        let cancel_hb = cancel.clone();
        tokio::spawn(async move {
            tokio::select! {
                res = heartbeat_scheduler.start(bus_heartbeat) => {
                    if let Err(e) = res {
                        error!("Heartbeat scheduler error: {}", e);
                    }
                }
                _ = cancel_hb.cancelled() => {
                    info!("Heartbeat scheduler shutting down");
                }
            }
        });
        info!(
            interval_mins = config.heartbeat.interval_minutes,
            "Heartbeat scheduler started"
        );
    }

    // ── 11. Agent 调度循环 ───────────────────────────────────────────────────────
    let cancel_agent = cancel.clone();
    let observer_clone = Arc::clone(&observer);
    let tracer_clone = runtime_tracer.clone();
    let server_state_agent = server_state.clone();
    tokio::spawn(agent_dispatch_loop(
        inbound_rx,
        bus,
        agent_router,
        registry,
        estop,
        rate_limiter,
        audit_logger,
        observer_clone,
        tracer_clone,
        Arc::clone(&mcp_tools),
        Arc::clone(&memory),
        state_manager,
        server_state_agent,
        cancel_agent,
    ));

    info!(
        "AdaClaw daemon running (autonomy: {}). Press Ctrl-C to stop.",
        config.security.autonomy_level
    );

    // ── 12. 等待 Ctrl-C 或 HTTP /v1/stop shutdown 信号 → 优雅关闭 ─────────────
    tokio::select! {
        _ = tokio::signal::ctrl_c() => {
            info!("Ctrl-C received — shutting down gracefully...");
        }
        _ = cancel.cancelled() => {
            info!("Shutdown signal received via gateway — shutting down gracefully...");
        }
    }

    observer.flush();
    cancel.cancel();
    let _ = channel_manager.stop_all().await;
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    info!("Daemon stopped.");
    Ok(())
}

/// Helper to surface early rejections (estop, rate-limit, missing agent) cleanly
/// across all three transports: SSE `stream_id`, per-request `request_id` oneshot,
/// or channel `OutboundMessage`.
fn send_rejection_reply(
    bus: &Arc<AppMessageBus>,
    server_state: &AppState,
    msg: &InboundMessage,
    text: String,
) {
    if let Some(sid) = msg.metadata.get("stream_id").and_then(|v| v.as_str()) {
        server_state.push_stream(sid, StreamItem::Error(text));
        return;
    }
    if let Some(rid) = msg.metadata.get("request_id").and_then(|v| v.as_str())
        && server_state.resolve_reply(rid, Err(text.clone()))
    {
        return;
    }
    let out = OutboundMessage {
        id: Uuid::new_v4(),
        target_channel: msg.channel.clone(),
        target_session_id: msg.session_id.clone(),
        content: MessageContent::Text(text),
        reply_to: Some(msg.id),
    };
    let _ = bus.send_outbound(out);
}

// ── Agent 调度循环 ────────────────────────────────────────────────────────────

#[allow(clippy::too_many_arguments)]
async fn agent_dispatch_loop(
    mut inbound_rx: mpsc::Receiver<InboundMessage>,
    bus: Arc<AppMessageBus>,
    router: Arc<AgentRouter>,
    registry: Arc<AgentRegistry>,
    estop: Arc<EstopController>,
    rate_limiter: Arc<RateLimiter>,
    audit_logger: Option<Arc<AuditLogger>>,
    observer: Arc<dyn observability::Observer>,
    tracer: Option<Arc<crate::observability::RuntimeTracer>>,
    mcp_tools: Arc<Vec<adaclaw_tools::mcp::McpTool>>,
    memory: Arc<dyn Memory>,
    state: Arc<StateManager>,
    server_state: AppState,
    cancel: CancellationToken,
) {
    loop {
        tokio::select! {
            Some(msg) = inbound_rx.recv() => {
                if msg.channel == "system" {
                    handle_system_message(msg, &bus);
                    continue;
                }

                if msg.sender_id != "heartbeat"
                    && !msg.channel.starts_with("system:")
                    && msg.channel != "system"
                    && msg.channel != "gateway"
                    && msg.channel != "openai_api"
                {
                    state.update_last_active(&msg.channel, &msg.session_id);
                }

                observer.record_event(&ObserverEvent::ChannelMessage {
                    channel: msg.channel.clone(),
                    direction: "inbound".to_string(),
                });

                // ── 1. Estop KillAll check (signals SSE/HTTP callers cleanly!) ──
                if estop.is_killed() {
                    warn!(sender = %msg.sender_id, channel = %msg.channel, "Message rejected: KillAll estop active");
                    if let Some(ref logger) = audit_logger {
                        logger.log(adaclaw_security::audit::AuditEvent::new(
                            AuditKind::UnauthorizedAccess {
                                sender_id: msg.sender_id.clone(),
                                channel: msg.channel.clone(),
                                reason: "KillAll estop is active".to_string(),
                            }
                        ));
                    }
                    send_rejection_reply(
                        &bus,
                        &server_state,
                        &msg,
                        "🚨 Emergency stop is active. All operations are suspended.".to_string(),
                    );
                    continue;
                }

                // ── 2. Rate limit check ───────────────────────────────────────
                if let Err(reason) = rate_limiter.check_message(&msg.sender_id, &msg.channel) {
                    warn!(sender = %msg.sender_id, channel = %msg.channel, reason = %reason, "Rate limit exceeded");
                    if let Some(ref logger) = audit_logger {
                        logger.log_rate_limit(&msg.sender_id, &msg.channel, "per_user");
                    }
                    observer.record_event(&ObserverEvent::Error {
                        component: "ratelimit".to_string(),
                        message: reason.clone(),
                    });
                    send_rejection_reply(&bus, &server_state, &msg, reason);
                    continue;
                }

                // ── 3. Audit inbound message ──────────────────────────────────
                if let Some(ref logger) = audit_logger {
                    let preview = match &msg.content {
                        MessageContent::Text(t) => t.chars().take(100).collect::<String>(),
                        MessageContent::Image(_) => "[image]".to_string(),
                        MessageContent::Audio(_) => "[audio]".to_string(),
                        MessageContent::File { name, .. } => format!("[file: {}]", name),
                    };
                    logger.log_message(&msg.channel, &msg.sender_id, &preview);
                }

                let text = match &msg.content {
                    MessageContent::Text(t) => t.clone(),
                    MessageContent::Image(_) => msg
                        .metadata
                        .get("caption")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string(),
                    other => {
                        let kind = match other {
                            MessageContent::Audio(_) => "audio",
                            MessageContent::File { .. } => "file",
                            _ => "non-text",
                        };
                        warn!(sender = %msg.sender_id, kind, "Unsupported message content, ignoring");
                        continue;
                    }
                };
                let raw_images = collect_inbound_images(&msg.content, &msg.metadata);
                let stream_id = msg
                    .metadata
                    .get("stream_id")
                    .and_then(|v| v.as_str())
                    .map(str::to_string);
                let request_id = msg
                    .metadata
                    .get("request_id")
                    .and_then(|v| v.as_str())
                    .map(str::to_string);

                // Honor explicit `metadata["agent"]` (from /v1/chat & /v1/chat/completions) before routing rules.
                let agent_id = msg
                    .metadata
                    .get("agent")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .unwrap_or_else(|| router.route_or(&msg, registry.default_agent_id()));

                let instance = match registry.get(&agent_id) {
                    Some(i) => i,
                    None => {
                        warn!(agent = %agent_id, "Agent not found, trying default");
                        match registry.get_default() {
                            Some(i) => i,
                            None => {
                                error!("No agents available to handle message");
                                send_rejection_reply(
                                    &bus,
                                    &server_state,
                                    &msg,
                                    "No AI agent is configured on this server.".to_string(),
                                );
                                continue;
                            }
                        }
                    }
                };

                // Model-level vision gating
                let mut text = text;
                let images: Vec<adaclaw_core::provider::ImageData> = if raw_images.is_empty() {
                    Vec::new()
                } else if instance.supports_vision() {
                    raw_images
                } else {
                    let note = "(An image was attached, but the current model cannot process images.)";
                    if text.is_empty() {
                        text = note.to_string();
                    } else {
                        text.push_str("\n\n");
                        text.push_str(note);
                    }
                    Vec::new()
                };

                // Build tool list: built-ins + ALLOWLIST-FILTERED MCP tools + optional DelegateTool
                let mut tools = instance.build_tools();
                tools.extend(instance.filter_mcp_tools(&mcp_tools));

                if instance.can_delegate() {
                    tools.push(Box::new(
                        DelegateTool::new(
                            instance.agent_id.clone(),
                            Arc::clone(&registry),
                            Arc::clone(&bus),
                        )
                        .with_mcp_tools(Arc::clone(&mcp_tools)),
                    ));
                }

                let system_prompt = instance.build_system_prompt(&tools);

                // Optional per-request overrides from OpenAI API metadata
                let req_opts = RequestOptions {
                    max_tokens: msg
                        .metadata
                        .get("max_tokens")
                        .and_then(|v| v.as_u64())
                        .map(|n| n as u32),
                    reasoning_effort: msg
                        .metadata
                        .get("reasoning_effort")
                        .and_then(|v| v.as_str())
                        .map(str::to_string),
                    enable_prompt_cache: true,
                    ..Default::default()
                };

                let provider = Arc::clone(&instance.provider);
                let provider_name = provider.name().to_string();
                let model = instance.model.clone();
                let temperature = instance.temperature;
                let max_iterations = instance.max_iterations;
                let agent_id_owned = instance.agent_id.clone();
                let session_id = msg.session_id.clone();
                let sender_id = msg.sender_id.clone();
                let target_channel = msg.channel.clone();
                let reply_to = Some(msg.id);
                let bus_ref = Arc::clone(&bus);
                let audit_ref = audit_logger.clone();
                let observer_ref = Arc::clone(&observer);
                let tracer_ref = tracer.clone();
                let server_state_task = server_state.clone();
                let turn_cancel = cancel.child_token();

                if let Some(ref logger) = audit_logger {
                    logger.log(
                        adaclaw_security::audit::AuditEvent::new(
                            AuditKind::AgentStarted {
                                agent_id: agent_id_owned.clone(),
                                model: model.clone(),
                            }
                        ).with_agent(&agent_id_owned).with_channel(&target_channel)
                    );
                }

                observer.record_event(&ObserverEvent::AgentTurn {
                    agent_id: agent_id_owned.clone(),
                    provider: provider_name.clone(),
                    model: model.clone(),
                });

                let engine_arc = instance.get_or_create_engine(&session_id, Some(Arc::clone(&memory)));
                let turn_start = std::time::Instant::now();

                tokio::spawn(async move {
                    // Link client SSE disconnect token -> turn_cancel so dropping an SSE
                    // client immediately cancels the in-flight LLM stream & tools!
                    if let Some(ref sid) = stream_id
                        && let Some(client_cancel) = server_state_task.stream_cancel_token(sid)
                    {
                        let tc = turn_cancel.clone();
                        tokio::spawn(async move {
                            client_cancel.cancelled().await;
                            tc.cancel();
                        });
                    }

                    let tool_ctx = ToolContext {
                        cancel: turn_cancel.clone(),
                        channel: target_channel.clone(),
                        session_id: session_id.clone(),
                        agent_id: agent_id_owned.clone(),
                        sender_id,
                    };

                    let engine = engine_arc.lock().await;

                    // ── Streaming path (/v1/chat/stream & /v1/chat/completions stream=true) ──
                    if let Some(sid) = stream_id {
                        let (tx, mut rx) = tokio::sync::mpsc::channel::<AgentStreamEvent>(64);
                        let sid_fwd = sid.clone();
                        let state_fwd = server_state_task.clone();
                        let fwd = tokio::spawn(async move {
                            while let Some(ev) = rx.recv().await {
                                match ev {
                                    AgentStreamEvent::TextDelta(d) => {
                                        state_fwd.push_stream(&sid_fwd, StreamItem::Delta(d));
                                    }
                                    AgentStreamEvent::ReasoningDelta(r) => {
                                        state_fwd.push_stream(&sid_fwd, StreamItem::ReasoningDelta(r));
                                    }
                                }
                            }
                        });

                        let opts = TurnOptions {
                            system: Some(system_prompt.as_str()),
                            max_iterations: Some(max_iterations),
                            images: &images,
                            deltas: Some(&tx),
                            tool_context: tool_ctx,
                            request_options: req_opts,
                        };
                        let r = engine
                            .run_turn(provider.as_ref(), &tools, &text, &model, temperature, opts)
                            .await;
                        drop(engine);
                        drop(tx);
                        let _ = fwd.await;

                        let success = r.is_ok();
                        match r {
                            Ok(turn_out) => {
                                if let Some(u) = turn_out.usage {
                                    server_state_task.push_stream(&sid, StreamItem::Usage(u));
                                }
                                server_state_task.push_stream(&sid, StreamItem::Done);
                            }
                            Err(e) => {
                                error!(agent = %agent_id_owned, error = %e, "Agent error (streaming)");
                                server_state_task
                                    .push_stream(&sid, StreamItem::Error(e.to_string()));
                            }
                        }
                        observer_ref.record_event(&ObserverEvent::AgentTurnEnd {
                            agent_id: agent_id_owned.clone(),
                            provider: provider_name,
                            model: model.clone(),
                            duration: turn_start.elapsed(),
                            success,
                        });
                        return;
                    }

                    // ── Non-streaming path (channels + /v1/chat + /v1/chat/completions) ──
                    let opts = TurnOptions {
                        system: Some(system_prompt.as_str()),
                        max_iterations: Some(max_iterations),
                        images: &images,
                        deltas: None,
                        tool_context: tool_ctx,
                        request_options: req_opts,
                    };
                    let result = engine
                        .run_turn(provider.as_ref(), &tools, &text, &model, temperature, opts)
                        .await;
                    drop(engine);

                    let duration = turn_start.elapsed();

                    match result {
                        Ok(turn_out) => {
                            observer_ref.record_event(&ObserverEvent::AgentTurnEnd {
                                agent_id: agent_id_owned.clone(),
                                provider: provider_name,
                                model: model.clone(),
                                duration,
                                success: true,
                            });

                            if let Some(ref tracer) = tracer_ref {
                                tracer.record_simple(
                                    "agent_turn_end",
                                    Some(&agent_id_owned),
                                    Some(&target_channel),
                                    None,
                                    Some(&model),
                                    Some(true),
                                    None,
                                    Some(duration.as_millis() as u64),
                                );
                            }

                            observer_ref.record_event(&ObserverEvent::ChannelMessage {
                                channel: target_channel.clone(),
                                direction: "outbound".to_string(),
                            });

                            // Direct oneshot reply for HTTP /v1/chat & /v1/chat/completions
                            if let Some(ref rid) = request_id
                                && server_state_task.resolve_reply(
                                    rid,
                                    Ok(DirectReply {
                                        content: turn_out.content.clone(),
                                        reasoning_content: turn_out.reasoning_content.clone(),
                                        usage: turn_out.usage,
                                    }),
                                )
                            {
                                return;
                            }

                            let out = OutboundMessage {
                                id: Uuid::new_v4(),
                                target_channel,
                                target_session_id: session_id,
                                content: MessageContent::Text(turn_out.content),
                                reply_to,
                            };
                            if let Err(e) = bus_ref.send_outbound(out) {
                                warn!("Failed to send outbound message: {}", e);
                            }
                        }
                        Err(e) => {
                            error!(agent = %agent_id_owned, error = %e, "Agent error");

                            observer_ref.record_event(&ObserverEvent::AgentTurnEnd {
                                agent_id: agent_id_owned.clone(),
                                provider: provider_name,
                                model: model.clone(),
                                duration,
                                success: false,
                            });
                            observer_ref.record_event(&ObserverEvent::Error {
                                component: "agent".to_string(),
                                message: e.to_string(),
                            });

                            if let Some(ref logger) = audit_ref {
                                logger.log(
                                    adaclaw_security::audit::AuditEvent::new(
                                        AuditKind::AgentError {
                                            agent_id: agent_id_owned.clone(),
                                            error: e.to_string(),
                                        }
                                    ).with_agent(&agent_id_owned)
                                );
                            }

                            if let Some(ref rid) = request_id
                                && server_state_task.resolve_reply(rid, Err(e.to_string()))
                            {
                                return;
                            }

                            let error_out = OutboundMessage {
                                id: Uuid::new_v4(),
                                target_channel,
                                target_session_id: session_id,
                                content: MessageContent::Text(
                                    "⚠️ AI service temporarily unavailable. Please try again later.".to_string()
                                ),
                                reply_to,
                            };
                            if let Err(send_err) = bus_ref.send_outbound(error_out) {
                                warn!(error = %send_err, "Failed to send agent error response to user");
                            }
                        }
                    }
                });
            }

            _ = cancel.cancelled() => {
                info!("Agent dispatch loop shutting down");
                break;
            }
        }
    }
}

// ── Image helpers ─────────────────────────────────────────────────────────────

/// Detect an image's MIME type from its leading magic bytes.
///
/// `MessageContent::Image` carries only raw bytes (no MIME type), but both the
/// OpenAI and Anthropic APIs require one alongside base64 image data.  Covers
/// the common web formats; defaults to PNG when unrecognised.
fn detect_image_media_type(bytes: &[u8]) -> &'static str {
    if bytes.starts_with(&[0x89, b'P', b'N', b'G']) {
        "image/png"
    } else if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        "image/jpeg"
    } else if bytes.starts_with(b"GIF8") {
        "image/gif"
    } else if bytes.len() > 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        "image/webp"
    } else {
        "image/png"
    }
}

/// Collect images attached to an inbound message, from either:
///   1. `metadata["images"]` — a base64 array `[{media_type, data_base64}, …]`
///      (used by the HTTP `/v1/chat` endpoint; supports several images), or
///   2. a `MessageContent::Image` payload — raw bytes whose MIME type is sniffed
///      from magic bytes (used by Telegram/CLI; one image).
///
/// Returns images *un-gated* by vision capability — the caller decides whether
/// the active provider can actually use them.
fn collect_inbound_images(
    content: &MessageContent,
    metadata: &HashMap<String, serde_json::Value>,
) -> Vec<adaclaw_core::provider::ImageData> {
    use adaclaw_core::provider::ImageData;

    // 1. metadata["images"]: [{ "media_type": "...", "data_base64": "..." }, …]
    if let Some(arr) = metadata.get("images").and_then(|v| v.as_array()) {
        let imgs: Vec<ImageData> = arr
            .iter()
            .filter_map(|v| {
                Some(ImageData {
                    media_type: v.get("media_type")?.as_str()?.to_string(),
                    data_base64: v.get("data_base64")?.as_str()?.to_string(),
                })
            })
            .collect();
        if !imgs.is_empty() {
            return imgs;
        }
    }

    // 2. MessageContent::Image(bytes): sniff MIME + base64-encode.
    if let MessageContent::Image(bytes) = content {
        return vec![ImageData {
            media_type: detect_image_media_type(bytes).to_string(),
            data_base64: base64::engine::general_purpose::STANDARD.encode(bytes),
        }];
    }

    Vec::new()
}

// ── System Channel 处理 ───────────────────────────────────────────────────────

fn handle_system_message(msg: InboundMessage, bus: &Arc<AppMessageBus>) {
    let text = match &msg.content {
        MessageContent::Text(t) => t.clone(),
        _ => {
            warn!("system message with non-text content, ignoring");
            return;
        }
    };

    let origin_channel = msg
        .metadata
        .get("origin_channel")
        .and_then(|v| v.as_str())
        .unwrap_or_else(|| msg.session_id.split('\x1E').next().unwrap_or("cli"))
        .to_string();

    let origin_session = msg
        .metadata
        .get("origin_session")
        .and_then(|v| v.as_str())
        .unwrap_or_else(|| msg.session_id.split('\x1E').nth(1).unwrap_or("default"))
        .to_string();

    let task_id = msg
        .metadata
        .get("task_id")
        .and_then(|v| v.as_str())
        .unwrap_or("unknown");

    tracing::debug!(
        task_id = %task_id,
        origin_channel = %origin_channel,
        origin_session = %origin_session,
        "Routing sub-agent result back to origin"
    );

    let out = OutboundMessage {
        id: Uuid::new_v4(),
        target_channel: origin_channel,
        target_session_id: origin_session,
        content: MessageContent::Text(text),
        reply_to: None,
    };

    if let Err(e) = bus.send_outbound(out) {
        warn!(error = %e, "Failed to route sub-agent result back to origin channel");
    }
}

#[cfg(test)]
mod tests {
    use super::{collect_inbound_images, detect_image_media_type};
    use adaclaw_core::channel::MessageContent;
    use std::collections::HashMap;

    #[test]
    fn detects_common_image_formats_from_magic_bytes() {
        assert_eq!(
            detect_image_media_type(&[0x89, b'P', b'N', b'G', 0x0d]),
            "image/png"
        );
        assert_eq!(
            detect_image_media_type(&[0xFF, 0xD8, 0xFF, 0xE0]),
            "image/jpeg"
        );
        assert_eq!(detect_image_media_type(b"GIF89a"), "image/gif");
        let webp = [
            b'R', b'I', b'F', b'F', 0, 0, 0, 0, b'W', b'E', b'B', b'P', 0,
        ];
        assert_eq!(detect_image_media_type(&webp), "image/webp");
        // Unrecognised → default png
        assert_eq!(detect_image_media_type(&[0x00, 0x01, 0x02]), "image/png");
    }

    #[test]
    fn collect_images_from_metadata_array_supports_multiple() {
        let mut md: HashMap<String, serde_json::Value> = HashMap::new();
        md.insert(
            "images".to_string(),
            serde_json::json!([
                {"media_type": "image/png", "data_base64": "AAAA"},
                {"media_type": "image/jpeg", "data_base64": "BBBB"}
            ]),
        );
        let imgs = collect_inbound_images(&MessageContent::Text("hi".into()), &md);
        assert_eq!(imgs.len(), 2);
        assert_eq!(imgs[0].media_type, "image/png");
        assert_eq!(imgs[0].data_base64, "AAAA");
        assert_eq!(imgs[1].media_type, "image/jpeg");
    }

    #[test]
    fn collect_images_from_message_content_sniffs_mime() {
        // A PNG magic-byte payload via MessageContent::Image.
        let png = vec![0x89, b'P', b'N', b'G', 0x0d, 0x0a];
        let imgs = collect_inbound_images(&MessageContent::Image(png), &HashMap::new());
        assert_eq!(imgs.len(), 1);
        assert_eq!(imgs[0].media_type, "image/png");
        // base64 of the bytes is present.
        assert!(!imgs[0].data_base64.is_empty());
    }

    #[test]
    fn collect_images_none_for_plain_text() {
        let imgs = collect_inbound_images(&MessageContent::Text("hi".into()), &HashMap::new());
        assert!(imgs.is_empty());
    }
}
