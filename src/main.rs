// Optional jemalloc global allocator (`--features jemalloc`).
#[cfg(all(feature = "jemalloc", not(target_env = "msvc")))]
#[global_allocator]
static ALLOC: tikv_jemallocator::Jemalloc = tikv_jemallocator::Jemalloc;

use clap::{Parser, Subcommand};

pub mod agents;
pub mod bus;
pub mod cli;
pub mod config;
pub mod cron;
pub mod daemon;
pub mod identity;
pub mod observability;
pub mod skills;
pub mod state;
pub mod tunnel;

#[derive(Parser)]
#[command(
    author,
    version,
    about = "AdaClaw — Lightweight Rust AI Agent Runtime",
    long_about = None
)]
struct Cli {
    /// Path to configuration file (default: config.toml)
    #[arg(short, long, global = true, default_value = "config.toml")]
    config: String,

    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Start the AdaClaw daemon (gateway + channels + OpenAI API + agent loop)
    Run,
    /// Start an interactive streaming chat session in the terminal
    Chat {
        /// Provider to use (default: first configured in config.toml or openai)
        #[arg(long)]
        provider: Option<String>,
        /// Model to use (default: from config or gpt-4o)
        #[arg(long)]
        model: Option<String>,
    },
    /// List the models a provider currently offers (queried live via its API)
    Models {
        /// Provider name (default: first configured)
        #[arg(long)]
        provider: Option<String>,
    },
    /// Manage and validate configuration
    Config {
        #[command(subcommand)]
        action: ConfigAction,
    },
    /// Trigger or clear emergency stop / shut down the running daemon
    Stop {
        /// Estop level: kill_all | tool_freeze | network_kill | domain_block
        #[arg(long, default_value = "kill_all")]
        level: String,
        /// Domains to block (when --level domain_block)
        #[arg(long)]
        domain: Vec<String>,
        /// Optional reason recorded in estop state
        #[arg(long)]
        reason: Option<String>,
        /// Clear an active emergency stop instead of engaging one
        #[arg(long)]
        clear: bool,
        /// 6-digit TOTP code when clearing an OTP-protected estop
        #[arg(long)]
        otp: Option<String>,
        /// Also trigger graceful daemon shutdown
        #[arg(long)]
        shutdown: bool,
    },
    /// Show current daemon status
    Status,
    /// Run diagnostic checks
    Doctor,
    /// Run the interactive setup wizard
    Onboard,
    /// Manage skills (list, install, remove, audit)
    Skill {
        #[command(subcommand)]
        action: SkillAction,
    },
}

#[derive(Subcommand)]
enum ConfigAction {
    /// Validate config.toml and show all semantic errors
    Check {
        /// Path to config file (default: global --config)
        #[arg(short, long)]
        file: Option<String>,
    },
    /// Show the current config schema version
    Version,
}

#[derive(Subcommand)]
enum SkillAction {
    /// List installed skills
    List,
    /// Install a skill from URL or clawhub:<name>
    Install { source: String },
    /// Remove an installed skill
    Remove { name: String },
    /// Run security audit on a skill
    Audit { name: String },
}

fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();

    let cli = Cli::parse();

    // Single-threaded pre-runtime env initialization (safe for `set_var`).
    if matches!(cli.command, Commands::Run | Commands::Chat { .. }) {
        pre_runtime_env_init(&cli.config);
    }

    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(async_dispatch(cli))
}

#[allow(unsafe_code)]
fn pre_runtime_env_init(config_path: &str) {
    if let Ok(cfg) = config::schema::Config::load_from_file(config_path)
        && let Some(ws) = &cfg.security.workspace
    {
        // SAFETY: Called before the Tokio runtime spawns any worker threads.
        unsafe { std::env::set_var("ADACLAW_WORKSPACE", ws) }
    }
}

