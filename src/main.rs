fn print_help() {
    println!(
        r#"silian {ver} — Full-stack AI-Native Companion Platform

USAGE:
  silian <COMMAND> [OPTIONS]
  silian --help | -h | help
  silian --version | -V

COMMANDS:
  serve   Start Silian server (Admin WebUI, optional WebChat, optional OneBot v11)
            silian serve [--config <path>] [--providers <path>] [--data-dir <dir>] [--webchat [addr]]
  chat    Start standalone local browser WebChat (127.0.0.1:8173)
            silian chat [--data-dir <dir>] [--providers <path>]
  world   World maintenance commands
            silian world import <bundle.json>
            silian world tick [--at <epoch_ms>]
  memory  Memory inspection, sealing, recovery, and reindexing
            silian memory status
            silian memory import <file>
            silian memory seal [tail]
            silian memory restore <backup> <authority> <seal>
            silian memory reindex [--data-dir <dir>] [--providers <path>] [--fts-only] [--reset]
  backup  WAL-safe SQLite snapshot and offline integrity verification
            silian backup snapshot --out <dir> [--data-dir <dir>] [--config-dir <dir>] [--include-secrets]
            silian backup verify --snapshot <dir>
  migrate Auditable data migration pipeline
            silian migrate inspect --source <p> --profile <p> --out <p>
            silian migrate apply --bundle <p> --trust <p> --work <p>
            silian migrate verify --work <p> --expect <p> --out <p>
            silian migrate activate --candidate <p> --approval <p>
            silian migrate compare --candidate <p> --baseline <p> --suite <p> --out <p> --providers <p>
            silian migrate export-delta --candidate <p> --since-seq <n> --out <p>

KEY ENVIRONMENT VARIABLES (for zero-config `silian serve`):
  SILIAN_DATA_DIR                 Data directory (default: .silian)
  SILIAN_ADMIN_TOKEN              Admin WebUI secret (>= 16 bytes; required without --config)
  SILIAN_ADMIN_TOKEN_ENV          Alternative env var name holding the admin token
  SILIAN_ADMIN_BIND               Admin WebUI listen address (default: 127.0.0.1:8174)
  SILIAN_ADMIN_ALLOW_NON_LOOPBACK Allow non-loopback bind for Admin/WebChat (default: false)
  SILIAN_WEBCHAT_BIND             Enable embedded WebChat on `silian serve` (e.g. 127.0.0.1:8173)
  SILIAN_PERSONA_DIR              Persona dir (auto-resolves persona_origin.toml, optional worldbook.toml & life_profile.toml)
  SILIAN_PERSONA_ORIGIN           Explicit persona_origin.toml path (overrides SILIAN_PERSONA_DIR)
  SILIAN_PERSONA_WORLDBOOK        Explicit worldbook.toml path (overrides SILIAN_PERSONA_DIR)
  SILIAN_WORLD_DIR                World dir (auto-resolves world_map.toml)
  SILIAN_WORLD_MAP                Explicit world_map.toml path (overrides SILIAN_WORLD_DIR)
  SILIAN_LIFE_PROFILE             Explicit life_profile.toml path (overrides SILIAN_PERSONA_DIR)
  SILIAN_ONEBOT_LISTEN            Enable OneBot v11 Reverse WS (default: 127.0.0.1:6199 when OneBot vars set)
  SILIAN_ONEBOT_SELF_ID           OneBot bot self ID (positive integer)
  SILIAN_ONEBOT_TOKEN             OneBot shared bearer token (or SILIAN_ONEBOT_TOKEN_ENV)
  SILIAN_LOG_DIR / SILIAN_LOG_LEVEL  Optional log directory and level (trace|debug|info|warn|error)

QUICKSTART:
  ./scripts/quickstart.sh
  # Or manually:
  export SILIAN_ADMIN_TOKEN="$(openssl rand -hex 24)"
  export SILIAN_PERSONA_DIR="personas/example"
  export SILIAN_WORLD_DIR="worlds/example"
  silian serve --webchat"#,
        ver = env!("CARGO_PKG_VERSION")
    );
}

fn env_flag_true(key: &str) -> bool {
    std::env::var(key)
        .ok()
        .map(|v| {
            matches!(
                v.trim().to_ascii_lowercase().as_str(),
                "1" | "true" | "yes" | "on"
            )
        })
        .unwrap_or(false)
}