async fn async_dispatch(cli: Cli) -> anyhow::Result<()> {
    match &cli.command {
        Commands::Run => {
            daemon::run::start_daemon_with_config(&cli.config).await?;
        }

        Commands::Chat { provider, model } => {
            run_chat(&cli.config, provider.as_deref(), model.as_deref()).await?;
        }

        Commands::Models { provider } => {
            cmd_models(&cli.config, provider.as_deref()).await?;
        }

        Commands::Config { action } => match action {
            ConfigAction::Check { file } => {
                let target = file.as_deref().unwrap_or(&cli.config);
                cmd_config_check(target);
            }
            ConfigAction::Version => {
                println!(
                    "AdaClaw config schema version: {} (current)",
                    config::migration::CURRENT_VERSION
                );
            }
        },

        Commands::Stop {
            level,
            domain,
            reason,
            clear,
            otp,
            shutdown,
        } => {
            cmd_stop(
                &cli.config,
                level,
                domain,
                reason.as_deref(),
                *clear,
                otp.as_deref(),
                *shutdown,
            )
            .await;
        }

        Commands::Status => {
            cmd_status(&cli.config).await;
        }

        Commands::Doctor => {
            cli::doctor::run_doctor().await;
        }

        Commands::Onboard => {
            cli::onboard::run_onboard().await;
        }

        Commands::Skill { action } => match action {
            SkillAction::List => cli::skill::cmd_list(),
            SkillAction::Install { source } => {
                if let Err(e) = cli::skill::cmd_install(source).await {
                    eprintln!("Error: {}", e);
                    std::process::exit(1);
                }
            }
            SkillAction::Remove { name } => {
                if let Err(e) = cli::skill::cmd_remove(name) {
                    eprintln!("Error: {}", e);
                    std::process::exit(1);
                }
            }
            SkillAction::Audit { name } => {
                if let Err(e) = cli::skill::cmd_audit(name) {
                    eprintln!("Error: {}", e);
                    std::process::exit(1);
                }
            }
        },
    }
    Ok(())
}

/// Deterministic provider lookup from config (sorted keys instead of HashMap random order).
fn select_provider(
    cfg: &config::Config,
    explicit: Option<&str>,
) -> (String, config::schema::ProviderConfig) {
    if let Some(name) = explicit {
        return (
            name.to_string(),
            cfg.providers.get(name).cloned().unwrap_or_default(),
        );
    }
    let mut keys: Vec<&String> = cfg.providers.keys().collect();
    keys.sort();
    if let Some(first) = keys.first() {
        ((*first).clone(), cfg.providers[*first].clone())
    } else {
        ("openai".to_string(), Default::default())
    }
}

/// Normalize `0.0.0.0:PORT` or `[::]:PORT` to loopback so local CLI HTTP calls work on Windows.
fn client_connect_addr(bind: &str) -> String {
    if let Some(rest) = bind.strip_prefix("0.0.0.0:") {
        format!("127.0.0.1:{}", rest)
    } else if let Some(rest) = bind.strip_prefix("[::]:") {
        format!("127.0.0.1:{}", rest)
    } else {
        bind.to_string()
    }
}

async fn cmd_models(config_path: &str, provider_name: Option<&str>) -> anyhow::Result<()> {
    let cfg =
        config::Config::load_from_file(config_path).unwrap_or_else(|_| config::Config::load());
    let (pname, pcfg) = select_provider(&cfg, provider_name);

    let opts = adaclaw_providers::registry::ProviderOptions {
        max_tokens: pcfg.max_tokens,
        timeout_secs: (pcfg.timeout_secs > 0).then_some(pcfg.timeout_secs),
    };
    let provider = adaclaw_providers::router::create_provider_with_options(
        &pname,
        pcfg.api_key.as_deref(),
        pcfg.base_url.as_deref(),
        &opts,
    )?;

    println!("Querying models from provider '{}'…", pname);
    match provider.list_models().await {
        Ok(Some(models)) => {
            println!("{} model(s) available from '{}':", models.len(), pname);
            for m in models {
                println!("  {}", m);
            }
        }
        Ok(None) => {
            println!(
                "Provider '{}' does not expose a model list. Any configured model name is forwarded as-is.",
                pname
            );
        }
        Err(e) => {
            eprintln!("Failed to list models from '{}': {}", pname, e);
            std::process::exit(1);
        }
    }
    Ok(())
}