fn resolve_webchat_bind(
    webchat_flag: bool,
    cli_addr: Option<&str>,
    env_addr: Option<&str>,
    allow_non_loopback: bool,
) -> Result<Option<std::net::SocketAddr>, String> {
    let raw = if let Some(addr) = cli_addr {
        Some(addr.trim())
    } else if let Some(addr) = env_addr.map(str::trim).filter(|s| !s.is_empty()) {
        Some(addr)
    } else if webchat_flag {
        Some("127.0.0.1:8173")
    } else {
        None
    };
    let Some(raw_addr) = raw else {
        return Ok(None);
    };
    let parsed: std::net::SocketAddr = raw_addr
        .parse()
        .map_err(|e| format!("invalid webchat bind address {raw_addr:?}: {e}"))?;
    if !allow_non_loopback && !parsed.ip().is_loopback() {
        return Err(format!(
            "webchat bind address must be a loopback address (127.0.0.1 or ::1) unless SILIAN_ADMIN_ALLOW_NON_LOOPBACK=true, got {}",
            parsed.ip()
        ));
    }
    Ok(Some(parsed))
}

fn main() -> std::process::ExitCode {
    match run() {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("error: {err}");
            std::process::ExitCode::FAILURE
        }
    }
}

fn run() -> Result<(), Box<dyn std::error::Error>> {
    let args = std::env::args().skip(1).collect::<Vec<_>>();
    if matches!(
        args.first().map(String::as_str),
        Some("--help" | "-h" | "help")
    ) {
        print_help();
        return Ok(());
    }
    if matches!(args.first().map(String::as_str), Some("--version" | "-V")) {
        println!("silian {}", env!("CARGO_PKG_VERSION"));
        return Ok(());
    }
    let dir = std::path::PathBuf::from(
        std::env::var_os("SILIAN_DATA_DIR").unwrap_or_else(|| ".silian".into()),
    );
    if let [world, import, file] = args.as_slice()
        && world == "world"
        && import == "import"
    {
        println!(
            "{}",
            silian_runtime::import_world(&dir, std::path::Path::new(file))?
        );
        return Ok(());
    }
    if let [world, tick] = args.as_slice()
        && world == "world"
        && tick == "tick"
    {
        println!("{}", silian_runtime::tick_world(&dir, None)?);
        return Ok(());
    }
    if let [world, tick, flag, at] = args.as_slice()
        && world == "world"
        && tick == "tick"
        && flag == "--at"
    {
        let ts: i64 = at.parse()?;
        println!("{}", silian_runtime::tick_world(&dir, Some(ts))?);
        return Ok(());
    }
    if let [memory, import, file] = args.as_slice()
        && memory == "memory"
        && import == "import"
    {
        println!(
            "{}",
            silian_runtime::import_memory(&dir, std::path::Path::new(file))?
        );
        return Ok(());
    }
    if let [memory, seal] = args.as_slice()
        && memory == "memory"
        && seal == "seal"
    {
        println!("{}", silian_runtime::seal_memory(&dir, None)?);
        return Ok(());
    }
    if let [memory, seal, tail] = args.as_slice()
        && memory == "memory"
        && seal == "seal"
    {
        println!(
            "{}",
            silian_runtime::seal_memory(&dir, Some(std::path::Path::new(tail)))?
        );
        return Ok(());
    }
    if let [memory, restore, backup, authority, seal] = args.as_slice()
        && memory == "memory"
        && restore == "restore"
    {
        return silian_runtime::restore_memory(
            &dir,
            std::path::Path::new(backup),
            std::path::Path::new(authority),
            std::path::Path::new(seal),
        );
    }
    if matches!(
        (
            args.first().map(String::as_str),
            args.get(1).map(String::as_str)
        ),
        (Some("backup"), Some("snapshot"))
    ) {
        let mut data_dir = dir.clone();
        let mut out_dir: Option<std::path::PathBuf> = None;
        let mut config_dir: Option<std::path::PathBuf> = None;
        let mut include_secrets = false;
        let mut i = 2usize;
        while let Some(flag) = args.get(i).map(String::as_str) {
            match flag {
                "--data-dir" => {
                    let Some(v) = args.get(i + 1) else {
                        return Err("missing value for --data-dir".into());
                    };
                    data_dir = std::path::PathBuf::from(v);
                    i += 2;
                }
                "--out" => {
                    let Some(v) = args.get(i + 1) else {
                        return Err("missing value for --out".into());
                    };
                    out_dir = Some(std::path::PathBuf::from(v));
                    i += 2;
                }
                "--config-dir" => {
                    let Some(v) = args.get(i + 1) else {
                        return Err("missing value for --config-dir".into());
                    };
                    config_dir = Some(std::path::PathBuf::from(v));
                    i += 2;
                }
                "--include-secrets" => {
                    include_secrets = true;
                    i += 1;
                }
                other => {
                    return Err(
                        format!("unknown flag for `silian backup snapshot`: {other}").into(),
                    );
                }
            }
        }
        let out = out_dir.ok_or("`silian backup snapshot` requires --out <dir>")?;
        println!(
            "{}",
            silian_runtime::backup_snapshot(
                &data_dir,
                &out,
                config_dir.as_deref(),
                include_secrets
            )?
        );
        return Ok(());
    }
    if matches!(
        (
            args.first().map(String::as_str),
            args.get(1).map(String::as_str)
        ),
        (Some("backup"), Some("verify"))
    ) {
        let mut snapshot_dir: Option<std::path::PathBuf> = None;
        let mut i = 2usize;
        while let Some(flag) = args.get(i).map(String::as_str) {
            match flag {
                "--snapshot" => {
                    let Some(v) = args.get(i + 1) else {
                        return Err("missing value for --snapshot".into());
                    };
                    snapshot_dir = Some(std::path::PathBuf::from(v));
                    i += 2;
                }
                other => {
                    return Err(format!("unknown flag for `silian backup verify`: {other}").into());
                }
            }
        }
        let snap = snapshot_dir.ok_or("`silian backup verify` requires --snapshot <dir>")?;
        println!("{}", silian_runtime::backup_verify(&snap)?);
        return Ok(());
    }
    if let [memory, sub] = args.as_slice()
        && memory == "memory"
        && sub == "status"
    {
        println!("{}", silian_runtime::memory_status(&dir)?);
        return Ok(());
    }
    if matches!(
        (
            args.first().map(String::as_str),
            args.get(1).map(String::as_str)
        ),
        (Some("memory"), Some("reindex"))
    ) {
        let mut data_dir = dir.clone();
        let mut providers: Option<std::path::PathBuf> = None;
        let mut fts_only = false;
        let mut reset = false;
        let mut i = 2usize;
        while let Some(flag) = args.get(i).map(String::as_str) {
            match flag {
                "--data-dir" => {
                    let Some(d) = args.get(i + 1) else {
                        return Err("missing value for --data-dir".into());
                    };
                    data_dir = std::path::PathBuf::from(d);
                    i += 2;
                }
                "--providers" => {
                    let Some(p) = args.get(i + 1) else {
                        return Err("missing value for --providers".into());
                    };
                    providers = Some(std::path::PathBuf::from(p));
                    i += 2;
                }
                "--fts-only" => {
                    fts_only = true;
                    i += 1;
                }
                "--reset" => {
                    reset = true;
                    i += 1;
                }
                other => {
                    return Err(format!("unknown flag for `silian memory reindex`: {other}").into());
                }
            }
        }
        let count =
            silian_runtime::reindex_memory_ex(&data_dir, providers.as_deref(), fts_only, reset)?;
        println!("indexed={count}");
        return Ok(());
    }
    if let [mig, sub, f1, v1, f2, v2, f3, v3] = args.as_slice()
        && mig == "migrate"
        && sub == "inspect"
        && f1 == "--source"
        && f2 == "--profile"
        && f3 == "--out"
    {
        println!(
            "{}",
            silian_runtime::migrate_inspect(
                std::path::Path::new(v1),
                std::path::Path::new(v2),
                std::path::Path::new(v3),
            )?
        );
        return Ok(());
    }
    if let [mig, sub, f1, v1, f2, v2, f3, v3] = args.as_slice()
        && mig == "migrate"
        && sub == "apply"
        && f1 == "--bundle"
        && f2 == "--trust"
        && f3 == "--work"
    {
        println!(
            "{}",
            silian_runtime::migrate_apply(
                std::path::Path::new(v1),
                std::path::Path::new(v2),
                std::path::Path::new(v3),
            )?
        );
        return Ok(());
    }
    if let [mig, sub, f1, v1, f2, v2, f3, v3] = args.as_slice()
        && mig == "migrate"
        && sub == "verify"
        && f1 == "--work"
        && f2 == "--expect"
        && f3 == "--out"
    {
        println!(
            "{}",
            silian_runtime::migrate_verify(
                std::path::Path::new(v1),
                std::path::Path::new(v2),
                std::path::Path::new(v3),
            )?
        );
        return Ok(());
    }
    if let [mig, sub, f1, v1, f2, v2] = args.as_slice()
        && mig == "migrate"
        && sub == "activate"
        && f1 == "--candidate"
        && f2 == "--approval"
    {
        println!(
            "{}",
            silian_runtime::migrate_activate(std::path::Path::new(v1), std::path::Path::new(v2),)?
        );
        return Ok(());
    }
    if let [mig, sub, f1, v1, f2, v2, f3, v3, f4, v4, f5, v5] = args.as_slice()
        && mig == "migrate"
        && sub == "compare"
        && f1 == "--candidate"
        && f2 == "--baseline"
        && f3 == "--suite"
        && f4 == "--out"
        && f5 == "--providers"
    {
        println!(
            "{}",
            silian_runtime::migrate_compare(
                std::path::Path::new(v1),
                std::path::Path::new(v2),
                std::path::Path::new(v3),
                std::path::Path::new(v4),
                std::path::Path::new(v5),
            )?
        );
        return Ok(());
    }
    if matches!(
        (
            args.first().map(String::as_str),
            args.get(1).map(String::as_str)
        ),
        (Some("migrate"), Some("compare"))
    ) {
        return Err(
            "missing required --providers <path> for `silian migrate compare`: configure five orthogonal role providers (format = 2)"
                .into(),
        );
    }
    if let [mig, sub, f1, v1, f2, v2, f3, v3] = args.as_slice()
        && mig == "migrate"
        && sub == "export-delta"
        && f1 == "--candidate"
        && f2 == "--since-seq"
        && f3 == "--out"
    {
        let seq: i64 = v2.parse()?;
        println!(
            "{}",
            silian_runtime::migrate_export_delta(
                std::path::Path::new(v1),
                seq,
                std::path::Path::new(v3),
            )?
        );
        return Ok(());
    }
    if args.first().map(String::as_str) == Some("serve") {
        let mut config_path: Option<std::path::PathBuf> = None;
        let mut providers_path: Option<std::path::PathBuf> = None;
        let mut data_dir = dir.clone();
        let mut webchat_flag = false;
        let mut webchat_cli_addr: Option<String> = None;
        let mut i = 1usize;
        while let Some(flag) = args.get(i).map(String::as_str) {
            match flag {
                "--help" | "-h" => {
                    print_help();
                    return Ok(());
                }
                "--config" => {
                    let Some(v) = args.get(i + 1) else {
                        return Err("missing value for --config".into());
                    };
                    config_path = Some(std::path::PathBuf::from(v));
                    i += 2;
                }
                "--providers" => {
                    let Some(v) = args.get(i + 1) else {
                        return Err("missing value for --providers".into());
                    };
                    providers_path = Some(std::path::PathBuf::from(v));
                    i += 2;
                }
                "--data-dir" => {
                    let Some(v) = args.get(i + 1) else {
                        return Err("missing value for --data-dir".into());
                    };
                    data_dir = std::path::PathBuf::from(v);
                    i += 2;
                }
                "--webchat" => {
                    webchat_flag = true;
                    if let Some(next) = args.get(i + 1)
                        && !next.starts_with('-')
                    {
                        webchat_cli_addr = Some(next.clone());
                        i += 2;
                    } else {
                        i += 1;
                    }
                }
                other if other.starts_with("--webchat=") => {
                    let Some(val) = other.strip_prefix("--webchat=") else {
                        return Err("missing value for --webchat=".into());
                    };
                    if val.trim().is_empty() {
                        return Err("empty value for --webchat=".into());
                    }
                    webchat_flag = true;
                    webchat_cli_addr = Some(val.to_owned());
                    i += 1;
                }
                other => {
                    return Err(format!(
                        "unknown flag for `silian serve`: {other} (usage: silian serve [--config <path>] [--providers <path>] [--data-dir <dir>] [--webchat [addr]])"
                    )
                    .into());
                }
            }
        }

        let (onebot_cfg, admin_cfg, logging_cfg, mem_cfg, env_persona, env_world_life) =
            if let Some(ref cfg_path) = config_path {
                let cfg = silian_channel_onebot::ServeConfig::load_and_validate(cfg_path)
                    .map_err(|e| format!("invalid serve config: {e}"))?;
                if cfg.provider.is_some() {
                    return Err(
                        "legacy onebot.provider in serve config is removed; configure providers via Admin WebUI or pass --providers <path> for one-time import"
                            .into(),
                    );
                }
                let admin = cfg.admin.clone();
                let logging = cfg.logging.clone();
                let mem = cfg.memory.to_infra_config();
                (Some(cfg), admin, logging, mem, None, None)
            } else {
                let env_cfg = silian_channel_onebot::ServeConfig::from_env_minimal()
                    .map_err(|e| format!("invalid zero-config env bootstrap: {e}"))?;
                let persona_paths = env_cfg.persona.as_ref().map(|p| {
                    (
                        p.origin_path.as_deref().map(std::path::PathBuf::from),
                        p.worldbook_path.as_deref().map(std::path::PathBuf::from),
                    )
                });
                let env_wl = if env_cfg.world_life.world_map_path.is_some()
                    || env_cfg.world_life.life_profile_path.is_some()
                {
                    Some(env_cfg.world_life)
                } else {
                    None
                };
                let mem = env_cfg.memory.to_infra_config();
                (
                    env_cfg.onebot,
                    Some(env_cfg.admin),
                    env_cfg.logging,
                    mem,
                    persona_paths,
                    env_wl,
                )
            };

        let allow_non_loopback = admin_cfg.as_ref().is_some_and(|a| a.allow_non_loopback)
            || env_flag_true("SILIAN_ADMIN_ALLOW_NON_LOOPBACK");
        let webchat_env = std::env::var("SILIAN_WEBCHAT_BIND").ok();
        let webchat_listen = resolve_webchat_bind(
            webchat_flag,
            webchat_cli_addr.as_deref(),
            webchat_env.as_deref(),
            allow_non_loopback,
        )
        .map_err(|e| format!("invalid webchat config: {e}"))?;

        silian_runtime::logging::init_logging(&silian_runtime::logging::LoggingInitConfig {
            dir: logging_cfg.dir.clone(),
            level: logging_cfg.level.clone(),
            max_file_bytes: logging_cfg.max_file_bytes,
            max_files: logging_cfg.max_files,
            wire_debug: logging_cfg.wire_debug,
        })?;

        let serve_opts = onebot_cfg.as_ref().map(|cfg| silian_runtime::ServeOptions {
            route: cfg.route.clone(),
            owner_ids: cfg.owner_ids.clone(),
            private_chat_enabled: cfg.private_chat_enabled,
            private_peers: cfg.private_peers.clone(),
            enabled_groups: cfg.enabled_groups.clone(),
            group_require_mention: cfg.group_require_mention,
            group_cooldown_ms: cfg.group_cooldown_ms,
            batching: cfg.batching,
            persona_origin_path: cfg
                .persona
                .as_ref()
                .and_then(|p| p.origin_path.as_deref())
                .map(std::path::PathBuf::from),
            persona_worldbook_path: cfg
                .persona
                .as_ref()
                .and_then(|p| p.worldbook_path.as_deref())
                .map(std::path::PathBuf::from),
            auto_embed: cfg.memory.auto_embed,
            auto_embed_interval_ms: cfg.memory.auto_embed_interval_ms,
            auto_summarize_rounds: cfg.memory.auto_summarize_rounds,
            hybrid_prefilter_k: cfg.memory.hybrid_prefilter_k,
            log_dir: cfg.logging.dir.clone(),
            segmented_reply: cfg.segmented_reply.clone(),
            global_social: cfg.global_social.clone(),
            tools: cfg.tools.clone(),
            vision: cfg.vision.clone(),
            world_life: cfg.world_life.clone(),
            proactive_companion: cfg.proactive_companion.clone(),
            outbound_media: cfg.outbound_media.clone(),
            channel_admin: cfg.channel_admin.clone(),
            social_feed: cfg.social_feed.clone(),
            plugins: cfg.plugins.clone(),
            group_gate: cfg.group_gate.clone(),
            knowledge: cfg.knowledge.clone(),
        });

        let runtime = std::sync::Arc::new(silian_runtime::Runtime::open_serve_v19_with_world_life(
            &data_dir,
            providers_path.as_deref(),
            serve_opts,
            mem_cfg,
            logging_cfg.dir.clone(),
            env_persona,
            env_world_life,
        )?);
        let locked_onebot_meta = onebot_cfg
            .as_ref()
            .map(|cfg| silian_runtime::LockedOneBotMeta {
                instance: cfg.route.instance.clone(),
                listen: cfg.listen.to_string(),
                path: cfg.path.clone(),
                self_id: cfg.route.self_id.clone(),
                token_env: "SILIAN_ONEBOT_TOKEN".into(),
                owner_ids: cfg.owner_ids.clone(),
                client_role: cfg.client_role.clone(),
                action_timeout_ms: cfg.action_timeout_ms,
                max_pending_frames: cfg.max_pending_frames,
                max_frame_bytes: cfg.max_frame_bytes,
            });
        let locked_logging_meta = silian_runtime::LockedLoggingMeta {
            dir: logging_cfg
                .dir
                .as_ref()
                .map(|p| p.to_string_lossy().into_owned()),
            max_file_bytes: logging_cfg.max_file_bytes,
            max_files: logging_cfg.max_files,
        };
        runtime.set_runtime_settings_locked_meta(locked_onebot_meta, Some(locked_logging_meta));
        let onebot_path = onebot_cfg
            .as_ref()
            .map(|cfg| cfg.path.clone())
            .unwrap_or_default();
        let rt = tokio::runtime::Runtime::new()?;
        rt.block_on(async move {
            let onebot_handle = if let Some(cfg) = onebot_cfg {
                let path = cfg.path.clone();
                let instance = cfg.route.instance.clone();
                let self_id = cfg.route.self_id.clone();
                let h = silian_channel_onebot::start(cfg, runtime.clone()).await?;
                runtime.attach_channel_control(h.control.clone());
                let desc = silian_channel_api::ChannelAdapter::descriptor(h.adapter.as_ref());
                println!(
                    "ws://{}{}  channel={} instance={} self_id={} dir={}",
                    h.local_addr,
                    path,
                    desc.id,
                    instance,
                    self_id,
                    data_dir.display()
                );
                Some(h)
            } else {
                None
            };

            let admin_handle = if let Some(ac) = admin_cfg
                && ac.enabled
            {
                let h = silian_admin::start_with_options(
                    silian_admin::AdminServerConfig {
                        listen: ac.listen,
                        token: ac.token,
                    },
                    ac.allow_non_loopback,
                    runtime.clone(),
                )
                .await?;
                let health = runtime.hub().snapshot().health.clone();
                println!(
                    "admin http://{}  dir={} ready_for_chat={}",
                    h.local_addr,
                    data_dir.display(),
                    health.ready_for_chat
                );
                Some(h)
            } else {
                None
            };

            let webchat_handle = if let Some(wc_addr) = webchat_listen {
                let h = silian_channel_webchat::start(runtime.clone(), wc_addr).await?;
                println!("webchat http://{}  dir={}", h.local_addr, data_dir.display());
                Some(h)
            } else {
                None
            };

            let health = runtime.hub().snapshot().health.clone();
            println!();
            println!(
                "Silian v{} ready (dir={})",
                env!("CARGO_PKG_VERSION"),
                data_dir.display()
            );
            if let Some(ref ah) = admin_handle {
                println!("  Admin WebUI: http://{}", ah.local_addr);
            }
            if let Some(ref wh) = webchat_handle {
                println!("  WebChat:     http://{}", wh.local_addr);
            }
            if let Some(ref oh) = onebot_handle {
                println!("  OneBot WS:   ws://{}{}", oh.local_addr, onebot_path);
            }
            println!("  Status:      ready_for_chat={}", health.ready_for_chat);
            if !health.ready_for_chat {
                println!(
                    "  Next step:   Open Admin WebUI -> Providers & Network to configure an LLM key (hot-reloads with zero restart)"
                );
            }
            let _ = std::io::Write::flush(&mut std::io::stdout());

            wait_for_terminate_signal().await;
            tracing::info!(
                "shutdown signal received; stopping admin, webchat, plugins, and OneBot services"
            );
            if let Some(ah) = admin_handle {
                ah.shutdown().await;
            }
            if let Some(wh) = webchat_handle {
                wh.shutdown().await;
            }
            runtime.plugin_manager().shutdown_all();
            if let Some(oh) = onebot_handle {
                oh.shutdown_graceful("server_shutdown").await;
            }
            Ok::<(), Box<dyn std::error::Error>>(())
        })?;
        return Ok(());
    }

    if args.first().map(String::as_str) == Some("chat") {
        let mut data_dir = dir.clone();
        let mut providers_path: Option<std::path::PathBuf> = None;
        let mut i = 1usize;
        while let Some(flag) = args.get(i).map(String::as_str) {
            match flag {
                "--help" | "-h" => {
                    print_help();
                    return Ok(());
                }
                "--data-dir" => {
                    let Some(d) = args.get(i + 1) else {
                        return Err("missing value for --data-dir".into());
                    };
                    data_dir = std::path::PathBuf::from(d);
                    i += 2;
                }
                "--providers" => {
                    let Some(p) = args.get(i + 1) else {
                        return Err("missing value for --providers".into());
                    };
                    providers_path = Some(std::path::PathBuf::from(p));
                    i += 2;
                }
                "--provider" => {
                    return Err(
                        "legacy `--provider NAME` and shared `providers.toml` are removed; configure providers via Admin WebUI (SQLite v19) or pass `silian chat --providers <path>` for one-time import"
                            .into(),
                    );
                }
                other => {
                    return Err(format!(
                        "unknown flag for `silian chat`: {other} (usage: silian chat [--data-dir <dir>] [--providers <path>])"
                    )
                    .into());
                }
            }
        }
        let runtime =
            silian_runtime::Runtime::open_local_v19(&data_dir, providers_path.as_deref())?;
        tokio::runtime::Runtime::new()?
            .block_on(silian_channel_webchat::serve(runtime, &data_dir))?;
        return Ok(());
    }

    Err(
        "usage: silian serve [--config <path>] [--providers <path>] [--data-dir <dir>] [--webchat [addr]] | silian chat [--data-dir <dir>] [--providers <path>] | silian --help"
            .into(),
    )
}