/// Interactive streaming CLI chat reusing `AgentInstance` (full IDENTITY.md,
/// progressive skills, memory backend, SessionStore, ReliabilityChain, and async stdin).
async fn run_chat(
    config_path: &str,
    provider_name: Option<&str>,
    model_override: Option<&str>,
) -> anyhow::Result<()> {
    use adaclaw_core::memory::Memory;
    use adaclaw_core::provider::RequestOptions;
    use adaclaw_core::tool::ToolContext;
    use adaclaw_memory::factory::{MemoryFactoryConfig, create_memory, create_memory_with_config};
    use adaclaw_providers::reliable::{FallbackEntry, ReliabilityChain};
    use adaclaw_security::approval::{ApprovalManager, AutonomyLevel};
    use adaclaw_security::context::SecurityContext;
    use adaclaw_security::estop::EstopController;
    use adaclaw_security::ratelimit::RateLimiter;
    use std::io::Write;
    use std::sync::Arc;
    use tokio::io::{AsyncBufReadExt, BufReader};

    let cfg =
        config::Config::load_from_file(config_path).unwrap_or_else(|_| config::Config::load());
    let (pname, pcfg) = select_provider(&cfg, provider_name);

    let opts = adaclaw_providers::registry::ProviderOptions {
        max_tokens: pcfg.max_tokens,
        timeout_secs: (pcfg.timeout_secs > 0).then_some(pcfg.timeout_secs),
    };
    let raw_provider = adaclaw_providers::router::create_provider_with_options(
        &pname,
        pcfg.api_key.as_deref(),
        pcfg.base_url.as_deref(),
        &opts,
    )?;
    let provider: Arc<dyn adaclaw_core::provider::Provider> = Arc::new(
        ReliabilityChain::from_entries(vec![FallbackEntry::new(Arc::from(raw_provider), None)]),
    );

    let mut agent_cfg = cfg.agents.get("assistant").cloned().unwrap_or_default();
    if let Some(m) = model_override {
        agent_cfg.model = m.to_string();
    } else if let Some(ref dm) = pcfg.default_model
        && !cfg.agents.contains_key("assistant")
    {
        agent_cfg.model = dm.clone();
    }

    let mem_cfg = MemoryFactoryConfig {
        backend: &cfg.memory.backend,
        path: &cfg.memory.path,
        embedding_provider: &cfg.memory.embedding_provider,
        embed_api_key: cfg.memory.embed_api_key.as_deref(),
        embed_base_url: cfg.memory.embed_base_url.as_deref(),
    };
    let memory: Arc<dyn Memory> = match create_memory_with_config(&mem_cfg) {
        Ok(m) => Arc::from(m),
        Err(_) => Arc::from(create_memory("none", "").expect("none memory")),
    };

    let autonomy = cfg
        .security
        .autonomy_level
        .parse::<AutonomyLevel>()
        .unwrap_or(AutonomyLevel::Supervised);
    let security = Arc::new(SecurityContext::new(
        Arc::new(
            ApprovalManager::new(autonomy, true)
                .with_auto_approve(cfg.security.auto_approve.clone())
                .with_always_ask(cfg.security.always_ask.clone()),
        ),
        Arc::new(EstopController::new_in_memory()),
        Arc::new(RateLimiter::default()),
        None,
        None,
        Vec::new(),
    ));

    let instance =
        agents::instance::AgentInstance::new("assistant", &agent_cfg, Arc::clone(&provider))?
            .with_memory(Arc::clone(&memory))
            .with_security(Arc::clone(&security));

    let tools = instance.build_tools();
    let system_prompt = instance.build_system_prompt(&tools);
    let engine = agents::engine::AgentEngine::new()
        .with_memory(memory, "cli-chat")
        .with_security(security);

    println!(
        "AdaClaw Chat — provider: {}, model: {} (streaming enabled)",
        pname, agent_cfg.model
    );
    println!("Type your message and press Enter. Ctrl-C or Ctrl-D to exit.\n");

    let mut stdin = BufReader::new(tokio::io::stdin()).lines();
    loop {
        print!("> ");
        std::io::stdout().flush()?;

        let Some(line) = stdin.next_line().await? else {
            break;
        };
        let input = line.trim();
        if input.is_empty() {
            continue;
        }

        let (tx, mut rx) = tokio::sync::mpsc::channel(64);
        let printer = tokio::spawn(async move {
            let mut printed_any = false;
            while let Some(ev) = rx.recv().await {
                if let agents::engine::AgentStreamEvent::TextDelta(delta) = ev {
                    print!("{}", delta);
                    let _ = std::io::stdout().flush();
                    printed_any = true;
                }
            }
            printed_any
        });

        let turn_opts = agents::engine::TurnOptions {
            system: Some(system_prompt.as_str()),
            max_iterations: Some(agent_cfg.max_iterations),
            images: &[],
            deltas: Some(&tx),
            tool_context: ToolContext {
                channel: "cli".to_string(),
                session_id: "cli-chat".to_string(),
                agent_id: "assistant".to_string(),
                sender_id: "local".to_string(),
                ..Default::default()
            },
            request_options: RequestOptions {
                enable_prompt_cache: true,
                ..Default::default()
            },
        };

        println!();
        let res = engine
            .run_turn(
                provider.as_ref(),
                &tools,
                input,
                &agent_cfg.model,
                agent_cfg.temperature,
                turn_opts,
            )
            .await;
        drop(tx);
        let printed_stream = printer.await.unwrap_or(false);

        match res {
            Ok(out) => {
                if !printed_stream && !out.content.is_empty() {
                    println!("{}", out.content);
                } else {
                    println!();
                }
                println!();
            }
            Err(e) => {
                eprintln!("\nError: {}\n", e);
            }
        }
    }

    println!("Goodbye.");
    Ok(())
}

async fn cmd_stop(
    config_path: &str,
    level: &str,
    domains: &[String],
    reason: Option<&str>,
    clear: bool,
    otp: Option<&str>,
    shutdown: bool,
) {
    let cfg =
        config::Config::load_from_file(config_path).unwrap_or_else(|_| config::Config::load());
    let addr = client_connect_addr(&cfg.gateway.bind);

    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(5))
        .build()
        .unwrap_or_default();

    let url = format!("http://{}/v1/stop", addr);
    let payload = serde_json::json!({
        "level": level,
        "domains": domains,
        "reason": reason,
        "clear": clear,
        "otp": otp,
        "shutdown": shutdown,
    });

    let mut req = client.post(&url).json(&payload);
    if let Some(token) = &cfg.gateway.bearer_token {
        req = req.header("Authorization", format!("Bearer {}", token));
    }

    match req.send().await {
        Ok(resp) => {
            let status = resp.status();
            let text = resp.text().await.unwrap_or_default();
            if status.is_success() {
                if clear {
                    println!("✅ Emergency stop cleared: {}", text);
                } else {
                    println!("✅ Stop signal applied: {}", text);
                }
            } else {
                eprintln!("⚠️  Gateway responded with HTTP {}: {}", status, text);
            }
        }
        Err(e) if e.is_connect() || e.is_timeout() => {
            println!(
                "ℹ️  Daemon not running (could not connect to http://{}).",
                addr
            );
        }
        Err(e) => {
            eprintln!("Error sending stop signal: {}", e);
        }
    }
}

async fn cmd_status(config_path: &str) {
    let cfg =
        config::Config::load_from_file(config_path).unwrap_or_else(|_| config::Config::load());
    let addr = client_connect_addr(&cfg.gateway.bind);

    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(5))
        .build()
        .unwrap_or_default();

    let url = format!("http://{}/v1/status", addr);
    let mut req = client.get(&url);
    if let Some(token) = &cfg.gateway.bearer_token {
        req = req.header("Authorization", format!("Bearer {}", token));
    }

    match req.send().await {
        Ok(resp) => {
            if resp.status().is_success() {
                let body = resp.text().await.unwrap_or_default();
                println!("✅ Daemon is running (http://{})\n{}", addr, body);
            } else {
                eprintln!(
                    "⚠️  Gateway responded with HTTP {}: {}",
                    resp.status(),
                    resp.text().await.unwrap_or_default()
                );
            }
        }
        Err(e) if e.is_connect() || e.is_timeout() => {
            println!(
                "ℹ️  Daemon not running (could not connect to http://{}).",
                addr
            );
            println!("   Run `adaclaw run` to start the daemon.");
        }
        Err(e) => {
            eprintln!("Error querying status: {}", e);
        }
    }
}

fn cmd_config_check(file: &str) {
    match config::schema::Config::load_from_file(file) {
        Ok(cfg) => {
            let errors = cfg.validate();
            if errors.is_empty() {
                println!("✅ Configuration '{}' is valid.", file);
            } else {
                eprintln!("❌ {} validation error(s) in '{}':", errors.len(), file);
                for err in &errors {
                    eprintln!("  • {}: {}", err.field, err.message);
                }
                std::process::exit(1);
            }
        }
        Err(e) => {
            eprintln!("❌ Failed to load '{}': {}", file, e);
            std::process::exit(1);
        }
    }
}