async fn wait_for_terminate_signal() {
    #[cfg(unix)]
    {
        let mut sigterm =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).ok();
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = async {
                if let Some(ref mut s) = sigterm {
                    s.recv().await;
                } else {
                    std::future::pending::<()>().await;
                }
            } => {}
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_webchat_bind_precedence_and_loopback_guard() {
        assert_eq!(
            resolve_webchat_bind(false, None, None, false).unwrap(),
            None
        );
        assert_eq!(
            resolve_webchat_bind(true, None, None, false)
                .unwrap()
                .map(|a| a.to_string()),
            Some("127.0.0.1:8173".into())
        );
        assert_eq!(
            resolve_webchat_bind(false, None, Some("127.0.0.1:18173"), false)
                .unwrap()
                .map(|a| a.to_string()),
            Some("127.0.0.1:18173".into())
        );
        assert_eq!(
            resolve_webchat_bind(
                true,
                Some("127.0.0.1:19173"),
                Some("127.0.0.1:18173"),
                false
            )
            .unwrap()
            .map(|a| a.to_string()),
            Some("127.0.0.1:19173".into())
        );
        // Reject non-loopback unless explicitly allowed.
        assert!(resolve_webchat_bind(true, Some("0.0.0.0:8173"), None, false).is_err());
        assert!(resolve_webchat_bind(false, None, Some("0.0.0.0:8173"), false).is_err());
        assert_eq!(
            resolve_webchat_bind(false, None, Some("0.0.0.0:8173"), true)
                .unwrap()
                .map(|a| a.to_string()),
            Some("0.0.0.0:8173".into())
        );
    }
}
