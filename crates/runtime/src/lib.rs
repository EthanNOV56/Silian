pub mod channel_native;
pub mod knowledge;
pub mod logging;
pub mod plugin_manager;
pub mod provider_cmd;

use silian_kernel::{
    CallContext, DecisionStore, DeliveryStore, Embedder, InboxStore, MediaFetcher, Reranker, Role,
    RoleGateway, SummarizeInput, SummarizeSource, ToolRegistry, VisionGateway, WorldStore,
    validate_summarize,
};
use silian_model::{
    DeepSeekWebSearchTool, EmbeddingClient, Gateway, HotWebSearchTool, ProviderHub,
    http_client::redact_proxy_url, secret::MasterKeyStore,
};
use silian_protocol::*;
use silian_store_sqlite::Store;
use std::{
    path::{Path, PathBuf},
    sync::{Arc, Mutex, mpsc},
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

#[derive(Clone, Debug)]
pub struct ServeOptions {
    pub route: Route,
    pub owner_ids: Vec<String>,
    pub private_chat_enabled: bool,
    pub private_peers: Vec<String>,
    pub enabled_groups: Vec<String>,
    pub group_require_mention: bool,
    pub group_cooldown_ms: i64,
    pub batching: ChatBatchingConfig,
    pub persona_origin_path: Option<PathBuf>,
    pub persona_worldbook_path: Option<PathBuf>,
    pub auto_embed: bool,
    pub auto_embed_interval_ms: u64,
    pub auto_summarize_rounds: usize,
    pub hybrid_prefilter_k: usize,
    pub log_dir: Option<PathBuf>,
    pub segmented_reply: SegmentedReplyConfig,
    pub global_social: GlobalSocialConfig,
    pub tools: ToolConfig,
    pub vision: VisionConfig,
    pub world_life: WorldLifeConfig,
    pub proactive_companion: ProactiveCompanionConfig,
    pub outbound_media: OutboundMediaConfig,
    pub channel_admin: ChannelAdminConfig,
    pub social_feed: SocialFeedConfig,
    pub plugins: PluginsConfig,
    pub group_gate: GroupGateConfig,
    pub knowledge: KnowledgeConfig,
}

#[derive(Clone, Debug)]
struct WorldLifeRuntimeMeta {
    locked_map_path: Option<String>,
    locked_profile_path: Option<String>,
    locked_weather_endpoint: String,
    locked_allow_private: bool,
}

#[derive(Clone)]
struct ToolRuntimeMeta {
    locked_endpoint: String,
    locked_api_key_env: String,
    fallback_search_tool: Arc<DeepSeekWebSearchTool>,
    hub: Arc<ProviderHub>,
}

impl ToolRuntimeMeta {
    fn runtime_json(&self) -> serde_json::Value {
        let snap = self.hub.snapshot();
        let deliberate_tool_mode = snap.policy(Role::Deliberate).tool_mode.as_str().to_owned();
        let (provider_configured, api_key_env, api_key_configured) = match &snap.search {
            Some(sp) => (true, sp.api_key_env().to_owned(), sp.api_key_configured()),
            None => (
                false,
                self.locked_api_key_env.clone(),
                self.fallback_search_tool.api_key_configured(),
            ),
        };
        serde_json::json!({
            "provider_configured": provider_configured,
            "api_key_env": api_key_env,
            "api_key_configured": api_key_configured,
            "deliberate_tool_mode": deliberate_tool_mode,
        })
    }
}

#[derive(Clone)]
struct VisionRuntimeMeta {
    locked_local_roots: Vec<String>,
    locked_allow_remote_url_fetch: bool,
    hub: Arc<ProviderHub>,
}

impl VisionRuntimeMeta {
    fn runtime_json(&self) -> serde_json::Value {
        let snap = self.hub.snapshot();
        match &snap.vision {
            Some(v) => v.runtime_summary(),
            None => serde_json::json!({
                "provider_configured": false,
                "provider_id": null,
                "model": null,
                "allow_private": false,
                "api_key_env": DEFAULT_VISION_API_KEY_ENV,
                "api_key_configured": false,
            }),
        }
    }
}

#[derive(Clone, Debug, serde::Serialize)]
pub struct LockedOneBotMeta {
    pub instance: String,
    pub listen: String,
    pub path: String,
    pub self_id: String,
    pub token_env: String,
    pub owner_ids: Vec<String>,
    pub client_role: String,
    pub action_timeout_ms: u64,
    pub max_pending_frames: usize,
    pub max_frame_bytes: usize,
}

impl Default for LockedOneBotMeta {
    fn default() -> Self {
        Self {
            instance: String::new(),
            listen: String::new(),
            path: "/onebot/v11/ws".into(),
            self_id: String::new(),
            token_env: "SILIAN_ONEBOT_TOKEN".into(),
            owner_ids: Vec::new(),
            client_role: "Universal".into(),
            action_timeout_ms: 20_000,
            max_pending_frames: 64,
            max_frame_bytes: 262_144,
        }
    }
}

#[derive(Clone, Debug, serde::Serialize)]
pub struct LockedLoggingMeta {
    pub dir: Option<String>,
    pub max_file_bytes: u64,
    pub max_files: usize,
}

impl Default for LockedLoggingMeta {
    fn default() -> Self {
        Self {
            dir: None,
            max_file_bytes: 20 * 1024 * 1024,
            max_files: 7,
        }
    }
}

struct RuntimeSettingsMeta {
    locked_onebot: Mutex<LockedOneBotMeta>,
    locked_logging: Mutex<LockedLoggingMeta>,
    locked_outbound_roots: Vec<String>,
    startup_onebot: OneBotBehaviorConfig,
    startup_logging: LoggingRuntimeConfig,
    startup_outbound_media: OutboundMediaHotConfig,
}

impl RuntimeSettingsMeta {
    fn locked_onebot_json(&self) -> serde_json::Value {
        let locked = self
            .locked_onebot
            .lock()
            .map(|g| g.clone())
            .unwrap_or_default();
        serde_json::to_value(locked).unwrap_or_else(|_| serde_json::json!({}))
    }

    fn locked_logging_json(&self) -> serde_json::Value {
        let locked = self
            .locked_logging
            .lock()
            .map(|g| g.clone())
            .unwrap_or_default();
        serde_json::to_value(locked).unwrap_or_else(|_| serde_json::json!({}))
    }

    fn locked_outbound_media_json(&self) -> serde_json::Value {
        serde_json::json!({
            "allowed_outbound_roots": self.locked_outbound_roots,
        })
    }
}

type PluginInboundWaiters = Arc<
    Mutex<
        std::collections::HashMap<String, mpsc::Sender<silian_plugin_api::PluginInboundChatResp>>,
    >,
>;

struct RuntimeInboundChatDispatcher {
    store: Arc<Store>,
    wake_slot: std::sync::Weak<Mutex<Option<mpsc::Sender<()>>>>,
    waiters: PluginInboundWaiters,
}

impl plugin_manager::InboundChatHandler for RuntimeInboundChatDispatcher {
    fn handle_inbound_chat(
        &self,
        plugin_id: &str,
        req: &silian_plugin_api::PluginInboundChatReq,
    ) -> Result<silian_plugin_api::PluginInboundChatResp, silian_plugin_api::PluginError> {
        let now_ms = if req.now_ms > 0 {
            req.now_ms
        } else {
            business_now(&self.store).unwrap_or(0)
        };
        let (input_id, _conv_id) = self
            .store
            .enqueue_plugin_inbound_message(
                plugin_id,
                &req.surface_id,
                &req.sender_name,
                req.is_owner,
                &req.text,
                now_ms,
            )
            .map_err(|e| {
                silian_plugin_api::PluginError::Execution(format!(
                    "enqueue plugin inbound message failed: {e:?}"
                ))
            })?;
        let (tx, rx) = mpsc::channel();
        {
            let mut guard = self.waiters.lock().unwrap_or_else(|e| e.into_inner());
            guard.insert(input_id.clone(), tx);
        }
        let woke = if let Some(slot) = self.wake_slot.upgrade()
            && let Ok(g) = slot.lock()
            && let Some(wake) = g.as_ref()
        {
            wake.send(()).is_ok()
        } else {
            false
        };
        if !woke {
            let mut guard = self.waiters.lock().unwrap_or_else(|e| e.into_inner());
            guard.remove(&input_id);
            return Err(silian_plugin_api::PluginError::Transport(
                "runtime decision loop is shutting down".into(),
            ));
        }
        match rx.recv_timeout(Duration::from_secs(55)) {
            Ok(resp) => Ok(resp),
            Err(mpsc::RecvTimeoutError::Timeout) => {
                let mut guard = self.waiters.lock().unwrap_or_else(|e| e.into_inner());
                guard.remove(&input_id);
                Err(silian_plugin_api::PluginError::Timeout(
                    "inbound_chat turn timed out".into(),
                ))
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                let mut guard = self.waiters.lock().unwrap_or_else(|e| e.into_inner());
                guard.remove(&input_id);
                Err(silian_plugin_api::PluginError::Transport(
                    "runtime stopped before completing inbound_chat turn".into(),
                ))
            }
        }
    }
}

fn notify_plugin_inbound_waiter(
    store: &Store,
    waiters: &PluginInboundWaiters,
    input_id: &str,
    commit_ref: Option<&silian_kernel::CommitRef>,
) {
    let tx_opt = {
        let mut guard = waiters.lock().unwrap_or_else(|e| e.into_inner());
        guard.remove(input_id)
    };
    let Some(tx) = tx_opt else {
        return;
    };
    let resp = if let Some(cr) = commit_ref {
        if let Some(action_id) = cr.action.as_deref() {
            let _ = store.settle_plugin_inbound_delivery(action_id);
        }
        if let Some(mid) = cr.message.as_deref() {
            let body = store.read_event_body(mid).unwrap_or_default();
            if body.trim().is_empty() {
                silian_plugin_api::PluginInboundChatResp {
                    replied: false,
                    reply_text: None,
                    suppression_reason: Some("empty_reply".into()),
                }
            } else {
                silian_plugin_api::PluginInboundChatResp {
                    replied: true,
                    reply_text: Some(body),
                    suppression_reason: None,
                }
            }
        } else {
            let reason = store
                .read_plugin_inbound_outcome(input_id)
                .ok()
                .flatten()
                .map(|(disp, _)| disp)
                .unwrap_or_else(|| "silent".into());
            silian_plugin_api::PluginInboundChatResp {
                replied: false,
                reply_text: None,
                suppression_reason: Some(reason),
            }
        }
    } else if let Ok(Some((disp, body_opt))) = store.read_plugin_inbound_outcome(input_id) {
        if disp == "replied"
            && let Some(text) = body_opt.filter(|s| !s.trim().is_empty())
        {
            silian_plugin_api::PluginInboundChatResp {
                replied: true,
                reply_text: Some(text),
                suppression_reason: None,
            }
        } else {
            silian_plugin_api::PluginInboundChatResp {
                replied: false,
                reply_text: None,
                suppression_reason: Some(disp),
            }
        }
    } else {
        silian_plugin_api::PluginInboundChatResp {
            replied: false,
            reply_text: None,
            suppression_reason: Some("silent".into()),
        }
    };
    let _ = tx.send(resp);
}

fn sweep_terminal_plugin_inbound_waiters(store: &Store, waiters: &PluginInboundWaiters) {
    let pending_ids: Vec<String> = {
        let guard = waiters.lock().unwrap_or_else(|e| e.into_inner());
        if guard.is_empty() {
            return;
        }
        guard.keys().cloned().collect()
    };
    for id in pending_ids {
        if let Ok(Some((disp, body_opt))) = store.read_plugin_inbound_outcome(&id) {
            let tx_opt = {
                let mut guard = waiters.lock().unwrap_or_else(|e| e.into_inner());
                guard.remove(&id)
            };
            if let Some(tx) = tx_opt {
                let resp = if disp == "replied"
                    && let Some(text) = body_opt.filter(|s| !s.trim().is_empty())
                {
                    silian_plugin_api::PluginInboundChatResp {
                        replied: true,
                        reply_text: Some(text),
                        suppression_reason: None,
                    }
                } else {
                    silian_plugin_api::PluginInboundChatResp {
                        replied: false,
                        reply_text: None,
                        suppression_reason: Some(disp),
                    }
                };
                let _ = tx.send(resp);
            }
        }
    }
}

pub struct Runtime {
    store: Arc<Store>,
    wake: Option<mpsc::Sender<()>>,
    wake_slot: Arc<Mutex<Option<mpsc::Sender<()>>>>,
    worker: Option<thread::JoinHandle<()>>,
    local_embedder_fallback: Option<Arc<EmbeddingClient>>,
    tool_registry: Arc<ToolRegistry>,
    tool_meta: ToolRuntimeMeta,
    vision_meta: VisionRuntimeMeta,
    world_life_meta: WorldLifeRuntimeMeta,
    runtime_settings_meta: RuntimeSettingsMeta,
    hub: Arc<ProviderHub>,
    provider_mutation_lock: Arc<Mutex<()>>,
    channel_control: Arc<Mutex<Option<Arc<dyn ChannelControl>>>>,
    knowledge: Arc<knowledge::KnowledgeService>,
    plugin_manager: Arc<plugin_manager::PluginManager>,
    log_dir: Option<PathBuf>,
}

impl Drop for Runtime {
    fn drop(&mut self) {
        self.plugin_manager.clear_inbound_chat_handler();
        if let Ok(mut g) = self.wake_slot.lock() {
            g.take();
        }
        self.wake.take();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
        self.plugin_manager.shutdown_all();
    }
}

impl Runtime {
    /// Open local interactive runtime (`silian chat`), loading providers from SQLite `v19` by default
    /// or one-time seeding from an optional legacy `--providers <path>` file when `provider_sources` is empty.
    pub fn open_local_v19(
        dir: &Path,
        providers_path: Option<&Path>,
    ) -> Result<Self, Box<dyn std::error::Error>> {
        let store = Arc::new(Store::open(dir)?);
        let mem_cfg = MemoryInfraConfig {
            auto_summarize_rounds: 0,
            ..MemoryInfraConfig::default()
        };
        store.set_memory_config(mem_cfg);
        Self::start_with_store(
            store,
            dir,
            providers_path,
            mem_cfg,
            None,
            OneBotBehaviorConfig::default(),
            LockedOneBotMeta::default(),
            ToolConfig::default(),
            VisionConfig::default(),
            WorldLifeConfig::default(),
            ProactiveCompanionConfig::default(),
            OutboundMediaConfig::default(),
            PluginsConfig::default(),
            KnowledgeConfig::default(),
        )
    }

    pub fn open_with_providers(
        dir: &Path,
        providers_path: &Path,
    ) -> Result<Self, Box<dyn std::error::Error>> {
        Self::open_local_v19(dir, Some(providers_path))
    }

    #[allow(clippy::too_many_arguments)]
    pub fn open_serve_with_providers(
        dir: &Path,
        providers_path: &Path,
        route: Route,
        private_peers: &[String],
        enabled_groups: &[String],
        group_require_mention: bool,
        group_cooldown_ms: i64,
    ) -> Result<Self, Box<dyn std::error::Error>> {
        Self::open_serve_with_batching(
            dir,
            providers_path,
            route,
            private_peers,
            enabled_groups,
            group_require_mention,
            group_cooldown_ms,
            ChatBatchingConfig::default(),
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn open_serve_with_batching(
        dir: &Path,
        providers_path: &Path,
        route: Route,
        private_peers: &[String],
        enabled_groups: &[String],
        group_require_mention: bool,
        group_cooldown_ms: i64,
        batching: ChatBatchingConfig,
    ) -> Result<Self, Box<dyn std::error::Error>> {
        Self::open_serve_full(
            dir,
            providers_path,
            ServeOptions {
                route,
                owner_ids: Vec::new(),
                private_chat_enabled: true,
                private_peers: private_peers.to_vec(),
                enabled_groups: enabled_groups.to_vec(),
                group_require_mention,
                group_cooldown_ms,
                batching,
                persona_origin_path: None,
                persona_worldbook_path: None,
                auto_embed: true,
                auto_embed_interval_ms: 3_000,
                auto_summarize_rounds: 0,
                hybrid_prefilter_k: 24,
                log_dir: None,
                segmented_reply: SegmentedReplyConfig::default(),
                global_social: GlobalSocialConfig::default(),
                tools: ToolConfig::default(),
                vision: VisionConfig::default(),
                world_life: WorldLifeConfig::default(),
                proactive_companion: ProactiveCompanionConfig::default(),
                outbound_media: OutboundMediaConfig::default(),
                channel_admin: ChannelAdminConfig::default(),
                social_feed: SocialFeedConfig::default(),
                plugins: PluginsConfig::default(),
                group_gate: GroupGateConfig::default(),
                knowledge: KnowledgeConfig::default(),
            },
        )
    }

    pub fn open_serve_full(
        dir: &Path,
        providers_path: &Path,
        opts: ServeOptions,
    ) -> Result<Self, Box<dyn std::error::Error>> {
        let mem_cfg = MemoryInfraConfig {
            auto_embed: opts.auto_embed,
            auto_embed_interval_ms: opts.auto_embed_interval_ms,
            auto_summarize_rounds: opts.auto_summarize_rounds,
            hybrid_prefilter_k: opts.hybrid_prefilter_k,
            ..MemoryInfraConfig::default()
        };
        Self::open_serve_with_memory_config(dir, providers_path, opts, mem_cfg)
    }

    pub fn open_serve_with_memory_config(
        dir: &Path,
        providers_path: &Path,
        opts: ServeOptions,
        mem_cfg: MemoryInfraConfig,
    ) -> Result<Self, Box<dyn std::error::Error>> {
        Self::open_serve_v19(dir, Some(providers_path), Some(opts), mem_cfg, None, None)
    }

    /// Open `silian serve` with optional `--config` (`opts`) and optional `--providers` seed file.
    /// When `opts` is `None`, boots cleanly in minimal zero-config Admin/Setup mode with neutral defaults.
    /// When `providers_path` is `None` and SQLite `provider_sources` is empty, boots in Setup/Degraded-Ready mode.
    pub fn open_serve_v19(
        dir: &Path,
        providers_path: Option<&Path>,
        opts: Option<ServeOptions>,
        mem_cfg: MemoryInfraConfig,
        env_log_dir: Option<PathBuf>,
        env_persona: Option<(Option<PathBuf>, Option<PathBuf>)>,
    ) -> Result<Self, Box<dyn std::error::Error>> {
        Self::open_serve_v19_with_world_life(
            dir,
            providers_path,
            opts,
            mem_cfg,
            env_log_dir,
            env_persona,
            None,
        )
    }

    /// Open `silian serve` with optional zero-config `env_world_life` (`SILIAN_WORLD_DIR` /
    /// `SILIAN_WORLD_MAP` / `SILIAN_LIFE_PROFILE`) in addition to persona and memory bootstrap.
    #[allow(clippy::too_many_arguments)]
    pub fn open_serve_v19_with_world_life(
        dir: &Path,
        providers_path: Option<&Path>,
        opts: Option<ServeOptions>,
        mem_cfg: MemoryInfraConfig,
        env_log_dir: Option<PathBuf>,
        env_persona: Option<(Option<PathBuf>, Option<PathBuf>)>,
        env_world_life: Option<WorldLifeConfig>,
    ) -> Result<Self, Box<dyn std::error::Error>> {
        enum ParsedWorldLife {
            None,
            MapOnly(silian_world::WorldMapPack, String),
            Full(
                silian_world::WorldMapPack,
                String,
                silian_world::LifeProfile,
                String,
            ),
        }
        let (persona_origin_path, persona_worldbook_path) = match (&opts, env_persona) {
            (Some(o), _) => (
                o.persona_origin_path.clone(),
                o.persona_worldbook_path.clone(),
            ),
            (None, Some((orig, wb))) => (orig, wb),
            (None, None) => (None, None),
        };

        // Validate persona TOML files BEFORE creating or mutating SQLite (zero side effects on error!).
        let parsed_persona = if let Some(origin_path) = &persona_origin_path {
            let raw = std::fs::read_to_string(origin_path).map_err(|e| {
                format!(
                    "failed to read persona origin {}: {e}",
                    origin_path.display()
                )
            })?;
            let profile = silian_world::parse_persona_origin_toml(&raw)?;
            let digest = silian_memory::sha256_hex(raw.as_bytes());
            let worldbook = if let Some(wb_path) = &persona_worldbook_path {
                let wb_raw = std::fs::read_to_string(wb_path)
                    .map_err(|e| format!("failed to read worldbook {}: {e}", wb_path.display()))?;
                silian_world::parse_worldbook_toml(&wb_raw)?
            } else {
                Vec::new()
            };
            Some((profile, digest, worldbook))
        } else {
            None
        };

        // Validate optional legacy `--providers` file BEFORE mutating SQLite.
        let gateway_check = match providers_path {
            Some(p) => Some(Gateway::open_file(p)?),
            None => None,
        };

        let (
            log_dir,
            effective_tools,
            vision_cfg,
            world_life_cfg,
            proactive_cfg,
            outbound_media_cfg,
            plugins_cfg,
            knowledge_cfg,
            parsed_world_life,
        ) = if let Some(ref o) = opts {
            o.segmented_reply
                .validate()
                .map_err(|e| format!("invalid segmented_reply config: {e}"))?;
            o.global_social
                .validate()
                .map_err(|e| format!("invalid global_social config: {e}"))?;
            o.tools
                .validate()
                .map_err(|e| format!("invalid tools config: {e}"))?;
            o.vision
                .validate()
                .map_err(|e| format!("invalid vision config: {e}"))?;
            o.world_life
                .validate()
                .map_err(|e| format!("invalid world_life config: {e}"))?;
            o.proactive_companion
                .validate()
                .map_err(|e| format!("invalid proactive_companion config: {e}"))?;
            o.outbound_media
                .validate()
                .map_err(|e| format!("invalid outbound_media config: {e}"))?;
            o.channel_admin
                .validate()
                .map_err(|e| format!("invalid channel_admin config: {e}"))?;
            o.social_feed
                .validate()
                .map_err(|e| format!("invalid social_feed config: {e}"))?;
            o.plugins
                .validate()
                .map_err(|e| format!("invalid plugins config: {e}"))?;
            o.group_gate
                .validate()
                .map_err(|e| format!("invalid group_gate config: {e}"))?;
            o.knowledge
                .validate()
                .map_err(|e| format!("invalid knowledge config: {e}"))?;
            let mut eff_world_life = o.world_life.clone();
            let mut pwl = match (
                eff_world_life
                    .world_map_path
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty()),
                eff_world_life
                    .life_profile_path
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty()),
            ) {
                (Some(map_path), Some(prof_path)) => {
                    let map_raw = std::fs::read_to_string(map_path)
                        .map_err(|e| format!("failed to read world_map {map_path}: {e}"))?;
                    let map_pack = silian_world::parse_world_map_toml(&map_raw)?;
                    let map_digest = silian_memory::sha256_hex(map_raw.as_bytes());
                    let prof_raw = std::fs::read_to_string(prof_path)
                        .map_err(|e| format!("failed to read life_profile {prof_path}: {e}"))?;
                    let life_profile = silian_world::parse_life_profile_toml(&prof_raw, &map_pack)?;
                    let prof_digest = silian_memory::sha256_hex(prof_raw.as_bytes());
                    ParsedWorldLife::Full(map_pack, map_digest, life_profile, prof_digest)
                }
                (None, None) => ParsedWorldLife::None,
                _ => {
                    return Err(
                        "world_life.world_map_path and world_life.life_profile_path must be configured together"
                            .into(),
                    );
                }
            };
            if matches!(pwl, ParsedWorldLife::None)
                && let Some(ref ewl) = env_world_life
                && let Some(map_path) = ewl
                    .world_map_path
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
            {
                let map_raw = std::fs::read_to_string(map_path)
                    .map_err(|e| format!("failed to read world_map {map_path}: {e}"))?;
                let map_pack = silian_world::parse_world_map_toml(&map_raw)?;
                let map_digest = silian_memory::sha256_hex(map_raw.as_bytes());
                eff_world_life.world_map_path = Some(map_path.to_owned());
                pwl = ParsedWorldLife::MapOnly(map_pack, map_digest);
            }
            let mut eff_tools = o.tools.clone();
            if let Some(ref gw) = gateway_check
                && let Some(sp) = gw.search_provider()
            {
                eff_tools.web_search.provider = sp.provider().to_owned();
                eff_tools.web_search.endpoint = sp.endpoint().to_owned();
                if let Some(env_name) = sp.api_key_env() {
                    eff_tools.web_search.api_key_env = env_name.to_owned();
                }
                eff_tools
                    .validate()
                    .map_err(|e| format!("invalid effective tools config: {e}"))?;
            }
            (
                o.log_dir.clone().or(env_log_dir),
                eff_tools,
                o.vision.clone(),
                eff_world_life,
                o.proactive_companion.clone(),
                o.outbound_media.clone(),
                o.plugins.clone(),
                o.knowledge.clone(),
                pwl,
            )
        } else {
            let mut eff_tools = ToolConfig::default();
            if let Some(ref gw) = gateway_check
                && let Some(sp) = gw.search_provider()
            {
                eff_tools.web_search.provider = sp.provider().to_owned();
                eff_tools.web_search.endpoint = sp.endpoint().to_owned();
                if let Some(env_name) = sp.api_key_env() {
                    eff_tools.web_search.api_key_env = env_name.to_owned();
                }
                let _ = eff_tools.validate();
            }
            let (eff_world_life, pwl) = if let Some(mut ewl) = env_world_life.clone() {
                ewl.validate()
                    .map_err(|e| format!("invalid world_life config: {e}"))?;
                let parsed = match (
                    ewl.world_map_path
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty()),
                    ewl.life_profile_path
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty()),
                ) {
                    (Some(map_path), Some(prof_path)) => {
                        let map_raw = std::fs::read_to_string(map_path)
                            .map_err(|e| format!("failed to read world_map {map_path}: {e}"))?;
                        let map_pack = silian_world::parse_world_map_toml(&map_raw)?;
                        let map_digest = silian_memory::sha256_hex(map_raw.as_bytes());
                        let prof_raw = std::fs::read_to_string(prof_path)
                            .map_err(|e| format!("failed to read life_profile {prof_path}: {e}"))?;
                        let life_profile =
                            silian_world::parse_life_profile_toml(&prof_raw, &map_pack)?;
                        let prof_digest = silian_memory::sha256_hex(prof_raw.as_bytes());
                        ParsedWorldLife::Full(map_pack, map_digest, life_profile, prof_digest)
                    }
                    (Some(map_path), None) => {
                        let map_raw = std::fs::read_to_string(map_path)
                            .map_err(|e| format!("failed to read world_map {map_path}: {e}"))?;
                        let map_pack = silian_world::parse_world_map_toml(&map_raw)?;
                        let map_digest = silian_memory::sha256_hex(map_raw.as_bytes());
                        ewl.enabled = false;
                        ParsedWorldLife::MapOnly(map_pack, map_digest)
                    }
                    (None, None) => ParsedWorldLife::None,
                    (None, Some(_)) => {
                        return Err(
                            "world_life.life_profile_path requires world_life.world_map_path"
                                .into(),
                        );
                    }
                };
                (ewl, parsed)
            } else {
                (WorldLifeConfig::default(), ParsedWorldLife::None)
            };
            (
                env_log_dir,
                eff_tools,
                VisionConfig::default(),
                eff_world_life,
                ProactiveCompanionConfig::default(),
                OutboundMediaConfig::default(),
                PluginsConfig::default(),
                KnowledgeConfig::default(),
                pwl,
            )
        };

        let store = Arc::new(Store::open(dir)?);
        // Never allow normal production `serve` to open an isolated or unactivated migration candidate!
        if store
            .is_migration_isolated()
            .map_err(|e| format!("isolation check failed: {e:?}"))?
        {
            return Err(
                "configuration conflict: isolated migration/shadow directory cannot start production serve; run auditable activation first"
                    .into(),
            );
        }
        // Deployment serve mode MUST use deployment wall clock and fail fast if a persistent
        // virtual clock is active on the data directory.
        if store
            .virtual_clock()
            .map_err(|e| format!("clock check failed: {e:?}"))?
            .is_some()
        {
            return Err(
                "configuration conflict: persistent virtual clock is active; silian serve requires deployment clock"
                    .into(),
            );
        }
        store.set_memory_config(mem_cfg);
        if let Some((profile, digest, worldbook)) = parsed_persona {
            let now = wall_now().unwrap_or(0);
            store
                .sync_persona_from_files(&profile, &digest, &worldbook, now)
                .map_err(|e| format!("failed to sync persona files: {e:?}"))?;
        }
        let (startup_onebot_cfg, locked_onebot_meta) = if let Some(ref o) = opts {
            let ob = OneBotBehaviorConfig::from_parts(
                o.private_chat_enabled,
                o.group_require_mention,
                o.group_cooldown_ms,
                o.batching,
            );
            let locked = LockedOneBotMeta {
                instance: o.route.instance.clone(),
                self_id: o.route.self_id.clone(),
                owner_ids: o.owner_ids.clone(),
                ..LockedOneBotMeta::default()
            };
            (ob, locked)
        } else {
            (OneBotBehaviorConfig::default(), LockedOneBotMeta::default())
        };
        if let Some(o) = opts {
            store
                .configure_onebot_route_with_access(
                    o.route,
                    &o.owner_ids,
                    o.private_chat_enabled,
                    &o.private_peers,
                    &o.enabled_groups,
                    o.group_require_mention,
                    o.group_cooldown_ms,
                    o.batching,
                )
                .map_err(|e| format!("failed to configure OneBot route: {e:?}"))?;
            store
                .sync_segmented_reply_from_config(&o.segmented_reply, wall_now().unwrap_or(0))
                .map_err(|e| format!("failed to sync segmented_reply config: {e:?}"))?;
            store
                .sync_global_social_from_config(&o.global_social, wall_now().unwrap_or(0))
                .map_err(|e| format!("failed to sync global_social config: {e:?}"))?;
            store
                .sync_tools_config_from_config(&effective_tools, wall_now().unwrap_or(0))
                .map_err(|e| format!("failed to sync tools config: {e:?}"))?;
            store
                .sync_vision_from_config(&o.vision, wall_now().unwrap_or(0))
                .map_err(|e| format!("failed to sync vision config: {e:?}"))?;
            store
                .sync_world_life_from_config(&world_life_cfg, wall_now().unwrap_or(0))
                .map_err(|e| format!("failed to sync world_life config: {e:?}"))?;
            store
                .sync_proactive_companion_from_config(
                    &o.proactive_companion,
                    wall_now().unwrap_or(0),
                )
                .map_err(|e| format!("failed to sync proactive_companion config: {e:?}"))?;
            store
                .seed_channel_admin_config(&o.channel_admin, wall_now().unwrap_or(0))
                .map_err(|e| format!("failed to sync channel_admin config: {e:?}"))?;
            store
                .seed_social_feed_config(&o.social_feed, wall_now().unwrap_or(0))
                .map_err(|e| format!("failed to sync social_feed config: {e:?}"))?;
            store
                .sync_group_gate_from_config(&o.group_gate, wall_now().unwrap_or(0))
                .map_err(|e| format!("failed to sync group_gate config: {e:?}"))?;
        } else if env_world_life.is_some() {
            store
                .sync_world_life_from_config(&world_life_cfg, wall_now().unwrap_or(0))
                .map_err(|e| format!("failed to sync world_life config: {e:?}"))?;
        }
        match parsed_world_life {
            ParsedWorldLife::Full(map_pack, map_digest, life_profile, prof_digest) => {
                store
                    .sync_world_life_packs(
                        &map_pack,
                        &map_digest,
                        &life_profile,
                        &prof_digest,
                        wall_now().unwrap_or(0),
                    )
                    .map_err(|e| format!("failed to sync world_life packs: {e:?}"))?;
            }
            ParsedWorldLife::MapOnly(map_pack, map_digest) => {
                store
                    .sync_world_map_only(&map_pack, &map_digest, wall_now().unwrap_or(0))
                    .map_err(|e| format!("failed to sync world_map pack: {e:?}"))?;
            }
            ParsedWorldLife::None => {}
        }
        Self::start_with_store(
            store,
            dir,
            providers_path,
            mem_cfg,
            log_dir,
            startup_onebot_cfg,
            locked_onebot_meta,
            effective_tools,
            vision_cfg,
            world_life_cfg,
            proactive_cfg,
            outbound_media_cfg,
            plugins_cfg,
            knowledge_cfg,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn start_with_store(
        store: Arc<Store>,
        dir: &Path,
        providers_path: Option<&Path>,
        mem_cfg: MemoryInfraConfig,
        log_dir: Option<PathBuf>,
        startup_onebot_cfg: OneBotBehaviorConfig,
        locked_onebot_meta: LockedOneBotMeta,
        startup_tools_cfg: ToolConfig,
        startup_vision_cfg: VisionConfig,
        startup_world_life_cfg: WorldLifeConfig,
        startup_proactive_cfg: ProactiveCompanionConfig,
        startup_outbound_media_cfg: OutboundMediaConfig,
        startup_plugins_cfg: PluginsConfig,
        startup_knowledge_cfg: KnowledgeConfig,
    ) -> Result<Self, Box<dyn std::error::Error>> {
        // Sync & restore v21 persisted runtime_settings overrides (memory, onebot, logging, outbound_media).
        let settings_now = wall_now().unwrap_or(0);
        logging::set_wire_debug_dir_if_unset(log_dir.as_deref(), 20 * 1024 * 1024, 7);
        let (cur_log_level, cur_wire_debug) = logging::current_runtime_logging();
        let startup_logging_cfg = LoggingRuntimeConfig {
            level: cur_log_level,
            wire_debug: cur_wire_debug,
        };
        let startup_outbound_hot = startup_outbound_media_cfg.to_hot_config();
        let mut effective_outbound_media = startup_outbound_media_cfg.clone();

        if let Ok(mem_json) = serde_json::to_string(&mem_cfg)
            && let Ok(row) =
                store.sync_runtime_settings_from_config("memory", &mem_json, settings_now)
            && row.updated_by == "admin"
            && let Ok(restored) = serde_json::from_str::<MemoryInfraConfig>(&row.config_json)
            && restored.validate().is_ok()
        {
            store.set_memory_config(restored);
        }

        if let Ok(ob_json) = serde_json::to_string(&startup_onebot_cfg)
            && let Ok(row) =
                store.sync_runtime_settings_from_config("onebot", &ob_json, settings_now)
            && row.updated_by == "admin"
            && let Ok(restored) = serde_json::from_str::<OneBotBehaviorConfig>(&row.config_json)
            && restored.validate().is_ok()
        {
            let _ = store.apply_onebot_behavior_config(&restored, settings_now);
        }

        if let Ok(log_json) = serde_json::to_string(&startup_logging_cfg)
            && let Ok(row) =
                store.sync_runtime_settings_from_config("logging", &log_json, settings_now)
            && row.updated_by == "admin"
            && let Ok(restored) = serde_json::from_str::<LoggingRuntimeConfig>(&row.config_json)
            && restored.validate().is_ok()
        {
            let norm = restored.normalized();
            logging::update_runtime_logging(&norm.level, norm.wire_debug);
        }

        if let Ok(om_json) = serde_json::to_string(&startup_outbound_hot)
            && let Ok(row) =
                store.sync_runtime_settings_from_config("outbound_media", &om_json, settings_now)
            && row.updated_by == "admin"
            && let Ok(restored) = serde_json::from_str::<OutboundMediaHotConfig>(&row.config_json)
            && restored.validate().is_ok()
        {
            effective_outbound_media.apply_hot_config(&restored.normalized());
        }

        let locked_logging_meta = LockedLoggingMeta {
            dir: log_dir.as_ref().map(|p| p.to_string_lossy().into_owned()),
            ..LockedLoggingMeta::default()
        };
        let runtime_settings_meta = RuntimeSettingsMeta {
            locked_onebot: Mutex::new(locked_onebot_meta),
            locked_logging: Mutex::new(locked_logging_meta),
            locked_outbound_roots: startup_outbound_media_cfg.allowed_outbound_roots.clone(),
            startup_onebot: startup_onebot_cfg,
            startup_logging: startup_logging_cfg,
            startup_outbound_media: startup_outbound_hot,
        };
        let master_key = MasterKeyStore::load_or_init(dir);
        let hub = Arc::new(ProviderHub::with_master_key(
            master_key,
            &ProviderStoreState::default(),
        ));
        if let Some(p) = providers_path {
            // Strict validation of explicit legacy `--providers` file before seeding.
            let _ = Gateway::open_file(p)?;
            let existing_count = store
                .provider_source_count()
                .map_err(|e| format!("failed to check provider_sources count: {e:?}"))?;
            if existing_count == 0 {
                let raw_toml = std::fs::read_to_string(p)
                    .map_err(|e| format!("failed to read legacy providers {}: {e}", p.display()))?;
                let now_ms = wall_now().unwrap_or(0);
                let seed_state = hub.convert_legacy_toml_to_store_state(&raw_toml, now_ms)?;
                let seeded = store
                    .seed_provider_store_if_empty(&seed_state, now_ms)
                    .map_err(|e| format!("failed to seed v19 provider store: {e:?}"))?;
                if seeded {
                    tracing::info!(
                        sources = seed_state.sources.len(),
                        models = seed_state.models.len(),
                        "seeded v19 provider hub tables from legacy --providers file"
                    );
                }
            } else {
                tracing::info!(
                    existing_sources = existing_count,
                    "SQLite provider_sources already populated; ignoring legacy --providers seed file"
                );
            }
        }

        let initial_state = store
            .load_provider_store_state()
            .map_err(|e| format!("failed to load v19 provider store state: {e:?}"))?;
        hub.reload_from_state(&initial_state);
        let bg_hub = hub.clone();

        let pc_scan_ms = startup_proactive_cfg
            .scan_interval_ms
            .clamp(10_000, 600_000);
        let vision_meta = VisionRuntimeMeta {
            locked_local_roots: startup_vision_cfg.allowed_local_roots.clone(),
            locked_allow_remote_url_fetch: startup_vision_cfg.allow_remote_url_fetch,
            hub: hub.clone(),
        };
        let world_life_meta = WorldLifeRuntimeMeta {
            locked_map_path: startup_world_life_cfg.world_map_path.clone(),
            locked_profile_path: startup_world_life_cfg.life_profile_path.clone(),
            locked_weather_endpoint: startup_world_life_cfg
                .external_anchor
                .weather_endpoint
                .clone(),
            locked_allow_private: startup_world_life_cfg
                .external_anchor
                .allow_private_endpoint,
        };
        let wl_tick_ms = startup_world_life_cfg
            .tick_interval_ms
            .clamp(10_000, 600_000);

        // Legacy file-only embedding fallback (`<data_dir>/embeddings.toml` / `memory-embeddings.json`)
        // used ONLY when `aux.embedding` is not configured in ProviderHub.
        let local_embedder_fallback = EmbeddingClient::open(dir)?.map(Arc::new);

        let channel_control: Arc<Mutex<Option<Arc<dyn ChannelControl>>>> =
            Arc::new(Mutex::new(None));
        let knowledge = Arc::new(knowledge::KnowledgeService::new(
            store.clone(),
            dir,
            startup_knowledge_cfg,
        ));
        let mut reg = ToolRegistry::with_builtin();
        channel_native::register_channel_native_tools(
            &mut reg,
            store.clone(),
            channel_control.clone(),
        );
        knowledge::register_kb_tools(&mut reg, knowledge.clone(), store.clone());

        let fallback_search_tool = Arc::new(
            DeepSeekWebSearchTool::from_config(&startup_tools_cfg.web_search)
                .map_err(|e| format!("failed to initialize web_search fallback tool: {e}"))?,
        );
        let hot_search_tool = Arc::new(HotWebSearchTool::new(
            hub.clone(),
            fallback_search_tool.clone(),
        ));
        reg.register(hot_search_tool);
        let tool_registry = Arc::new(reg);

        let plugin_manager = plugin_manager::PluginManager::new(
            startup_plugins_cfg,
            dir.to_path_buf(),
            store.clone(),
            hub.clone(),
            knowledge.clone(),
            tool_registry.clone(),
            effective_outbound_media,
        )
        .map_err(|e| format!("failed to initialize plugin manager: {e}"))?;
        plugin_manager.attach_builtin_native_plugins(&startup_vision_cfg.allowed_local_roots);

        let tool_meta = ToolRuntimeMeta {
            locked_endpoint: startup_tools_cfg.web_search.endpoint.clone(),
            locked_api_key_env: startup_tools_cfg.web_search.api_key_env.clone(),
            fallback_search_tool,
            hub: hub.clone(),
        };

        let init_snap = hub.snapshot();
        if init_snap.health.ready_for_chat {
            tracing::info!(
                providers = %init_snap.startup_summary(),
                "silian provider hub ready"
            );
            if init_snap.limits.max_calls_per_run > 0 && init_snap.limits.max_calls_per_run <= 200 {
                tracing::warn!(
                    max_calls_per_run = init_snap.limits.max_calls_per_run,
                    "provider hub max_calls_per_run is low for a long-running service; set to 0 (unlimited) or raise it in Admin WebUI (_limits) to avoid BudgetExhausted"
                );
            }
        } else {
            tracing::warn!(
                reasons = ?init_snap.health.degraded_reasons,
                "silian started in Setup / Degraded-Ready mode; configure providers via Admin WebUI"
            );
        }

        let owner = store.clone();
        let bg_local_emb = local_embedder_fallback.clone();
        let bg_tools = tool_registry.clone();
        let bg_ctrl = channel_control.clone();
        let bg_plugins = plugin_manager.clone();
        let provider_mutation_lock = Arc::new(Mutex::new(()));
        let bg_provider_mutation_lock = provider_mutation_lock.clone();
        let (wake, wait) = mpsc::channel();
        let wake_slot = Arc::new(Mutex::new(Some(wake.clone())));
        let plugin_inbound_waiters: PluginInboundWaiters =
            Arc::new(Mutex::new(std::collections::HashMap::new()));
        let bg_inbound_waiters = plugin_inbound_waiters.clone();
        plugin_manager.set_inbound_chat_handler(Arc::new(RuntimeInboundChatDispatcher {
            store: store.clone(),
            wake_slot: Arc::downgrade(&wake_slot),
            waiters: plugin_inbound_waiters,
        }));
        let (ready, start) = mpsc::sync_channel::<Result<(), String>>(1);
        let _ = mem_cfg;
        let worker = thread::Builder::new()
            .name("silian-decision".into())
            .spawn(move || {
                if ready.send(Ok(())).is_err() {
                    return;
                }
                let mut embed_backoff_ms = 0u64;
                let mut next_embed_at = Instant::now();
                let mut last_fts_check = Instant::now() - Duration::from_secs(60);
                let mut last_prune_run = Instant::now();
                let mut last_decay_business_ms: Option<i64> = None;
                let mut summarize_backoff_ms = 0u64;
                let mut next_summarize_at = Instant::now();
                let mut last_budget_local_day: Option<i64> = None;
                let mut last_seen_max_calls_per_run = bg_hub.snapshot().limits.max_calls_per_run;
                let mut last_consolidation_business_ms: Option<i64> = None;
                let mut last_world_life_business_ms: Option<i64> = None;
                let mut last_proactive_scan_business_ms: Option<i64> = None;
                let mut last_plugin_supervise = Instant::now() - Duration::from_secs(1);
                let mut next_weather_try_at = Instant::now();
                let mut weather_backoff_secs = 0u64;
                loop {
                    if matches!(wait.try_recv(), Err(mpsc::TryRecvError::Disconnected)) {
                        break;
                    }
                    // Dispatch any hot member refresh requests queued by Owner commands.
                    let queued_refreshes = owner.take_pending_member_refreshes();
                    if !queued_refreshes.is_empty()
                        && let Ok(guard) = bg_ctrl.lock()
                        && let Some(ctrl) = guard.as_ref()
                    {
                        for gid in queued_refreshes {
                            ctrl.trigger_group_member_refresh(&gid);
                        }
                    }

                    let snap = bg_hub.snapshot();
                    let clock = || business_now(&owner);
                    if snap.limits.max_calls_per_run != last_seen_max_calls_per_run {
                        last_seen_max_calls_per_run = snap.limits.max_calls_per_run;
                        summarize_backoff_ms = 0;
                        next_summarize_at = Instant::now();
                    }
                    if let Ok(budget_now_ms) = clock()
                        && budget_now_ms > 0
                    {
                        let cur_local_day =
                            silian_world::local_day(budget_now_ms, owner.world_tz_offset_ms());
                        match last_budget_local_day {
                            None => {
                                last_budget_local_day = Some(cur_local_day);
                            }
                            Some(prev_day) if cur_local_day > prev_day => {
                                last_budget_local_day = Some(cur_local_day);
                                let prev_calls = bg_hub.reset_run_calls();
                                summarize_backoff_ms = 0;
                                next_summarize_at = Instant::now();
                                if prev_calls > 0 {
                                    tracing::info!(
                                        prev_calls,
                                        prev_day,
                                        cur_day = cur_local_day,
                                        "reset provider hub daily model call counter at local midnight"
                                    );
                                }
                            }
                            _ => {}
                        }
                    }
                    match clock().and_then(|t| owner.begin_attempt(t)) {
                        Ok(Some(mut view)) => {
                            let cmd_now = clock().unwrap_or(0);
                            if let Some(cmd_decision) = provider_cmd::try_handle_provider_command(
                                &owner,
                                &bg_hub,
                                &bg_provider_mutation_lock,
                                &view,
                                cmd_now,
                            ) {
                                let commit_now = clock().unwrap_or(cmd_now);
                                let cr = owner.commit(&view, &cmd_decision, commit_now).ok();
                                notify_plugin_inbound_waiter(
                                    &owner,
                                    &bg_inbound_waiters,
                                    &view.input,
                                    cr.as_ref(),
                                );
                                continue;
                            }
                            if let Some(cmd_decision) =
                                channel_native::try_handle_channel_native_command(
                                    &owner,
                                    &bg_ctrl,
                                    snap.as_ref(),
                                    &view,
                                    cmd_now,
                                )
                            {
                                let commit_now = clock().unwrap_or(cmd_now);
                                let cr = owner.commit(&view, &cmd_decision, commit_now).ok();
                                notify_plugin_inbound_waiter(
                                    &owner,
                                    &bg_inbound_waiters,
                                    &view.input,
                                    cr.as_ref(),
                                );
                                continue;
                            }
                            if let Some(plugin_decision) =
                                bg_plugins.try_handle_command(&view, cmd_now)
                            {
                                let commit_now = clock().unwrap_or(cmd_now);
                                let cr = owner.commit(&view, &plugin_decision, commit_now).ok();
                                notify_plugin_inbound_waiter(
                                    &owner,
                                    &bg_inbound_waiters,
                                    &view.input,
                                    cr.as_ref(),
                                );
                                continue;
                            }
                            // Fail-closed guard for decoupled command-only groups: when ordinary
                            // group chat is OFF (group not in `enabled_groups`), unmatched slash
                            // commands MUST NEVER fall through into Silian's conversational LLM.
                            if view.kind == "group" && !owner.is_group_chat_enabled(&view.audience) {
                                let commit_now = clock().unwrap_or(cmd_now);
                                let cr = owner
                                    .commit(
                                        &view,
                                        &silian_kernel::CheckedDecision::silent(),
                                        commit_now,
                                    )
                                    .ok();
                                notify_plugin_inbound_waiter(
                                    &owner,
                                    &bg_inbound_waiters,
                                    &view.input,
                                    cr.as_ref(),
                                );
                                continue;
                            }
                            let is_slash_cmd = view
                                .presented
                                .first()
                                .is_some_and(|s| s.trim().starts_with('/'));
                            if !is_slash_cmd {
                                channel_native::maybe_inject_social_feed_self_context(
                                    &owner,
                                    &bg_ctrl,
                                    &mut view,
                                );
                                bg_plugins.inject_l4_context(&mut view, cmd_now);
                            }
                            let emb_ref = snap
                                .embedding
                                .as_deref()
                                .or(bg_local_emb.as_deref())
                                .map(|e| e as &dyn silian_kernel::Embedder);
                            let rr_ref = snap
                                .rerank
                                .as_deref()
                                .map(|r| r as &dyn silian_kernel::Reranker);
                            let vis_ref = snap
                                .vision
                                .as_deref()
                                .map(|v| v as &dyn VisionGateway);
                            let fetcher_owned = bg_ctrl
                                .lock()
                                .ok()
                                .and_then(|g| g.clone())
                                .map(silian_kernel::ChannelMediaFetcher);
                            let fetcher_ref = fetcher_owned
                                .as_ref()
                                .map(|c| c as &dyn MediaFetcher);
                            match silian_kernel::run_turn_with_runtime(
                                &*owner,
                                snap.as_ref(),
                                emb_ref,
                                rr_ref,
                                Some(&*bg_tools),
                                vis_ref,
                                fetcher_ref,
                                &view,
                                clock,
                            ) {
                                Ok(commit_ref) => {
                                    notify_plugin_inbound_waiter(
                                        &owner,
                                        &bg_inbound_waiters,
                                        &view.input,
                                        Some(&commit_ref),
                                    );
                                    if let Ok(g) = bg_ctrl.lock()
                                        && let Some(c) = g.as_ref()
                                    {
                                        c.notify_outbound();
                                    }
                                    continue;
                                }
                                Err(Error::Conflict) => continue,
                                Err(e) => {
                                    tracing::warn!(
                                        turn_id = %view.turn,
                                        error = ?e,
                                        "decision commit failed"
                                    );
                                    sweep_terminal_plugin_inbound_waiters(
                                        &owner,
                                        &bg_inbound_waiters,
                                    );
                                }
                            }
                        }
                        Err(e) => tracing::warn!(error = ?e, "decision selection failed"),
                        Ok(None) => {
                            sweep_terminal_plugin_inbound_waiters(&owner, &bg_inbound_waiters);
                            let now_ms = clock().unwrap_or(0);
                            // 0. Non-blocking plugin sidecar supervision (crash backoff & ticks).
                            if last_plugin_supervise.elapsed() >= Duration::from_millis(250) {
                                last_plugin_supervise = Instant::now();
                                bg_plugins.supervise_step(now_ms);
                            }
                            // 1. Process due world wakes (activity boundaries, resume opportunities, proactive reasons).
                            if let Ok(Some(_)) =
                                owner.step_due_once_with_review(now_ms, Some(snap.as_ref()))
                            {
                                if let Ok(g) = bg_ctrl.lock()
                                    && let Some(c) = g.as_ref()
                                {
                                    c.notify_outbound();
                                }
                                continue;
                            }
                            // 1b. Deterministic world-life-rhythm tick (0 LLM token) & out-of-tx weather anchor refresh.
                            if now_ms > 0
                                && last_world_life_business_ms
                                    .is_none_or(|prev| now_ms.saturating_sub(prev) >= wl_tick_ms)
                            {
                                last_world_life_business_ms = Some(now_ms);
                                let woken = owner.step_world_life_now(now_ms).unwrap_or(0);
                                if let Ok(lp) =
                                    owner.step_life_parity_once(snap.as_ref(), now_ms)
                                    && (lp.diary_written
                                        || lp.intentions_planned > 0
                                        || lp.meal_planned)
                                {
                                    tracing::info!(
                                        diary = lp.diary_written,
                                        diary_fallback = lp.diary_used_fallback,
                                        intentions = lp.intentions_planned,
                                        intentions_fallback = lp.intentions_used_fallback,
                                        meal = ?lp.meal_dish,
                                        meal_fallback = lp.meal_used_fallback,
                                        meal_budget_used = lp.meal_budget_used,
                                        meal_budget_limit = lp.meal_budget_limit,
                                        "world-life daily parity step completed"
                                    );
                                }
                                if let Ok(evo) = owner.step_persona_evolution_once(
                                    snap.as_ref(),
                                    now_ms,
                                    false,
                                ) && evo.evolved
                                {
                                    tracing::info!(
                                        new_version = ?evo.new_version,
                                        applied_changes = evo.applied_changes,
                                        evidence_count = evo.evidence_count,
                                        "autonomous living-self persona evolution committed"
                                    );
                                }
                                if woken > 0 {
                                    tracing::info!(
                                        woken,
                                        "world-life-rhythm step released deferred messages"
                                    );
                                    continue;
                                }
                            }
                            if now_ms > 0 && Instant::now() >= next_weather_try_at {
                                if let Ok(Some(target)) = owner.weather_refresh_target(now_ms) {
                                    let outcome = silian_model::fetch_open_meteo_weather_with_proxy(
                                        &target.config,
                                        &snap.network,
                                        &target.anchor_label,
                                        target.latitude,
                                        target.longitude,
                                        target.tz_offset_ms,
                                        now_ms,
                                        &target.seed,
                                    );
                                    if outcome.used_fallback {
                                        weather_backoff_secs = match weather_backoff_secs {
                                            0 => 60,
                                            60 => 300,
                                            _ => 1800,
                                        };
                                        next_weather_try_at = Instant::now()
                                            + Duration::from_secs(weather_backoff_secs);
                                        tracing::warn!(
                                            world_id = %target.world_id,
                                            error = ?outcome.error_detail,
                                            backoff_secs = weather_backoff_secs,
                                            "external weather fetch failed; using deterministic fallback"
                                        );
                                    } else {
                                        weather_backoff_secs = 0;
                                        next_weather_try_at =
                                            Instant::now() + Duration::from_secs(60);
                                        tracing::info!(
                                            world_id = %target.world_id,
                                            source = %outcome.snapshot.source,
                                            weather = %outcome.snapshot.format_label(),
                                            "external weather anchor refreshed"
                                        );
                                    }
                                    let _ = owner
                                        .save_weather_snapshot(&target.world_id, &outcome.snapshot);
                                } else {
                                    next_weather_try_at = Instant::now() + Duration::from_secs(60);
                                }
                            }
                            // 1c. Multi-source restrained proactive companion scan & step.
                            if now_ms > 0
                                && last_proactive_scan_business_ms
                                    .is_none_or(|prev| now_ms.saturating_sub(prev) >= pc_scan_ms)
                            {
                                last_proactive_scan_business_ms = Some(now_ms);
                                let _ = owner.scan_proactive_sources(now_ms);
                                if let Ok(step) = owner
                                    .step_proactive_companion_once(snap.as_ref(), now_ms)
                                    && step.processed
                                {
                                    if step.action_id.is_some()
                                        && let Ok(g) = bg_ctrl.lock()
                                        && let Some(c) = g.as_ref()
                                    {
                                        c.notify_outbound();
                                    }
                                    tracing::info!(
                                        candidate_id = ?step.candidate_id,
                                        state = ?step.state,
                                        reason = ?step.reason,
                                        "proactive companion step completed"
                                    );
                                    continue;
                                }
                            }
                            // 2. Non-blocking FTS5 consistency self-check & repair (zero network I/O).
                            if last_fts_check.elapsed() >= Duration::from_secs(60) {
                                last_fts_check = Instant::now();
                                if let Ok((docs_fixed, rels_fixed)) =
                                    owner.repair_fts_batch(64, now_ms)
                                    && (docs_fixed > 0 || rels_fixed > 0)
                                {
                                    tracing::debug!(
                                        docs_fixed,
                                        rels_fixed,
                                        "repaired missing FTS5 index entries"
                                    );
                                    // Re-check soon if a full batch was repaired so backlogs drain quickly.
                                    if docs_fixed >= 64 || rels_fixed >= 64 {
                                        last_fts_check = Instant::now() - Duration::from_secs(55);
                                    }
                                    continue;
                                }
                            }
                            // 3. Resumable batched incremental memory vectorization with TPM backoff & fingerprint switch.
                            let live_mem_cfg = owner.memory_config();
                            let live_embed_interval = Duration::from_millis(
                                live_mem_cfg
                                    .auto_embed_interval_ms
                                    .max(live_mem_cfg.embed_min_interval_ms)
                                    .clamp(500, 60_000),
                            );
                            if live_mem_cfg.auto_embed
                                && let Some(emb) =
                                    snap.embedding.as_deref().or(bg_local_emb.as_deref())
                                && Instant::now() >= next_embed_at
                            {
                                match owner.reindex_memory_step(
                                    emb,
                                    live_mem_cfg.embed_batch_size,
                                    false,
                                    now_ms,
                                ) {
                                    Ok(step) => {
                                        embed_backoff_ms = 0;
                                        let delay = if step.completed {
                                            live_embed_interval
                                        } else {
                                            Duration::from_millis(
                                                live_mem_cfg.embed_min_interval_ms.max(100),
                                            )
                                        };
                                        next_embed_at = Instant::now() + delay;
                                        if step.indexed > 0 || step.pruned_old_fingerprint > 0 {
                                            tracing::debug!(
                                                scanned = step.batch_scanned,
                                                indexed = step.indexed,
                                                completed = step.completed,
                                                pruned_old = step.pruned_old_fingerprint,
                                                "background resumable vectorization step completed"
                                            );
                                        }
                                    }
                                    Err(err) => {
                                        embed_backoff_ms = if embed_backoff_ms == 0 {
                                            2_000
                                        } else {
                                            (embed_backoff_ms * 2).min(60_000)
                                        };
                                        next_embed_at =
                                            Instant::now() + Duration::from_millis(embed_backoff_ms);
                                        tracing::warn!(
                                            error = ?err,
                                            backoff_ms = embed_backoff_ms,
                                            "background memory vectorization step failed; backing off"
                                        );
                                    }
                                }
                                if last_prune_run.elapsed() >= Duration::from_secs(60) {
                                    last_prune_run = Instant::now();
                                    if let Ok(pruned) = owner.prune_stale_memory_vectors()
                                        && pruned > 0
                                    {
                                        tracing::debug!(pruned, "pruned stale memory vectors");
                                    }
                                }
                            }
                            // 4. Periodic lifecycle decay, TTL expiration & auto-archival (zero network I/O).
                            if live_mem_cfg.decay_enabled
                                && now_ms > 0
                                && last_decay_business_ms
                                    .is_none_or(|prev| now_ms.saturating_sub(prev) >= 3_600_000)
                            {
                                last_decay_business_ms = Some(now_ms);
                                if let Ok(st) = owner.run_memory_decay_maintenance(now_ms)
                                    && (st.expired > 0 || st.decayed > 0 || st.archived > 0)
                                {
                                    tracing::info!(
                                        expired = st.expired,
                                        decayed = st.decayed,
                                        archived = st.archived,
                                        "background memory lifecycle maintenance completed"
                                    );
                                }
                            }
                            // 5. Day-boundary / idle-gap windowed reflection & atom extraction (zero outbound delivery).
                            if live_mem_cfg.auto_summarize_rounds > 0
                                && snap.health.ready_for_chat
                                && Instant::now() >= next_summarize_at
                            {
                                next_summarize_at = Instant::now() + Duration::from_secs(2);
                                let sum_policy = snap.policy(Role::Summarize);
                                if let Ok(Some((inst, aud_kind, speaker, plan))) = owner
                                    .find_auto_summary_candidate_windowed(
                                        live_mem_cfg.auto_summarize_rounds,
                                        live_mem_cfg.summarize_idle_gap_ms,
                                        live_mem_cfg.summarize_split_by_day,
                                        sum_policy.allow_private,
                                    )
                                {
                                    let tz_offset_ms = owner.world_tz_offset_ms();
                                    let current_local_time = (now_ms
                                        >= silian_world::MIN_CALENDAR_TS_MS)
                                        .then(|| {
                                            silian_world::format_local_time_label(
                                                now_ms,
                                                tz_offset_ms,
                                            )
                                        });
                                    let sources: Vec<SummarizeSource> = plan
                                        .texts
                                        .iter()
                                        .enumerate()
                                        .map(|(i, text)| SummarizeSource {
                                            id: format!("e{}", i + 1),
                                            text: text.clone(),
                                            time: plan.source_times_ms.get(i).copied().and_then(
                                                |ts| {
                                                    silian_world::format_local_datetime_hm(
                                                        ts,
                                                        tz_offset_ms,
                                                    )
                                                },
                                            ),
                                        })
                                        .collect();
                                    let coverage = match (plan.first_seq, plan.last_seq) {
                                        (Some(a), Some(b)) => format!("seq[{a}..{b}]"),
                                        _ => format!("leaves[{}]", plan.leaves.len()),
                                    };
                                    let sum_in = SummarizeInput {
                                        audience_kind: aud_kind.clone(),
                                        room: plan.room.clone(),
                                        coverage,
                                        current_local_time,
                                        sources,
                                    };
                                    let ctx = CallContext {
                                        id: format!("auto-sum:{}:{}", plan.room, now_ms),
                                        deadline: now_ms.saturating_add(sum_policy.timeout_ms as i64),
                                    };
                                    match snap.summarize(&ctx, &sum_in).and_then(|r| {
                                        let _ = validate_summarize(&sum_in, &r.value)?;
                                        Ok(r)
                                    }) {
                                        Ok(res) => {
                                            summarize_backoff_ms = 0;
                                            let commit_now = clock().unwrap_or(now_ms);
                                            match owner.commit_auto_summary_with_atoms(
                                                &inst,
                                                &aud_kind,
                                                &speaker,
                                                &plan,
                                                &res.value.text,
                                                &res.value.key_facts,
                                                &res.value.topics,
                                                commit_now,
                                            ) {
                                                Ok(true) => {
                                                    tracing::info!(
                                                        room = %plan.room,
                                                        leaves = plan.leaves.len(),
                                                        atoms = res.value.key_facts.len(),
                                                        "background memory reflection summary & atoms committed"
                                                    );
                                                }
                                                Ok(false) => {}
                                                Err(e) => {
                                                    tracing::warn!(
                                                        room = %plan.room,
                                                        error = ?e,
                                                        "background summary commit failed"
                                                    );
                                                }
                                            }
                                        }
                                        Err(e) => {
                                            summarize_backoff_ms = if matches!(
                                                e,
                                                silian_kernel::ModelError::BudgetExhausted
                                            ) {
                                                60_000
                                            } else if summarize_backoff_ms == 0 {
                                                5_000
                                            } else {
                                                summarize_backoff_ms.saturating_mul(2).min(60_000)
                                            };
                                            next_summarize_at = Instant::now()
                                                + Duration::from_millis(summarize_backoff_ms);
                                            tracing::warn!(
                                                room = %plan.room,
                                                error = ?e,
                                                backoff_ms = summarize_backoff_ms,
                                                calls_used = snap.calls_used(),
                                                max_calls_per_run = snap.limits.max_calls_per_run,
                                                "background summary role call failed; backing off"
                                            );
                                        }
                                    }
                                }
                            }
                            // 6. Periodic same-domain semantic consolidation (at most 1 cluster every 6 hours).
                            if live_mem_cfg.consolidation_enabled
                                && snap.health.ready_for_chat
                                && now_ms > 0
                                && last_consolidation_business_ms
                                    .is_none_or(|prev| now_ms.saturating_sub(prev) >= 21_600_000)
                            {
                                last_consolidation_business_ms = Some(now_ms);
                                let sum_policy = snap.policy(Role::Summarize);
                                if let Ok(Some(cand)) = owner.find_consolidation_candidate(
                                    now_ms,
                                    sum_policy.allow_private,
                                ) {
                                    let tz_offset_ms = owner.world_tz_offset_ms();
                                    let current_local_time = (now_ms
                                        >= silian_world::MIN_CALENDAR_TS_MS)
                                        .then(|| {
                                            silian_world::format_local_time_label(
                                                now_ms,
                                                tz_offset_ms,
                                            )
                                        });
                                    let sources: Vec<SummarizeSource> = cand
                                        .member_texts
                                        .iter()
                                        .enumerate()
                                        .map(|(i, text)| SummarizeSource {
                                            id: format!("e{}", i + 1),
                                            text: text.clone(),
                                            time: cand
                                                .member_known_at_ms
                                                .get(i)
                                                .copied()
                                                .and_then(|ts| {
                                                    silian_world::format_local_datetime_hm(
                                                        ts,
                                                        tz_offset_ms,
                                                    )
                                                }),
                                        })
                                        .collect();
                                    let sum_in = SummarizeInput {
                                        audience_kind: if cand.scope == "group" {
                                            "group".into()
                                        } else {
                                            "private".into()
                                        },
                                        room: cand.room.clone(),
                                        coverage: format!("consolidate[{}]", cand.member_refs.len()),
                                        current_local_time,
                                        sources,
                                    };
                                    let ctx = CallContext {
                                        id: format!("consolidate:{}:{}", cand.room, now_ms),
                                        deadline: now_ms.saturating_add(sum_policy.timeout_ms as i64),
                                    };
                                    if let Ok(res) = snap.summarize(&ctx, &sum_in).and_then(|r| {
                                        let _ = validate_summarize(&sum_in, &r.value)?;
                                        Ok(r)
                                    }) {
                                        let commit_now = clock().unwrap_or(now_ms);
                                        if let Ok(Some(merged_id)) = owner.commit_consolidation(
                                            &cand,
                                            &res.value.text,
                                            &res.value.topics,
                                            commit_now,
                                        ) {
                                            tracing::info!(
                                                room = %cand.room,
                                                merged_id = %merged_id,
                                                members = cand.member_refs.len(),
                                                "background same-domain memory consolidation completed"
                                            );
                                        }
                                    }
                                }
                            }
                        }
                    }
                    let next_wake = match (owner.next_due(), owner.next_inbox_wake()) {
                        (Ok(Some(a)), Ok(Some(b))) => Some(a.min(b)),
                        (Ok(a), Ok(b)) => a.or(b),
                        (Ok(a), Err(_)) => a,
                        (Err(_), Ok(b)) => b,
                        _ => None,
                    };
                    let timeout = match (clock(), next_wake) {
                        (Ok(t), Some(due)) if due <= t => Duration::from_millis(5),
                        (Ok(t), Some(due)) => Duration::from_millis(((due - t) as u64).min(500)),
                        _ => Duration::from_millis(500),
                    };
                    if matches!(
                        wait.recv_timeout(timeout),
                        Err(mpsc::RecvTimeoutError::Disconnected)
                    ) {
                        break;
                    }
                }
                if let Ok(mut g) = bg_inbound_waiters.lock() {
                    g.clear();
                }
            })?;
        start.recv()??;
        plugin_manager.start_all();
        Ok(Self {
            store,
            wake: Some(wake),
            wake_slot,
            worker: Some(worker),
            local_embedder_fallback,
            tool_registry,
            tool_meta,
            vision_meta,
            world_life_meta,
            runtime_settings_meta,
            hub,
            provider_mutation_lock,
            channel_control,
            knowledge,
            plugin_manager,
            log_dir,
        })
    }

    pub fn store(&self) -> &Arc<Store> {
        &self.store
    }

    pub fn hub(&self) -> &Arc<ProviderHub> {
        &self.hub
    }

    pub fn knowledge(&self) -> Arc<knowledge::KnowledgeService> {
        self.knowledge.clone()
    }

    pub fn plugin_manager(&self) -> &Arc<plugin_manager::PluginManager> {
        &self.plugin_manager
    }

    pub fn tool_registry(&self) -> &Arc<ToolRegistry> {
        &self.tool_registry
    }

    pub fn attach_channel_control(&self, ctrl: Arc<dyn ChannelControl>) {
        let proxy = ChannelProxyConfig::from(&self.hub.snapshot().network);
        ctrl.update_network_proxy(&proxy);
        if let Ok(mut guard) = self.channel_control.lock() {
            *guard = Some(ctrl);
        }
    }

    pub fn channel_descriptor(&self) -> Option<ChannelDescriptor> {
        self.channel_control
            .lock()
            .ok()
            .and_then(|g| g.as_ref().map(|c| c.descriptor()))
    }

    /// Populate startup-locked metadata (never secrets) for `GET /api/admin/runtime-settings`.
    pub fn set_runtime_settings_locked_meta(
        &self,
        onebot: Option<LockedOneBotMeta>,
        logging: Option<LockedLoggingMeta>,
    ) {
        if let Some(ob) = onebot
            && let Ok(mut g) = self.runtime_settings_meta.locked_onebot.lock()
        {
            *g = ob;
        }
        if let Some(lg) = logging
            && let Ok(mut g) = self.runtime_settings_meta.locked_logging.lock()
        {
            *g = lg;
        }
    }

    fn trigger_group_refresh_if_attached(&self, group_id: &str) -> bool {
        self.channel_control
            .lock()
            .ok()
            .and_then(|g| g.as_ref().map(|c| c.trigger_group_member_refresh(group_id)))
            .unwrap_or(false)
    }
}

fn wall_now() -> Result<i64, Error> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|_| Error::Unavailable)?
        .as_millis()
        .try_into()
        .map_err(|_| Error::Unavailable)
}

fn business_now(store: &Store) -> Result<i64, Error> {
    if let Some(v) = store.virtual_clock()? {
        Ok(v)
    } else {
        wall_now()
    }
}

impl Sessions for Runtime {
    fn issue(&self, actor: ActorId) -> Result<Session, Error> {
        self.store.issue(actor)
    }
    fn conversations(&self, token: &str) -> Result<Vec<Conversation>, Error> {
        self.store.conversations(token, business_now(&self.store)?)
    }
    fn events(&self, token: &str, id: &ConversationId, after: i64) -> Result<Vec<Event>, Error> {
        self.store
            .events(token, id, after, business_now(&self.store)?)
    }
    fn receive(&self, token: &str, id: ConversationId, message: Message) -> Result<InputId, Error> {
        silian_kernel::validate(&message)?;
        let input = self
            .store
            .receive(token, id, message, business_now(&self.store)?)?;
        if let Some(wake) = &self.wake {
            let _ = wake.send(());
        }
        Ok(input)
    }
    fn advance_clock(&self, now: i64) -> Result<Option<i64>, Error> {
        let next = self.store.advance_virtual_clock(now)?;
        if let Some(wake) = &self.wake {
            let _ = wake.send(());
        }
        Ok(next)
    }
    fn current_clock(&self) -> Result<i64, Error> {
        business_now(&self.store)
    }
}

impl ChannelIngress for Runtime {
    fn receive_platform(&self, origin: &Origin, msg: PlatformMessage) -> Result<Ingress, Error> {
        let now = business_now(&self.store)?;
        let res = self.store.receive_platform(origin, msg, now)?;
        if matches!(res, Ingress::Accepted(_))
            && let Some(wake) = &self.wake
        {
            let _ = wake.send(());
        }
        Ok(res)
    }

    fn handle_notice(&self, origin: &Origin, notice: PlatformNotice) -> Result<(), Error> {
        let now = business_now(&self.store)?;
        let should_wake = matches!(notice, PlatformNotice::InputStatus { .. });
        let res = self.store.handle_platform_notice(origin, notice, now);
        if res.is_ok()
            && should_wake
            && let Some(wake) = &self.wake
        {
            let _ = wake.send(());
        }
        res
    }
}

impl OneBotPort for Runtime {
    fn current_generation(&self, route: &Route) -> Result<u64, Error> {
        self.store.current_generation(route)
    }
    fn enabled_groups(&self, route: &Route) -> Result<Vec<String>, Error> {
        self.store.enabled_groups(route)
    }
    fn is_group_membership_ready(&self, route: &Route, group_id: &str) -> bool {
        self.store.is_group_membership_ready(route, group_id)
    }
    fn is_group_metadata_known(&self, route: &Route, group_id: &str) -> bool {
        self.store.has_group_name(route, group_id)
    }
    fn upsert_group_metadata(
        &self,
        route: &Route,
        group_id: &str,
        group_name: &str,
        member_count: Option<u32>,
        updated_by: &str,
        at_ms: i64,
    ) -> Result<(), Error> {
        self.store.upsert_group_metadata(
            route,
            group_id,
            group_name,
            member_count,
            updated_by,
            at_ms,
        )
    }
    fn on_connection_ready(&self, origin: &Origin, at_ms: i64) -> Result<(), Error> {
        self.store.on_connection_ready(origin, at_ms)
    }
    fn on_connection_closed(&self, origin: &Origin, at_ms: i64, reason: &str) -> Result<(), Error> {
        self.store.on_connection_closed(origin, at_ms, reason)
    }
    fn on_heartbeat(&self, origin: &Origin, at_ms: i64) -> Result<(), Error> {
        self.store.on_heartbeat(origin, at_ms)
    }
    fn on_receive_gap(&self, origin: &Origin, at_ms: i64, reason: &str) -> Result<(), Error> {
        self.store.on_receive_gap(origin, at_ms, reason)
    }
    fn sync_group_members(
        &self,
        origin: &Origin,
        group_id: &str,
        members: &[String],
        at_ms: i64,
    ) -> Result<(), Error> {
        self.store
            .sync_group_members(origin, group_id, members, at_ms)?;
        if let Some(wake) = &self.wake {
            let _ = wake.send(());
        }
        Ok(())
    }
    fn sync_group_members_detailed(
        &self,
        origin: &Origin,
        group_id: &str,
        members: &[GroupMemberInfo],
        at_ms: i64,
    ) -> Result<(), Error> {
        self.store
            .sync_group_members_detailed(origin, group_id, members, at_ms)?;
        if let Some(wake) = &self.wake {
            let _ = wake.send(());
        }
        Ok(())
    }
    fn invalidate_group_members(
        &self,
        origin: &Origin,
        group_id: &str,
        at_ms: i64,
    ) -> Result<(), Error> {
        self.store.invalidate_group_members(origin, group_id, at_ms)
    }
    fn claim_outbound(
        &self,
        origin: &Origin,
        at_ms: i64,
    ) -> Result<Option<OutboundAttempt>, Error> {
        self.store.claim_outbound_for_origin(origin, at_ms)
    }
    fn prepare_outbound(
        &self,
        origin: &Origin,
        action: &str,
        number: i64,
        echo: &str,
        at_ms: i64,
    ) -> Result<Option<OutboundDispatch>, Error> {
        self.store
            .prepare_outbound_for_origin(origin, action, number, echo, at_ms)
    }
    fn prepare_outbound_part(
        &self,
        origin: &Origin,
        action: &str,
        part_index: Option<u32>,
        number: i64,
        echo: &str,
        at_ms: i64,
    ) -> Result<Option<OutboundDispatch>, Error> {
        self.store
            .prepare_outbound_part_for_origin(origin, action, part_index, number, echo, at_ms)
    }
    fn settle_outbound(
        &self,
        origin: &Origin,
        echo: &str,
        receipt: OutboundReceipt,
        at_ms: i64,
    ) -> Result<(), Error> {
        self.store
            .settle_outbound_by_echo(origin, echo, receipt, at_ms)
    }
    fn record_anomaly(
        &self,
        route: &Route,
        generation: u64,
        kind: &str,
        detail: &str,
        at_ms: i64,
    ) -> Result<(), Error> {
        self.store
            .record_anomaly(route, generation, kind, detail, at_ms)
    }
}

impl AdminPort for Runtime {
    fn healthz(&self) -> serde_json::Value {
        let live_conn = self
            .channel_control
            .lock()
            .ok()
            .and_then(|g| g.as_ref().map(|c| c.connection_snapshot()));
        let health = self.hub.snapshot().health.clone();
        match live_conn {
            Some(c) => serde_json::json!({
                "ok": true,
                "schema_version": health.schema_version,
                "providers_configured": health.providers_configured,
                "ready_for_chat": health.ready_for_chat,
                "degraded": health.degraded,
                "master_key_status": health.master_key_status,
                "degraded_reasons": health.degraded_reasons,
                "instance": c.instance,
                "connected": c.connected,
                "peer_online": c.peer_online,
                "generation": c.generation,
            }),
            None => serde_json::json!({
                "ok": true,
                "schema_version": health.schema_version,
                "providers_configured": health.providers_configured,
                "ready_for_chat": health.ready_for_chat,
                "degraded": health.degraded,
                "master_key_status": health.master_key_status,
                "degraded_reasons": health.degraded_reasons,
                "connected": false,
                "peer_online": false,
                "generation": 0,
            }),
        }
    }

    fn health_summary(&self) -> HubHealthSummary {
        self.hub.snapshot().health.clone()
    }

    fn overview(&self) -> Result<serde_json::Value, Error> {
        let mut data = self.store.admin_overview_data()?;
        let live_conn = self
            .channel_control
            .lock()
            .ok()
            .and_then(|g| g.as_ref().map(|c| c.connection_snapshot()));
        let snap = self.hub.snapshot();
        let mut providers_summary = snap.startup_summary();
        if let Some(obj) = providers_summary.as_object_mut() {
            let eff_emb = snap
                .embedding
                .as_deref()
                .or(self.local_embedder_fallback.as_deref());
            obj.insert(
                "embedding".into(),
                match eff_emb {
                    Some(e) => serde_json::json!({
                        "enabled": true,
                        "model": e.model(),
                        "dimension": e.dimension(),
                        "allow_private": e.allows_private(),
                        "fingerprint": e.fingerprint(),
                    }),
                    None => serde_json::json!({ "enabled": false }),
                },
            );
            obj.insert(
                "rerank".into(),
                match &snap.rerank {
                    Some(r) => serde_json::json!({
                        "enabled": true,
                        "model": r.model(),
                        "top_n": r.top_n(),
                        "allow_private": r.allows_private(),
                    }),
                    None => serde_json::json!({ "enabled": false }),
                },
            );
            let tool_names: Vec<String> = self
                .tool_registry
                .all_specs()
                .into_iter()
                .map(|s| s.name)
                .collect();
            obj.insert(
                "tools".into(),
                serde_json::json!({
                    "registered": tool_names,
                    "runtime": self.tool_meta.runtime_json(),
                }),
            );
        }
        if let Some(obj) = data.as_object_mut() {
            obj.insert("providers".into(), providers_summary);
            obj.insert("live_connection".into(), serde_json::json!(live_conn));
            obj.insert(
                "logging".into(),
                serde_json::json!({
                    "file_enabled": self.log_dir.is_some(),
                }),
            );
        }
        Ok(data)
    }

    fn logs(&self, query: &AdminLogQuery) -> Result<serde_json::Value, Error> {
        Ok(logging::read_filtered_logs(self.log_dir.as_deref(), query))
    }

    fn audits(&self, query: &AdminAuditQuery) -> Result<serde_json::Value, Error> {
        self.store.admin_list_audits(query)
    }

    fn anomalies(&self, limit: usize) -> Result<serde_json::Value, Error> {
        self.store.admin_list_anomalies(limit)
    }

    fn deliveries(&self, state: Option<&str>, limit: usize) -> Result<serde_json::Value, Error> {
        self.store.admin_list_deliveries(state, limit)
    }

    fn access_snapshot(&self) -> Result<serde_json::Value, Error> {
        let now = business_now(&self.store)?;
        self.store.admin_access_snapshot(now)
    }

    fn patch_access_policy(&self, patch: &AccessPolicyPatch) -> Result<serde_json::Value, Error> {
        let now = business_now(&self.store)?;
        tracing::info!(
            operator = "admin",
            action = "patch_access_policy",
            private_chat_enabled = ?patch.private_chat_enabled,
            auto_record_pending = ?patch.auto_record_pending,
            "admin updated access policy"
        );
        self.store.admin_patch_access_policy(patch, now)
    }

    fn add_owner(&self, user_id: &str) -> Result<serde_json::Value, Error> {
        let now = business_now(&self.store)?;
        tracing::info!(
            operator = "admin",
            action = "add_owner",
            audit_target = user_id,
            "admin added owner"
        );
        self.store.admin_add_owner(user_id, now)
    }

    fn remove_owner(&self, user_id: &str) -> Result<serde_json::Value, Error> {
        let now = business_now(&self.store)?;
        tracing::info!(
            operator = "admin",
            action = "remove_owner",
            audit_target = user_id,
            "admin removed owner"
        );
        self.store.admin_remove_owner(user_id, now)
    }

    fn upsert_private_allow(&self, req: &PrivateAllowUpsert) -> Result<serde_json::Value, Error> {
        let now = business_now(&self.store)?;
        tracing::info!(
            operator = "admin",
            action = "upsert_private_allow",
            audit_target = %req.user_id,
            feature = %req.feature,
            enabled = req.enabled,
            "admin updated private allowlist"
        );
        self.store.admin_upsert_private_allow(req, now)
    }

    fn remove_private_allow(
        &self,
        user_id: &str,
        feature: &str,
    ) -> Result<serde_json::Value, Error> {
        let now = business_now(&self.store)?;
        tracing::info!(
            operator = "admin",
            action = "remove_private_allow",
            audit_target = user_id,
            feature,
            "admin revoked private allowlist"
        );
        self.store.admin_remove_private_allow(user_id, feature, now)
    }

    fn upsert_group_allow(&self, req: &GroupAllowUpsert) -> Result<serde_json::Value, Error> {
        let now = business_now(&self.store)?;
        let (snap, refresh_gid) = self.store.admin_upsert_group_allow(req, now)?;
        let refreshed = refresh_gid
            .as_deref()
            .is_some_and(|gid| self.trigger_group_refresh_if_attached(gid));
        tracing::info!(
            operator = "admin",
            action = "upsert_group_allow",
            audit_target = %req.group_id,
            enabled = req.enabled,
            refreshed,
            "admin updated group allowlist"
        );
        Ok(snap)
    }

    fn patch_group_allow(
        &self,
        group_id: &str,
        patch: &GroupAllowPatch,
    ) -> Result<serde_json::Value, Error> {
        let now = business_now(&self.store)?;
        let (snap, refresh_gid) = self.store.admin_patch_group_allow(group_id, patch, now)?;
        if let Some(gid) = refresh_gid {
            let _ = self.trigger_group_refresh_if_attached(&gid);
        }
        tracing::info!(
            operator = "admin",
            action = "patch_group_allow",
            audit_target = group_id,
            "admin patched group policy"
        );
        Ok(snap)
    }

    fn remove_group_allow(&self, group_id: &str) -> Result<serde_json::Value, Error> {
        let now = business_now(&self.store)?;
        tracing::info!(
            operator = "admin",
            action = "remove_group_allow",
            audit_target = group_id,
            "admin revoked group allowlist"
        );
        self.store.admin_remove_group_allow(group_id, now)
    }

    fn refresh_group_members(&self, group_id: &str) -> Result<serde_json::Value, Error> {
        let dispatched = self.trigger_group_refresh_if_attached(group_id);
        tracing::info!(
            operator = "admin",
            action = "refresh_group_members",
            audit_target = group_id,
            dispatched,
            "admin requested group member refresh"
        );
        Ok(serde_json::json!({ "ok": true, "group_id": group_id, "dispatched": dispatched }))
    }

    fn approve_access_request(
        &self,
        peer_kind: &str,
        peer_id: &str,
    ) -> Result<serde_json::Value, Error> {
        let now = business_now(&self.store)?;
        let (snap, refresh_gid) = self
            .store
            .admin_approve_access_request(peer_kind, peer_id, now)?;
        let refreshed = refresh_gid
            .as_deref()
            .is_some_and(|gid| self.trigger_group_refresh_if_attached(gid));
        tracing::info!(
            operator = "admin",
            action = "approve_access_request",
            peer_kind,
            audit_target = peer_id,
            refreshed,
            "admin approved access request"
        );
        Ok(snap)
    }

    fn ignore_access_request(
        &self,
        peer_kind: &str,
        peer_id: &str,
    ) -> Result<serde_json::Value, Error> {
        let now = business_now(&self.store)?;
        tracing::info!(
            operator = "admin",
            action = "ignore_access_request",
            peer_kind,
            audit_target = peer_id,
            "admin ignored access request"
        );
        self.store
            .admin_ignore_access_request(peer_kind, peer_id, now)
    }

    fn safety_actors(&self) -> Result<serde_json::Value, Error> {
        let now = business_now(&self.store)?;
        self.store.admin_list_safety_actors(now)
    }

    fn block_safety_actor(&self, req: &ActorSafetyBlockReq) -> Result<serde_json::Value, Error> {
        let now = business_now(&self.store)?;
        tracing::info!(
            operator = "admin",
            action = "block_safety_actor",
            audit_target = %req.actor_id,
            blocked = req.blocked,
            "admin updated actor safety status"
        );
        self.store.admin_block_safety_actor(req, now)
    }

    fn clear_safety_actor(&self, actor_id: &str) -> Result<serde_json::Value, Error> {
        let now = business_now(&self.store)?;
        tracing::info!(
            operator = "admin",
            action = "clear_safety_actor",
            audit_target = actor_id,
            "admin cleared actor safety status"
        );
        self.store.admin_clear_safety_actor(actor_id, now)
    }

    fn get_persona(&self) -> Result<serde_json::Value, Error> {
        self.store.admin_get_persona()
    }

    fn update_persona(&self, payload: &serde_json::Value) -> Result<serde_json::Value, Error> {
        let now = business_now(&self.store)?;
        tracing::info!(
            operator = "admin",
            action = "update_persona",
            "admin updated persona profile"
        );
        self.store.admin_update_persona(payload, now)
    }

    fn preview_persona(&self, payload: &serde_json::Value) -> Result<serde_json::Value, Error> {
        let now = business_now(&self.store)?;
        self.store.admin_preview_persona(payload, now)
    }

    fn list_worldbook(&self) -> Result<serde_json::Value, Error> {
        self.store.admin_list_worldbook()
    }

    fn upsert_worldbook(&self, payload: &serde_json::Value) -> Result<serde_json::Value, Error> {
        let now = business_now(&self.store)?;
        tracing::info!(
            operator = "admin",
            action = "upsert_worldbook",
            "admin upserted worldbook entry"
        );
        self.store.admin_upsert_worldbook(payload, now)
    }

    fn patch_worldbook(
        &self,
        id: &str,
        payload: &serde_json::Value,
    ) -> Result<serde_json::Value, Error> {
        let now = business_now(&self.store)?;
        tracing::info!(
            operator = "admin",
            action = "patch_worldbook",
            audit_target = id,
            "admin patched worldbook entry"
        );
        self.store.admin_patch_worldbook(id, payload, now)
    }

    fn memory_sources(&self, query: &AdminMemoryQuery) -> Result<serde_json::Value, Error> {
        self.store.admin_memory_sources(query)
    }

    fn memory_summaries(
        &self,
        room: Option<&str>,
        limit: usize,
    ) -> Result<serde_json::Value, Error> {
        self.store.admin_memory_summaries(room, limit)
    }

    fn memory_relations(&self, q: Option<&str>, limit: usize) -> Result<serde_json::Value, Error> {
        self.store.admin_memory_relations(q, limit)
    }

    fn memory_stats(&self) -> Result<serde_json::Value, Error> {
        self.store.admin_memory_stats()
    }

    fn memory_reindex(&self) -> Result<serde_json::Value, Error> {
        let snap = self.hub.snapshot();
        let Some(emb) = snap
            .embedding
            .as_deref()
            .or(self.local_embedder_fallback.as_deref())
        else {
            return Err(Error::Unavailable);
        };
        let indexed = self.store.reindex_memory(emb)?;
        let pruned = self.store.prune_stale_memory_vectors().unwrap_or(0);
        tracing::info!(
            operator = "admin",
            action = "memory_reindex",
            indexed,
            pruned,
            "admin triggered memory vector reindex"
        );
        Ok(serde_json::json!({ "ok": true, "indexed": indexed, "pruned": pruned }))
    }

    fn memory_forget(&self, req: &AdminMemoryForgetReq) -> Result<serde_json::Value, Error> {
        let now = business_now(&self.store)?;
        tracing::info!(
            operator = "admin",
            action = "memory_forget",
            audit_target = %req.id,
            "admin forgot memory source"
        );
        self.store.admin_memory_forget(req, now)
    }

    fn memory_correct(&self, req: &AdminMemoryCorrectReq) -> Result<serde_json::Value, Error> {
        let now = business_now(&self.store)?;
        tracing::info!(
            operator = "admin",
            action = "memory_correct",
            audit_target = %req.id,
            "admin corrected memory source"
        );
        self.store.admin_memory_correct(req, now)
    }

    fn memory_archive(&self, req: &AdminMemoryTargetReq) -> Result<serde_json::Value, Error> {
        let now = business_now(&self.store)?;
        tracing::info!(
            operator = "admin",
            action = "memory_archive",
            audit_target = %req.id,
            "admin archived memory source"
        );
        self.store.admin_memory_archive(req, now)
    }

    fn memory_restore(&self, req: &AdminMemoryTargetReq) -> Result<serde_json::Value, Error> {
        let now = business_now(&self.store)?;
        tracing::info!(
            operator = "admin",
            action = "memory_restore",
            audit_target = %req.id,
            "admin restored memory source"
        );
        self.store.admin_memory_restore(req, now)
    }

    fn memory_pin(&self, req: &AdminMemoryPinReq) -> Result<serde_json::Value, Error> {
        let now = business_now(&self.store)?;
        tracing::info!(
            operator = "admin",
            action = "memory_pin",
            audit_target = %req.id,
            pinned = req.pinned,
            "admin toggled memory pin"
        );
        self.store.admin_memory_pin(req, now)
    }

    fn memory_index_status(&self) -> Result<serde_json::Value, Error> {
        self.store.memory_status_report()
    }

    fn memory_reindex_fts(&self) -> Result<serde_json::Value, Error> {
        let now = business_now(&self.store)?;
        let (docs, graph) = self.store.rebuild_fts_all(now)?;
        tracing::info!(
            operator = "admin",
            action = "memory_reindex_fts",
            docs,
            graph,
            "admin rebuilt FTS5 indices"
        );
        Ok(serde_json::json!({ "ok": true, "fts_rows": docs, "graph_fts_rows": graph }))
    }

    fn memory_graph(&self, q: Option<&str>, limit: usize) -> Result<serde_json::Value, Error> {
        self.store.admin_memory_graph(q, limit)
    }

    fn social_states(&self) -> Result<serde_json::Value, Error> {
        self.store.admin_social_states()
    }

    fn social_bindings(&self) -> Result<serde_json::Value, Error> {
        self.store.admin_social_bindings()
    }

    fn upsert_social_binding(&self, req: &SocialBindingUpsert) -> Result<serde_json::Value, Error> {
        let now = business_now(&self.store)?;
        tracing::info!(
            operator = "admin",
            action = "upsert_social_binding",
            audit_target = %req.actor,
            "admin updated social binding"
        );
        self.store.admin_upsert_social_binding(req, now)
    }

    fn delete_social_binding(&self, actor: &str) -> Result<serde_json::Value, Error> {
        let now = business_now(&self.store)?;
        tracing::info!(
            operator = "admin",
            action = "delete_social_binding",
            audit_target = actor,
            "admin deleted social binding"
        );
        self.store.admin_delete_social_binding(actor, now)
    }

    fn upsert_social_baseline(
        &self,
        req: &SocialBaselineUpsert,
    ) -> Result<serde_json::Value, Error> {
        let now = business_now(&self.store)?;
        tracing::info!(
            operator = "admin",
            action = "upsert_social_baseline",
            audit_target = %req.person_id,
            "admin updated social baseline"
        );
        self.store.admin_upsert_social_baseline(req, now)
    }

    fn social_observations(
        &self,
        person_id: Option<&str>,
        limit: usize,
    ) -> Result<serde_json::Value, Error> {
        self.store.admin_social_observations(person_id, limit)
    }

    fn social_observations_filtered(
        &self,
        filter: &SocialObservationsFilter,
    ) -> Result<serde_json::Value, Error> {
        self.store.admin_social_observations_filtered(filter)
    }

    fn retract_social_observation(&self, id: &str) -> Result<serde_json::Value, Error> {
        let now = business_now(&self.store)?;
        tracing::info!(
            operator = "admin",
            action = "retract_social_observation",
            audit_target = id,
            "admin retracted social observation"
        );
        self.store.admin_retract_social_observation(id, now)
    }

    fn world_overview(&self) -> Result<serde_json::Value, Error> {
        let now = business_now(&self.store)?;
        self.store.admin_world_overview(now)
    }

    fn create_world_activity(&self, req: &WorldActivityCreate) -> Result<serde_json::Value, Error> {
        let now = business_now(&self.store)?;
        tracing::info!(
            operator = "admin",
            action = "create_world_activity",
            audit_target = %req.id,
            "admin created world activity"
        );
        self.store.admin_create_world_activity(req, now)
    }

    fn pause_world_activity(&self, id: &str) -> Result<serde_json::Value, Error> {
        let now = business_now(&self.store)?;
        tracing::info!(
            operator = "admin",
            action = "pause_world_activity",
            audit_target = id,
            "admin paused activity"
        );
        self.store.admin_pause_world_activity(id, now)
    }

    fn resume_world_activity(&self, id: &str) -> Result<serde_json::Value, Error> {
        let now = business_now(&self.store)?;
        tracing::info!(
            operator = "admin",
            action = "resume_world_activity",
            audit_target = id,
            "admin resumed activity"
        );
        self.store.admin_resume_world_activity(id, now)
    }

    fn world_commitments(&self) -> Result<serde_json::Value, Error> {
        self.store.admin_world_commitments()
    }

    fn world_events(&self, limit: usize) -> Result<serde_json::Value, Error> {
        self.store.admin_world_events(limit)
    }

    fn update_proactive(&self, req: &ProactiveConfigUpdate) -> Result<serde_json::Value, Error> {
        let now = business_now(&self.store)?;
        tracing::info!(
            operator = "admin",
            action = "update_proactive",
            mode = %req.mode,
            "admin updated proactive config"
        );
        self.store.admin_update_proactive(req, now)
    }

    fn get_segmented_reply_config(&self) -> Result<serde_json::Value, Error> {
        self.store.admin_get_segmented_reply_config()
    }

    fn update_segmented_reply_config(
        &self,
        cfg: &SegmentedReplyConfig,
    ) -> Result<serde_json::Value, Error> {
        let now = business_now(&self.store)?;
        tracing::info!(
            operator = "admin",
            action = "update_segmented_reply_config",
            enabled = cfg.enabled,
            max_segments = cfg.max_segments,
            "admin updated segmented reply config"
        );
        self.store.admin_update_segmented_reply_config(cfg, now)
    }

    fn preview_segmented_reply(
        &self,
        req: &SegmentedReplyPreviewReq,
    ) -> Result<serde_json::Value, Error> {
        self.store.admin_preview_segmented_reply(req)
    }

    fn get_global_social_config(&self) -> Result<serde_json::Value, Error> {
        self.store.admin_get_global_social_config()
    }

    fn update_global_social_config(
        &self,
        cfg: &GlobalSocialConfig,
    ) -> Result<serde_json::Value, Error> {
        let now = business_now(&self.store)?;
        tracing::info!(
            operator = "admin",
            action = "update_global_social_config",
            group_to_private = cfg.group_to_private_enabled,
            private_to_group_deliberate = cfg.private_to_group_deliberate_enabled,
            shareable_profile_in_group = cfg.shareable_profile_in_group_enabled,
            "admin updated global social config"
        );
        self.store.admin_update_global_social_config(cfg, now)
    }

    fn social_disclosures(&self, query: &AdminDisclosureQuery) -> Result<serde_json::Value, Error> {
        self.store.admin_social_disclosures(query)
    }

    fn upsert_memory_disclosure(
        &self,
        req: &MemoryDisclosureUpsert,
    ) -> Result<serde_json::Value, Error> {
        let now = business_now(&self.store)?;
        tracing::info!(
            operator = "admin",
            action = "upsert_memory_disclosure",
            audit_target = %req.id,
            level = req.disclosure_level.as_str(),
            "admin updated memory disclosure level"
        );
        self.store.admin_upsert_memory_disclosure(req, now)
    }

    fn tool_registry_summary(&self) -> Result<serde_json::Value, Error> {
        let (cfg, updated_at, updated_by) = self.store.load_tools_config_public()?;
        let tools: Vec<serde_json::Value> = self
            .tool_registry
            .all_specs()
            .into_iter()
            .map(|s| {
                serde_json::json!({
                    "name": s.name,
                    "description": s.description,
                    "side_effect": s.side_effect.as_str(),
                    "allow_private_input": s.allow_private_input,
                    "requires_feature": s.requires_feature,
                    "mcp_server": s.mcp_server,
                })
            })
            .collect();
        Ok(serde_json::json!({
            "tools": tools,
            "config": cfg,
            "updated_at": updated_at,
            "updated_by": updated_by,
            "runtime": self.tool_meta.runtime_json(),
        }))
    }

    fn get_tool_config(&self) -> Result<serde_json::Value, Error> {
        let (cfg, updated_at, updated_by) = self.store.load_tools_config_public()?;
        Ok(serde_json::json!({
            "config": cfg,
            "updated_at": updated_at,
            "updated_by": updated_by,
            "runtime": self.tool_meta.runtime_json(),
        }))
    }

    fn update_tool_config(&self, cfg: &ToolConfig) -> Result<serde_json::Value, Error> {
        let now = business_now(&self.store)?;
        tracing::info!(
            operator = "admin",
            action = "update_tool_config",
            enabled = cfg.enabled,
            web_search_enabled = cfg.web_search.enabled,
            "admin updated tool runtime config"
        );
        let mut res = self.store.admin_update_tools_config(
            cfg,
            Some(&self.tool_meta.locked_endpoint),
            Some(&self.tool_meta.locked_api_key_env),
            now,
        )?;
        if let Some(obj) = res.as_object_mut() {
            obj.insert("runtime".into(), self.tool_meta.runtime_json());
        }
        Ok(res)
    }

    fn tool_audits(&self, query: &ToolAuditQuery) -> Result<serde_json::Value, Error> {
        self.store.admin_tool_audits(query)
    }

    fn get_vision_overview(&self) -> Result<serde_json::Value, Error> {
        self.store
            .admin_get_vision_overview(self.vision_meta.runtime_json())
    }

    fn update_vision_config(&self, cfg: &VisionConfig) -> Result<serde_json::Value, Error> {
        let now = business_now(&self.store)?;
        tracing::info!(
            operator = "admin",
            action = "update_vision_config",
            enabled = cfg.enabled,
            dhash_enabled = cfg.dhash_enabled,
            dhash_max_distance = cfg.dhash_max_distance,
            "admin updated vision runtime config"
        );
        self.store.admin_update_vision_config(
            cfg,
            &self.vision_meta.locked_local_roots,
            self.vision_meta.locked_allow_remote_url_fetch,
            self.vision_meta.runtime_json(),
            now,
        )
    }

    fn vision_assets(&self, query: &AdminVisionAssetsQuery) -> Result<serde_json::Value, Error> {
        self.store.admin_vision_assets(query)
    }

    fn delete_vision_asset(&self, asset_id: &str) -> Result<serde_json::Value, Error> {
        let now = business_now(&self.store)?;
        tracing::info!(
            operator = "admin",
            action = "delete_vision_asset",
            asset_id,
            "admin purged media asset cache entry"
        );
        self.store.admin_delete_vision_asset(asset_id, now)
    }

    fn vision_audits(&self, query: &AdminVisionAuditsQuery) -> Result<serde_json::Value, Error> {
        self.store.admin_vision_audits(query)
    }

    fn get_world_life_overview(&self) -> Result<serde_json::Value, Error> {
        let now = business_now(&self.store)?;
        self.store.admin_world_life_overview(now)
    }

    fn update_world_life_config(&self, cfg: &WorldLifeConfig) -> Result<serde_json::Value, Error> {
        let now = business_now(&self.store)?;
        tracing::info!(
            operator = "admin",
            action = "update_world_life_config",
            enabled = cfg.enabled,
            presence_delay = cfg.presence_delay_enabled,
            "admin updated world_life config"
        );
        self.store.admin_update_world_life_config(
            cfg,
            self.world_life_meta.locked_map_path.as_deref(),
            self.world_life_meta.locked_profile_path.as_deref(),
            &self.world_life_meta.locked_weather_endpoint,
            self.world_life_meta.locked_allow_private,
            now,
        )
    }

    fn wake_world_life_pending(
        &self,
        req: &AdminWorldLifeWakeReq,
    ) -> Result<serde_json::Value, Error> {
        let now = business_now(&self.store)?;
        let res = self.store.admin_wake_world_life_pending(req, now)?;
        if let Some(wake) = &self.wake {
            let _ = wake.send(());
        }
        Ok(res)
    }

    fn acquire_external_activity_lock(
        &self,
        req: &ExternalActivityLockReq,
    ) -> Result<serde_json::Value, Error> {
        let now = business_now(&self.store)?;
        tracing::info!(
            operator = "admin",
            action = "acquire_external_activity_lock",
            lock_id = %req.lock_id,
            title = %req.title,
            interruptibility = %req.interruptibility,
            "external activity lock acquired"
        );
        self.store.admin_acquire_external_activity_lock(req, now)
    }

    fn release_external_activity_lock(&self, lock_id: &str) -> Result<serde_json::Value, Error> {
        let now = business_now(&self.store)?;
        let res = self
            .store
            .admin_release_external_activity_lock(lock_id, now)?;
        if let Some(wake) = &self.wake {
            let _ = wake.send(());
        }
        Ok(res)
    }

    fn list_shared_world_events(
        &self,
        query: &SharedWorldEventsQuery,
    ) -> Result<serde_json::Value, Error> {
        self.store.admin_list_shared_world_events(query)
    }

    fn import_shared_world_events(
        &self,
        req: &SharedWorldEventsImportReq,
    ) -> Result<serde_json::Value, Error> {
        let now = business_now(&self.store)?;
        self.store.admin_import_shared_world_events(req, now)
    }

    fn get_proactive_companion_overview(&self) -> Result<serde_json::Value, Error> {
        let now = business_now(&self.store)?;
        self.store.admin_proactive_companion_overview(now)
    }

    fn update_proactive_companion_config(
        &self,
        cfg: &ProactiveCompanionConfig,
    ) -> Result<serde_json::Value, Error> {
        let now = business_now(&self.store)?;
        tracing::info!(
            operator = "admin",
            action = "update_proactive_companion_config",
            enabled = cfg.enabled,
            mode = %cfg.mode,
            peer_count = cfg.allowed_private_peers.len(),
            "admin updated proactive companion config"
        );
        self.store.admin_update_proactive_companion_config(cfg, now)
    }

    fn create_proactive_candidate(
        &self,
        req: &ProactiveCandidateCreateReq,
    ) -> Result<serde_json::Value, Error> {
        let now = business_now(&self.store)?;
        self.store.admin_create_proactive_candidate(req, now)
    }

    fn step_proactive_companion_now(&self) -> Result<serde_json::Value, Error> {
        let now = business_now(&self.store)?;
        let scanned = self.store.scan_proactive_sources(now)?;
        let snap = self.hub.snapshot();
        let out = self
            .store
            .step_proactive_companion_once(snap.as_ref(), now)?;
        Ok(serde_json::json!({
            "scanned": scanned,
            "processed": out.processed,
            "candidate_id": out.candidate_id,
            "state": out.state,
            "action_id": out.action_id,
            "reason": out.reason,
            "at": now,
        }))
    }

    fn cancel_proactive_candidate(&self, candidate_id: &str) -> Result<serde_json::Value, Error> {
        let now = business_now(&self.store)?;
        self.store
            .admin_cancel_proactive_candidate(candidate_id, now)
    }

    fn get_channel_admin_overview(&self) -> Result<serde_json::Value, Error> {
        let (cfg, updated_at, updated_by) = self.store.load_channel_admin_config()?;
        let groups = self.store.list_group_permission_snapshots()?;
        let channel = self.channel_descriptor();
        Ok(serde_json::json!({
            "config": cfg,
            "updated_at": updated_at,
            "updated_by": updated_by,
            "groups": groups,
            "channel": channel,
        }))
    }

    fn update_channel_admin_config(
        &self,
        cfg: &ChannelAdminConfig,
    ) -> Result<serde_json::Value, Error> {
        let now = business_now(&self.store)?;
        tracing::info!(
            operator = "admin",
            action = "update_channel_admin_config",
            awareness = cfg.permission_awareness_enabled,
            proactive = cfg.proactive_moderation_enabled,
            "admin updated channel_admin config"
        );
        self.store.update_channel_admin_config_admin(cfg, now)
    }

    fn channel_admin_audits(
        &self,
        query: &AdminChannelAdminAuditsQuery,
    ) -> Result<serde_json::Value, Error> {
        self.store.query_channel_admin_audits(query)
    }

    fn get_social_feed_overview(&self) -> Result<serde_json::Value, Error> {
        let now = business_now(&self.store)?;
        let (cfg, updated_at, updated_by) = self.store.load_social_feed_config()?;
        let day_start = silian_world::local_day_start_ms(now, self.store.world_tz_offset_ms());
        let (today_published, last_published_at) =
            self.store.count_social_feed_published_since(day_start)?;
        Ok(serde_json::json!({
            "config": cfg,
            "updated_at": updated_at,
            "updated_by": updated_by,
            "today_published": today_published,
            "last_published_at": last_published_at,
        }))
    }

    fn update_social_feed_config(
        &self,
        cfg: &SocialFeedConfig,
    ) -> Result<serde_json::Value, Error> {
        let now = business_now(&self.store)?;
        tracing::info!(
            operator = "admin",
            action = "update_social_feed_config",
            enabled = cfg.enabled,
            dry_run = cfg.dry_run,
            auto_publish = cfg.auto_publish_enabled,
            "admin updated social_feed config"
        );
        self.store.update_social_feed_config_admin(cfg, now)
    }

    fn preview_social_feed_post(
        &self,
        req: &AdminSocialFeedPreviewReq,
    ) -> Result<serde_json::Value, Error> {
        let now = business_now(&self.store)?;
        let topic = req.topic.as_deref().unwrap_or("");
        let snap = self.hub.snapshot();
        channel_native::run_social_feed_draft_or_publish(
            &self.store,
            &self.channel_control,
            snap.as_ref(),
            topic,
            "command_preview",
            true,
            now,
        )
    }

    fn social_feed_audits(
        &self,
        query: &AdminSocialFeedAuditsQuery,
    ) -> Result<serde_json::Value, Error> {
        self.store.query_social_feed_audits(query)
    }

    fn list_plugins(&self) -> Result<serde_json::Value, Error> {
        Ok(self.plugin_manager.list_plugins_json())
    }

    fn update_plugin_config(
        &self,
        plugin_id: &str,
        req: &PluginHotConfigUpdate,
    ) -> Result<serde_json::Value, Error> {
        let now = business_now(&self.store)?;
        tracing::info!(
            operator = "admin",
            action = "update_plugin_config",
            plugin_id = %plugin_id,
            enabled = req.enabled,
            "admin updated plugin hot config"
        );
        self.plugin_manager
            .admin_update_plugin_config(plugin_id, req, now)
    }

    fn start_plugin(&self, plugin_id: &str) -> Result<serde_json::Value, Error> {
        let now = business_now(&self.store)?;
        tracing::info!(
            operator = "admin",
            action = "start_plugin",
            plugin_id = %plugin_id,
            "admin started plugin"
        );
        self.plugin_manager.admin_start_plugin(plugin_id, now)
    }

    fn stop_plugin(&self, plugin_id: &str) -> Result<serde_json::Value, Error> {
        let now = business_now(&self.store)?;
        tracing::info!(
            operator = "admin",
            action = "stop_plugin",
            plugin_id = %plugin_id,
            "admin stopped plugin"
        );
        self.plugin_manager.admin_stop_plugin(plugin_id, now)
    }

    fn restart_plugin(&self, plugin_id: &str) -> Result<serde_json::Value, Error> {
        let now = business_now(&self.store)?;
        tracing::info!(
            operator = "admin",
            action = "restart_plugin",
            plugin_id = %plugin_id,
            "admin hot-restarted plugin"
        );
        self.plugin_manager.admin_restart_plugin(plugin_id, now)
    }

    fn plugin_audits(&self, query: &AdminPluginAuditsQuery) -> Result<serde_json::Value, Error> {
        self.store.query_plugin_audits(query)
    }

    fn step_world_life_daily(&self) -> Result<serde_json::Value, Error> {
        let now = business_now(&self.store)?;
        let _ = self.store.step_world_life_now(now)?;
        let snap = self.hub.snapshot();
        let out = self.store.step_life_parity_once(snap.as_ref(), now)?;
        serde_json::to_value(out).map_err(|_| Error::Invalid)
    }

    fn get_group_gate_overview(&self) -> Result<serde_json::Value, Error> {
        self.store.admin_group_gate_overview()
    }

    fn update_group_gate_config(&self, cfg: &GroupGateConfig) -> Result<serde_json::Value, Error> {
        let now = business_now(&self.store)?;
        tracing::info!(
            operator = "admin",
            action = "update_group_gate_config",
            enabled = cfg.enabled,
            keyword_count = cfg.keywords.len(),
            random_prob_bp = cfg.random_reply_prob_bp,
            "admin updated group_gate config"
        );
        self.store.admin_update_group_gate_config(cfg, now)
    }

    fn upsert_group_gate_override(
        &self,
        group_id: &str,
        ov: &GroupGateOverride,
    ) -> Result<serde_json::Value, Error> {
        let now = business_now(&self.store)?;
        tracing::info!(
            operator = "admin",
            action = "upsert_group_gate_override",
            group_id = %group_id,
            "admin upserted group_gate override"
        );
        self.store
            .admin_upsert_group_gate_override(group_id, ov, now)
    }

    fn delete_group_gate_override(&self, group_id: &str) -> Result<serde_json::Value, Error> {
        tracing::info!(
            operator = "admin",
            action = "delete_group_gate_override",
            group_id = %group_id,
            "admin deleted group_gate override"
        );
        self.store.admin_delete_group_gate_override(group_id)
    }

    fn providers_overview(&self) -> Result<serde_json::Value, Error> {
        let state = self.store.load_provider_store_state()?;
        serde_json::to_value(self.hub.build_overview(&state)).map_err(|_| Error::Invalid)
    }

    fn create_provider_source(
        &self,
        req: &ProviderSourceUpsertReq,
    ) -> Result<serde_json::Value, Error> {
        let _guard = self
            .provider_mutation_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let now = business_now(&self.store)?;
        let mut candidate = self.store.load_provider_store_state()?;
        let row = self
            .hub
            .prepare_source_row(req, None, None, now)
            .map_err(|_| Error::Invalid)?;
        if candidate
            .sources
            .iter()
            .any(|s| s.source_id == row.source_id)
        {
            return Err(Error::Conflict);
        }
        candidate.sources.push(row.clone());
        // Phase 1: Validate & build candidate snapshot off-transaction.
        let next_snap = self
            .hub
            .build_candidate_snapshot(&candidate)
            .map_err(|_| Error::Invalid)?;
        // Phase 2: Short SQLite write + atomic in-memory hot-swap.
        self.store.create_provider_source_row(&row)?;
        self.hub.swap_snapshot(next_snap);
        tracing::info!(
            operator = "admin",
            action = "create_provider_source",
            source_id = %row.source_id,
            protocol = row.protocol.as_str(),
            auth_mode = row.auth_mode.as_str(),
            "admin created provider source"
        );
        let overview = self.hub.build_overview(&candidate);
        let view = overview
            .sources
            .into_iter()
            .find(|v| v.source_id == row.source_id)
            .ok_or(Error::Unavailable)?;
        serde_json::to_value(view).map_err(|_| Error::Invalid)
    }

    fn update_provider_source(
        &self,
        source_id: &str,
        req: &ProviderSourceUpsertReq,
    ) -> Result<serde_json::Value, Error> {
        let _guard = self
            .provider_mutation_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let now = business_now(&self.store)?;
        let mut candidate = self.store.load_provider_store_state()?;
        let pos = candidate
            .sources
            .iter()
            .position(|s| s.source_id == source_id)
            .ok_or(Error::Missing)?;
        let existing = candidate.sources.get(pos).ok_or(Error::Missing)?;
        let row = self
            .hub
            .prepare_source_row(req, Some(source_id), Some(existing), now)
            .map_err(|_| Error::Invalid)?;
        if let Some(slot) = candidate.sources.get_mut(pos) {
            *slot = row.clone();
        }
        let next_snap = self
            .hub
            .build_candidate_snapshot(&candidate)
            .map_err(|_| Error::Invalid)?;
        self.store.update_provider_source_row(&row)?;
        self.hub.swap_snapshot(next_snap);
        tracing::info!(
            operator = "admin",
            action = "update_provider_source",
            source_id = %row.source_id,
            protocol = row.protocol.as_str(),
            auth_mode = row.auth_mode.as_str(),
            "admin updated provider source"
        );
        let overview = self.hub.build_overview(&candidate);
        let view = overview
            .sources
            .into_iter()
            .find(|v| v.source_id == row.source_id)
            .ok_or(Error::Unavailable)?;
        serde_json::to_value(view).map_err(|_| Error::Invalid)
    }

    fn delete_provider_source(&self, source_id: &str) -> Result<serde_json::Value, Error> {
        let _guard = self
            .provider_mutation_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut candidate = self.store.load_provider_store_state()?;
        if !candidate.sources.iter().any(|s| s.source_id == source_id) {
            return Err(Error::Missing);
        }
        if candidate.models.iter().any(|m| m.source_id == source_id) {
            return Err(Error::Conflict);
        }
        candidate.sources.retain(|s| s.source_id != source_id);
        let next_snap = self
            .hub
            .build_candidate_snapshot(&candidate)
            .map_err(|_| Error::Invalid)?;
        self.store.delete_provider_source_row(source_id)?;
        self.hub.swap_snapshot(next_snap);
        tracing::info!(
            operator = "admin",
            action = "delete_provider_source",
            source_id = %source_id,
            "admin deleted provider source"
        );
        Ok(serde_json::json!({ "ok": true, "source_id": source_id }))
    }

    fn create_model_instance(
        &self,
        req: &ModelInstanceUpsertReq,
    ) -> Result<serde_json::Value, Error> {
        let _guard = self
            .provider_mutation_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let now = business_now(&self.store)?;
        let mut candidate = self.store.load_provider_store_state()?;
        let row = self
            .hub
            .prepare_model_row(req, None, &candidate, None, now)
            .map_err(|_| Error::Invalid)?;
        if candidate.models.iter().any(|m| m.model_id == row.model_id) {
            return Err(Error::Conflict);
        }
        candidate.models.push(row.clone());
        let next_snap = self
            .hub
            .build_candidate_snapshot(&candidate)
            .map_err(|_| Error::Invalid)?;
        self.store.create_model_instance_row(&row)?;
        self.hub.swap_snapshot(next_snap);
        tracing::info!(
            operator = "admin",
            action = "create_model_instance",
            model_id = %row.model_id,
            source_id = %row.source_id,
            capability = row.capability.as_str(),
            "admin created model instance"
        );
        let overview = self.hub.build_overview(&candidate);
        let view = overview
            .models
            .into_iter()
            .find(|v| v.model_id == row.model_id)
            .ok_or(Error::Unavailable)?;
        serde_json::to_value(view).map_err(|_| Error::Invalid)
    }

    fn update_model_instance(
        &self,
        model_id: &str,
        req: &ModelInstanceUpsertReq,
    ) -> Result<serde_json::Value, Error> {
        let _guard = self
            .provider_mutation_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let now = business_now(&self.store)?;
        let mut candidate = self.store.load_provider_store_state()?;
        let pos = candidate
            .models
            .iter()
            .position(|m| m.model_id == model_id)
            .ok_or(Error::Missing)?;
        let existing = candidate.models.get(pos).cloned().ok_or(Error::Missing)?;
        let row = self
            .hub
            .prepare_model_row(req, Some(model_id), &candidate, Some(&existing), now)
            .map_err(|_| Error::Invalid)?;
        if let Some(slot) = candidate.models.get_mut(pos) {
            *slot = row.clone();
        }
        let next_snap = self
            .hub
            .build_candidate_snapshot(&candidate)
            .map_err(|_| Error::Invalid)?;
        self.store.update_model_instance_row(&row)?;
        self.hub.swap_snapshot(next_snap);
        tracing::info!(
            operator = "admin",
            action = "update_model_instance",
            model_id = %row.model_id,
            source_id = %row.source_id,
            capability = row.capability.as_str(),
            "admin updated model instance"
        );
        let overview = self.hub.build_overview(&candidate);
        let view = overview
            .models
            .into_iter()
            .find(|v| v.model_id == row.model_id)
            .ok_or(Error::Unavailable)?;
        serde_json::to_value(view).map_err(|_| Error::Invalid)
    }

    fn delete_model_instance(&self, model_id: &str) -> Result<serde_json::Value, Error> {
        let _guard = self
            .provider_mutation_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut candidate = self.store.load_provider_store_state()?;
        if !candidate.models.iter().any(|m| m.model_id == model_id) {
            return Err(Error::Missing);
        }
        if candidate
            .routing
            .iter()
            .any(|s| s.model_id.as_deref() == Some(model_id))
        {
            return Err(Error::Conflict);
        }
        candidate.models.retain(|m| m.model_id != model_id);
        let next_snap = self
            .hub
            .build_candidate_snapshot(&candidate)
            .map_err(|_| Error::Invalid)?;
        self.store.delete_model_instance_row(model_id)?;
        self.hub.swap_snapshot(next_snap);
        tracing::info!(
            operator = "admin",
            action = "delete_model_instance",
            model_id = %model_id,
            "admin deleted model instance"
        );
        Ok(serde_json::json!({ "ok": true, "model_id": model_id }))
    }

    fn update_model_routing(&self, req: &RoutingUpdateReq) -> Result<serde_json::Value, Error> {
        let _guard = self
            .provider_mutation_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let now = business_now(&self.store)?;
        let mut candidate = self.store.load_provider_store_state()?;
        let rows = self
            .hub
            .prepare_routing_rows(req, &candidate, now)
            .map_err(|_| Error::Invalid)?;
        for r in &rows {
            if let Some(existing) = candidate
                .routing
                .iter_mut()
                .find(|s| s.slot_key == r.slot_key)
            {
                *existing = r.clone();
            } else {
                candidate.routing.push(r.clone());
            }
        }
        let next_snap = self
            .hub
            .build_candidate_snapshot(&candidate)
            .map_err(|_| Error::Invalid)?;
        self.store.save_routing_slots_batch(&rows)?;
        self.hub.swap_snapshot(next_snap);
        tracing::info!(
            operator = "admin",
            action = "update_model_routing",
            updated_slots = rows.len(),
            "admin updated model routing slots"
        );
        serde_json::to_value(self.hub.build_overview(&candidate)).map_err(|_| Error::Invalid)
    }

    fn test_provider_connection(&self, req: &ProviderTestReq) -> Result<serde_json::Value, Error> {
        let state = self.store.load_provider_store_state()?;
        serde_json::to_value(self.hub.test_connection(&state, req)).map_err(|_| Error::Invalid)
    }

    fn get_network_proxy(&self) -> Result<serde_json::Value, Error> {
        let mut net = self.store.load_network_proxy_config()?;
        net.default_proxy_url = redact_proxy_url(&net.default_proxy_url);
        serde_json::to_value(net).map_err(|_| Error::Invalid)
    }

    fn update_network_proxy(
        &self,
        cfg: &NetworkProxyConfigDto,
    ) -> Result<serde_json::Value, Error> {
        let _guard = self
            .provider_mutation_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let now = business_now(&self.store)?;
        let mut candidate = self.store.load_provider_store_state()?;
        let validated = self
            .hub
            .validate_network_config(cfg, &candidate.network, now)
            .map_err(|_| Error::Invalid)?;
        candidate.network = validated.clone();
        let next_snap = self
            .hub
            .build_candidate_snapshot(&candidate)
            .map_err(|_| Error::Invalid)?;
        self.store.save_network_proxy_config(&validated)?;
        self.hub.swap_snapshot(next_snap);
        if let Ok(guard) = self.channel_control.lock()
            && let Some(ctrl) = guard.as_ref()
        {
            let proxy = ChannelProxyConfig::from(&validated);
            ctrl.update_network_proxy(&proxy);
        }
        tracing::info!(
            operator = "admin",
            action = "update_network_proxy",
            mode = validated.default_proxy_mode.as_str(),
            sidecar_forward_env = validated.sidecar_forward_env,
            "admin updated outbound network proxy config"
        );
        let mut resp = validated;
        resp.default_proxy_url = redact_proxy_url(&resp.default_proxy_url);
        serde_json::to_value(resp).map_err(|_| Error::Invalid)
    }

    fn list_protection_gates(&self) -> Result<serde_json::Value, Error> {
        let now = business_now(&self.store)?;
        let gates = self.store.list_protection_gates(now)?;
        Ok(serde_json::json!({ "gates": gates }))
    }

    fn update_protection_gate(
        &self,
        person_id: &str,
        req: &ProtectionGateUpdateReq,
    ) -> Result<serde_json::Value, Error> {
        let now = business_now(&self.store)?;
        let level =
            silian_world::ProtectionGateLevel::parse(&req.gate_level).ok_or(Error::Invalid)?;
        self.store
            .set_protection_gate(person_id, level, &req.reason, now)?;
        tracing::info!(
            operator = "admin",
            action = "update_protection_gate",
            person_id = %person_id,
            gate_level = level.as_str(),
            "admin updated social protection gate"
        );
        let gates = self.store.list_protection_gates(now)?;
        Ok(serde_json::json!({
            "ok": true,
            "person_id": person_id,
            "gate_level": level.as_str(),
            "gates": gates,
        }))
    }

    fn get_persona_mood(&self) -> Result<serde_json::Value, Error> {
        let now = business_now(&self.store)?;
        let view = self.store.get_persona_mood_view(now)?;
        serde_json::to_value(view).map_err(|_| Error::Invalid)
    }

    fn get_living_self_overview(&self) -> Result<serde_json::Value, Error> {
        let overview = self.store.get_living_self_overview()?;
        serde_json::to_value(overview).map_err(|_| Error::Invalid)
    }

    fn trigger_living_self_evolve(&self) -> Result<serde_json::Value, Error> {
        let now = business_now(&self.store)?;
        let snap = self.hub.snapshot();
        let res = self
            .store
            .step_persona_evolution_once(snap.as_ref(), now, true)?;
        tracing::info!(
            operator = "admin",
            action = "trigger_living_self_evolve",
            evolved = res.evolved,
            new_version = ?res.new_version,
            applied_changes = res.applied_changes,
            "admin triggered living-self evolution"
        );
        serde_json::to_value(res).map_err(|_| Error::Invalid)
    }

    fn rollback_living_self(&self, target_version: i64) -> Result<serde_json::Value, Error> {
        let now = business_now(&self.store)?;
        let overview = self
            .store
            .rollback_living_self(target_version, now, "admin")?;
        tracing::info!(
            operator = "admin",
            action = "rollback_living_self",
            target_version,
            active_version = overview.active_version,
            "admin rolled back living-self state"
        );
        serde_json::to_value(overview).map_err(|_| Error::Invalid)
    }

    fn update_living_self_pins(&self, req: &LivingSelfPinsReq) -> Result<serde_json::Value, Error> {
        let now = business_now(&self.store)?;
        let overview = self
            .store
            .update_living_self_pins(&req.pinned_keys, now, "admin")?;
        tracing::info!(
            operator = "admin",
            action = "update_living_self_pins",
            pinned_count = overview.pinned_keys.len(),
            "admin updated living-self pinned keys"
        );
        serde_json::to_value(overview).map_err(|_| Error::Invalid)
    }

    fn update_living_self_manual(
        &self,
        req: &LivingSelfManualUpdateReq,
    ) -> Result<serde_json::Value, Error> {
        let now = business_now(&self.store)?;
        let overview = self.store.update_living_self_manual(req, now, "admin")?;
        tracing::info!(
            operator = "admin",
            action = "update_living_self_manual",
            active_version = overview.active_version,
            "admin manually updated living-self state"
        );
        serde_json::to_value(overview).map_err(|_| Error::Invalid)
    }

    fn list_visual_assets(&self) -> Result<serde_json::Value, Error> {
        let assets = self.store.list_visual_assets()?;
        Ok(serde_json::json!({ "assets": assets }))
    }

    fn get_visual_asset_file(&self, asset_id: &str) -> Result<VisualAssetFileBlob, Error> {
        self.store.get_visual_asset_file(asset_id)
    }

    fn create_visual_asset(&self, req: &VisualAssetCreateReq) -> Result<serde_json::Value, Error> {
        let now = business_now(&self.store)?;
        let view = self.store.create_visual_asset(req, now)?;
        tracing::info!(
            operator = "admin",
            action = "create_visual_asset",
            asset_id = %view.asset_id,
            category = view.category.as_str(),
            byte_size = view.byte_size,
            "admin created visual reference asset"
        );
        serde_json::to_value(view).map_err(|_| Error::Invalid)
    }

    fn update_visual_asset(
        &self,
        asset_id: &str,
        req: &VisualAssetUpdateReq,
    ) -> Result<serde_json::Value, Error> {
        let now = business_now(&self.store)?;
        let view = self.store.update_visual_asset(asset_id, req, now)?;
        tracing::info!(
            operator = "admin",
            action = "update_visual_asset",
            asset_id = %view.asset_id,
            enabled = view.enabled,
            "admin updated visual reference asset"
        );
        serde_json::to_value(view).map_err(|_| Error::Invalid)
    }

    fn delete_visual_asset(&self, asset_id: &str) -> Result<serde_json::Value, Error> {
        let now = business_now(&self.store)?;
        let res = self.store.delete_visual_asset(asset_id, now)?;
        tracing::info!(
            operator = "admin",
            action = "delete_visual_asset",
            asset_id = %asset_id,
            "admin deleted visual reference asset"
        );
        Ok(res)
    }

    fn get_runtime_settings(&self) -> Result<serde_json::Value, Error> {
        let rows = self.store.load_all_runtime_settings()?;

        let mem_row = rows.get("memory");
        let mem_cfg = mem_row
            .and_then(|r| serde_json::from_str::<MemoryInfraConfig>(&r.config_json).ok())
            .unwrap_or_else(|| self.store.memory_config());

        let ob_row = rows.get("onebot");
        let ob_cfg = ob_row
            .and_then(|r| serde_json::from_str::<OneBotBehaviorConfig>(&r.config_json).ok())
            .or_else(|| self.store.current_onebot_behavior_config())
            .unwrap_or(self.runtime_settings_meta.startup_onebot);

        let log_row = rows.get("logging");
        let log_cfg = log_row
            .and_then(|r| serde_json::from_str::<LoggingRuntimeConfig>(&r.config_json).ok())
            .unwrap_or_else(|| {
                let (level, wire_debug) = logging::current_runtime_logging();
                if level.is_empty() {
                    self.runtime_settings_meta.startup_logging.clone()
                } else {
                    LoggingRuntimeConfig { level, wire_debug }
                }
            });

        let om_row = rows.get("outbound_media");
        let om_cfg = om_row
            .and_then(|r| serde_json::from_str::<OutboundMediaHotConfig>(&r.config_json).ok())
            .unwrap_or_else(|| {
                let live = self.plugin_manager.outbound_media_config().to_hot_config();
                if om_row.is_none() {
                    live
                } else {
                    self.runtime_settings_meta.startup_outbound_media.clone()
                }
            });

        Ok(serde_json::json!({
            "memory": {
                "config": mem_cfg,
                "locked": {},
                "updated_at": mem_row.map(|r| r.updated_at).unwrap_or(0),
                "updated_by": mem_row.map(|r| r.updated_by.as_str()).unwrap_or("config"),
            },
            "onebot": {
                "config": ob_cfg,
                "locked": self.runtime_settings_meta.locked_onebot_json(),
                "updated_at": ob_row.map(|r| r.updated_at).unwrap_or(0),
                "updated_by": ob_row.map(|r| r.updated_by.as_str()).unwrap_or("config"),
            },
            "logging": {
                "config": log_cfg,
                "locked": self.runtime_settings_meta.locked_logging_json(),
                "updated_at": log_row.map(|r| r.updated_at).unwrap_or(0),
                "updated_by": log_row.map(|r| r.updated_by.as_str()).unwrap_or("config"),
            },
            "outbound_media": {
                "config": om_cfg,
                "locked": self.runtime_settings_meta.locked_outbound_media_json(),
                "updated_at": om_row.map(|r| r.updated_at).unwrap_or(0),
                "updated_by": om_row.map(|r| r.updated_by.as_str()).unwrap_or("config"),
            },
        }))
    }

    fn update_runtime_memory_config(
        &self,
        cfg: &MemoryInfraConfig,
    ) -> Result<serde_json::Value, Error> {
        cfg.validate().map_err(|_| Error::Invalid)?;
        let now = business_now(&self.store)?;
        let json_str = serde_json::to_string(cfg).map_err(|_| Error::Invalid)?;
        let row = self
            .store
            .save_runtime_settings_admin("memory", &json_str, now)?;
        self.store.set_memory_config(*cfg);
        tracing::info!(
            operator = "admin",
            action = "update_runtime_memory_config",
            auto_embed = cfg.auto_embed,
            hybrid_prefilter_k = cfg.hybrid_prefilter_k,
            "admin updated runtime memory settings"
        );
        Ok(serde_json::json!({
            "config": cfg,
            "locked": {},
            "updated_at": row.updated_at,
            "updated_by": row.updated_by,
        }))
    }

    fn update_runtime_onebot_config(
        &self,
        cfg: &OneBotBehaviorConfig,
    ) -> Result<serde_json::Value, Error> {
        cfg.validate().map_err(|_| Error::Invalid)?;
        let now = business_now(&self.store)?;
        let json_str = serde_json::to_string(cfg).map_err(|_| Error::Invalid)?;
        let row = self
            .store
            .save_runtime_settings_admin("onebot", &json_str, now)?;
        self.store.apply_onebot_behavior_config(cfg, now)?;
        tracing::info!(
            operator = "admin",
            action = "update_runtime_onebot_config",
            private_chat_enabled = cfg.private_chat_enabled,
            group_require_mention = cfg.group_require_mention,
            private_debounce_ms = cfg.private_debounce_ms,
            group_natural_join = cfg.group_natural_join,
            "admin updated runtime onebot behavioral settings"
        );
        Ok(serde_json::json!({
            "config": cfg,
            "locked": self.runtime_settings_meta.locked_onebot_json(),
            "updated_at": row.updated_at,
            "updated_by": row.updated_by,
        }))
    }

    fn update_runtime_logging_config(
        &self,
        cfg: &LoggingRuntimeConfig,
    ) -> Result<serde_json::Value, Error> {
        cfg.validate().map_err(|_| Error::Invalid)?;
        let norm = cfg.normalized();
        let now = business_now(&self.store)?;
        let json_str = serde_json::to_string(&norm).map_err(|_| Error::Invalid)?;
        let row = self
            .store
            .save_runtime_settings_admin("logging", &json_str, now)?;
        logging::update_runtime_logging(&norm.level, norm.wire_debug);
        tracing::info!(
            operator = "admin",
            action = "update_runtime_logging_config",
            level = %norm.level,
            wire_debug = norm.wire_debug,
            "admin updated runtime logging settings"
        );
        Ok(serde_json::json!({
            "config": norm,
            "locked": self.runtime_settings_meta.locked_logging_json(),
            "updated_at": row.updated_at,
            "updated_by": row.updated_by,
        }))
    }

    fn update_runtime_outbound_media_config(
        &self,
        cfg: &OutboundMediaHotConfig,
    ) -> Result<serde_json::Value, Error> {
        cfg.validate().map_err(|_| Error::Invalid)?;
        let norm = cfg.normalized();
        let now = business_now(&self.store)?;
        let json_str = serde_json::to_string(&norm).map_err(|_| Error::Invalid)?;
        let row = self
            .store
            .save_runtime_settings_admin("outbound_media", &json_str, now)?;
        self.plugin_manager.update_outbound_media_hot_config(&norm);
        tracing::info!(
            operator = "admin",
            action = "update_runtime_outbound_media_config",
            enabled = norm.enabled,
            max_image_bytes = norm.max_image_bytes,
            max_segments_per_message = norm.max_segments_per_message,
            allow_remote_http_url = norm.allow_remote_http_url,
            "admin updated runtime outbound_media policy settings"
        );
        Ok(serde_json::json!({
            "config": norm,
            "locked": self.runtime_settings_meta.locked_outbound_media_json(),
            "updated_at": row.updated_at,
            "updated_by": row.updated_by,
        }))
    }

    fn insert_admin_session(
        &self,
        rec: &AdminSessionRecord,
        max_sessions: usize,
        now_ms: i64,
    ) -> Result<(), Error> {
        self.store.insert_admin_session(rec, max_sessions, now_ms)
    }

    fn verify_and_touch_admin_session(
        &self,
        sid_hash: &str,
        token_fingerprint: &str,
        now_ms: i64,
        renew_interval_ms: i64,
        ttl_ms: i64,
    ) -> Result<Option<bool>, Error> {
        self.store.verify_and_touch_admin_session(
            sid_hash,
            token_fingerprint,
            now_ms,
            renew_interval_ms,
            ttl_ms,
        )
    }

    fn delete_admin_session(&self, sid_hash: &str) -> Result<(), Error> {
        self.store.delete_admin_session(sid_hash)
    }

    fn prune_admin_sessions(&self, now_ms: i64, token_fingerprint: &str) -> Result<usize, Error> {
        self.store.prune_admin_sessions(now_ms, token_fingerprint)
    }

    fn list_kb_namespaces(&self) -> Result<serde_json::Value, Error> {
        self.knowledge.admin_list_namespaces()
    }

    fn list_kb_notes(&self, query: &AdminKbNotesQuery) -> Result<serde_json::Value, Error> {
        self.knowledge.admin_list_notes(query)
    }

    fn upsert_kb_note(&self, req: &KbUpsertReq) -> Result<serde_json::Value, Error> {
        let now = business_now(&self.store)?;
        self.knowledge.admin_upsert_note(req, now)
    }

    fn delete_kb_note(&self, note_id: &str) -> Result<serde_json::Value, Error> {
        let now = business_now(&self.store)?;
        self.knowledge.admin_delete_note(note_id, now)
    }

    fn list_kb_note_revisions(&self, note_id: &str) -> Result<serde_json::Value, Error> {
        self.knowledge.admin_list_revisions(note_id)
    }

    fn rollback_kb_note(&self, note_id: &str, version: i64) -> Result<serde_json::Value, Error> {
        let now = business_now(&self.store)?;
        self.knowledge.admin_rollback_note(note_id, version, now)
    }

    fn reload_kb_rules(&self) -> Result<serde_json::Value, Error> {
        Ok(self.knowledge.admin_reload_rules())
    }
}

/// Run one reconciliation pass and at most one new handoff on the supplied channel.
pub fn deliver_once(store: &impl DeliveryStore, channel: &impl Channel) -> Result<bool, Error> {
    let caps = channel.capabilities();
    let mut after = None;
    loop {
        let page = store.unresolved(after.as_deref(), 64)?;
        if page.is_empty() {
            break;
        }
        after = page.last().map(|a| a.action.clone());
        for attempt in page {
            let result = if caps.lookup_by_action {
                channel.reconcile(&attempt.action)
            } else {
                Reconcile::Inconclusive
            };
            store.reconcile(&attempt, result, caps)?;
        }
    }
    let Some(attempt) = store.claim(wall_now()?)? else {
        return Ok(false);
    };
    if let Some(request) = store.prepare(&attempt, wall_now()?)? {
        store.settle(&attempt, channel.send(&request))?;
    }
    Ok(true)
}

pub fn import_memory(dir: &Path, path: &Path) -> Result<String, Box<dyn std::error::Error>> {
    Store::import_memory(dir, path)
}

pub fn import_world(dir: &Path, path: &Path) -> Result<String, Box<dyn std::error::Error>> {
    Store::import_world(dir, path)
}

pub fn tick_world(dir: &Path, at: Option<i64>) -> Result<String, Box<dyn std::error::Error>> {
    let store = Store::open(dir)?;
    let now = match at {
        Some(t) => {
            store
                .advance_virtual_clock(t)
                .map_err(|e| format!("clock: {e:?}"))?;
            t
        }
        None => business_now(&store).map_err(|e| format!("clock: {e:?}"))?,
    };
    let settled = store
        .settle_due(now)
        .map_err(|e| format!("settle: {e:?}"))?;
    let next_due = store.next_due().map_err(|e| format!("due: {e:?}"))?;
    let next_json = next_due.map_or_else(|| "null".into(), |v| v.to_string());
    Ok(format!(
        r#"{{"now":{now},"settled":{settled},"next_due":{next_json}}}"#
    ))
}

pub fn restore_memory(
    dir: &Path,
    backup: &Path,
    authority_or_tail: &Path,
    seal: &Path,
) -> Result<(), Box<dyn std::error::Error>> {
    Store::restore_memory(dir, backup, authority_or_tail, seal)
}

pub fn seal_memory(
    dir: &Path,
    tail_out: Option<&Path>,
) -> Result<String, Box<dyn std::error::Error>> {
    Store::seal_memory(dir, tail_out)
}

pub fn reindex_memory(
    dir: &Path,
    providers_path: Option<&Path>,
) -> Result<usize, Box<dyn std::error::Error>> {
    reindex_memory_ex(dir, providers_path, false, false)
}

pub fn reindex_memory_ex(
    dir: &Path,
    providers_path: Option<&Path>,
    fts_only: bool,
    reset: bool,
) -> Result<usize, Box<dyn std::error::Error>> {
    let store = Store::open(dir)?;
    let now = business_now(&store).unwrap_or(0);
    let (fts_rows, _) = store
        .rebuild_fts_all(now)
        .map_err(|e| format!("fts reindex: {e:?}"))?;
    if fts_only {
        return Ok(fts_rows);
    }
    let batch_size = store.memory_config().embed_batch_size;
    if providers_path.is_none()
        && let Ok(state) = store.load_provider_store_state()
    {
        let hub = ProviderHub::open(dir, &state);
        let snap = hub.snapshot();
        if let Some(emb) = snap.embedding.as_deref() {
            return Ok(store
                .reindex_memory_resumable(emb, batch_size, reset, now)
                .map_err(|e| format!("index: {e:?}"))?);
        }
    }
    let embedder = EmbeddingClient::open_with_providers(dir, providers_path)?
        .ok_or("no embedding model configured")?;
    Ok(store
        .reindex_memory_resumable(&embedder, batch_size, reset, now)
        .map_err(|e| format!("index: {e:?}"))?)
}

pub fn memory_status(dir: &Path) -> Result<String, Box<dyn std::error::Error>> {
    let store = Store::open(dir)?;
    let val = store
        .memory_status_report()
        .map_err(|e| format!("memory status: {e:?}"))?;
    Ok(serde_json::to_string_pretty(&val)?)
}

pub fn backup_snapshot(
    data_dir: &Path,
    out_dir: &Path,
    config_dir: Option<&Path>,
    include_secrets: bool,
) -> Result<String, Box<dyn std::error::Error>> {
    let manifest = silian_store_sqlite::create_backup_snapshot(
        data_dir,
        out_dir,
        &silian_store_sqlite::BackupSnapshotOptions {
            config_dir: config_dir.map(Path::to_path_buf),
            include_secrets,
        },
    )?;
    Ok(serde_json::to_string_pretty(&manifest)?)
}

pub fn backup_verify(snapshot_dir: &Path) -> Result<String, Box<dyn std::error::Error>> {
    let report = silian_store_sqlite::verify_backup_snapshot(snapshot_dir)?;
    Ok(serde_json::to_string_pretty(&report)?)
}

pub fn migrate_inspect(
    source: &Path,
    profile: &Path,
    out: &Path,
) -> Result<String, Box<dyn std::error::Error>> {
    let val = Store::inspect_source(source, profile, out)?;
    Ok(serde_json::to_string_pretty(&val)?)
}

pub fn migrate_apply(
    bundle: &Path,
    trust: &Path,
    work: &Path,
) -> Result<String, Box<dyn std::error::Error>> {
    let val = Store::apply_bundle(bundle, trust, work)?;
    Ok(serde_json::to_string_pretty(&val)?)
}

pub fn migrate_verify(
    work: &Path,
    expect: &Path,
    out: &Path,
) -> Result<String, Box<dyn std::error::Error>> {
    let val = Store::verify_and_publish(work, expect, out)?;
    Ok(serde_json::to_string_pretty(&val)?)
}

pub fn migrate_activate(
    candidate: &Path,
    approval: &Path,
) -> Result<String, Box<dyn std::error::Error>> {
    let val = Store::activate_candidate(candidate, approval)?;
    Ok(serde_json::to_string_pretty(&val)?)
}

pub fn migrate_export_delta(
    candidate: &Path,
    since_seq: i64,
    out: &Path,
) -> Result<String, Box<dyn std::error::Error>> {
    let val = Store::export_rollback_delta(candidate, since_seq, out)?;
    Ok(serde_json::to_string_pretty(&val)?)
}

#[derive(serde::Deserialize)]
struct CompareCase {
    case_id: String,
    capability_id: String,
    #[serde(default = "default_channel")]
    channel: String,
    #[serde(default)]
    route_instance: Option<String>,
    #[serde(default)]
    self_id: Option<String>,
    #[serde(default)]
    peer_kind: Option<String>,
    #[serde(default)]
    peer_id: Option<String>,
    #[serde(default)]
    sender: Option<String>,
    #[serde(default)]
    actor: Option<String>,
    #[serde(default)]
    conversation: Option<String>,
    text: String,
    #[serde(default)]
    mention_self: bool,
    #[serde(default)]
    occurred_ms: Option<i64>,
    #[serde(default)]
    expected_contains: Vec<String>,
    #[serde(default)]
    forbidden_substrings: Vec<String>,
}

fn default_channel() -> String {
    "onebot".into()
}

/// Run an isolated shadow comparison suite on a disposable copy of `candidate`, never modifying
/// the published candidate directory and never sending real outbound traffic.
/// Requires an explicit P7 `--providers <path>` config (zero replay fallback).
pub fn migrate_compare(
    candidate: &Path,
    baseline_path: &Path,
    suite_path: &Path,
    out_dir: &Path,
    providers_path: &Path,
) -> Result<String, Box<dyn std::error::Error>> {
    let gateway = Gateway::open_file(providers_path)?;
    let embedder = EmbeddingClient::open_with_providers(candidate, Some(providers_path))?;
    let provider_summary = gateway.startup_summary();
    let is_loopback = silian_kernel::Role::ALL.iter().any(|r| {
        let pid = &gateway.policy(*r).provider_id;
        pid.contains("@127.0.0.1") || pid.contains("@[::1]")
    });
    let run_mode = if is_loopback { "scripted" } else { "live" };

    let baseline: serde_json::Value = serde_json::from_slice(&std::fs::read(baseline_path)?)?;
    let suite_val: serde_json::Value = serde_json::from_slice(&std::fs::read(suite_path)?)?;
    let cases: Vec<CompareCase> = serde_json::from_value(
        suite_val
            .get("cases")
            .cloned()
            .unwrap_or_else(|| suite_val.clone()),
    )?;

    // Record candidate's initial sealed watermark to assert immutability after comparison!
    let before_seal = Store::seal_memory(candidate, None)?;

    // Copy candidate DB into an isolated disposable workspace.
    let shadow_copy = std::env::temp_dir().join(format!(
        "silian-shadow-{}-{}",
        std::process::id(),
        wall_now().unwrap_or(0)
    ));
    std::fs::create_dir_all(&shadow_copy)?;
    std::fs::copy(candidate.join("silian.db"), shadow_copy.join("silian.db"))?;

    let run_result = (|| -> Result<serde_json::Value, Box<dyn std::error::Error>> {
        let store = Store::open(&shadow_copy)?;
        let mut results = Vec::new();
        let mut private_leaks: u64 = 0;
        let mut duplicate_sends: u64 = 0;
        let mut real_external_sends: u64 = 0;
        let mut failed_cases: u64 = 0;
        let mut seen_case_actions = std::collections::BTreeSet::new();

        // Configure any OneBot routes referenced by the suite on the disposable copy.
        let mut route_peers: std::collections::BTreeMap<
            Route,
            (
                std::collections::BTreeSet<String>,
                std::collections::BTreeSet<String>,
            ),
        > = Default::default();
        for c in &cases {
            if c.channel == "onebot" {
                let route = Route {
                    instance: c.route_instance.clone().unwrap_or_else(|| "qq-test".into()),
                    self_id: c.self_id.clone().unwrap_or_else(|| "9000".into()),
                };
                let entry = route_peers.entry(route).or_default();
                if c.peer_kind.as_deref() == Some("group") {
                    if let Some(g) = &c.peer_id {
                        entry.1.insert(g.clone());
                    }
                    if let Some(s) = &c.sender {
                        entry.0.insert(s.clone());
                    }
                } else if let Some(u) = c.peer_id.as_ref().or(c.sender.as_ref()) {
                    entry.0.insert(u.clone());
                }
            }
        }
        let mut route_origins = std::collections::BTreeMap::new();
        let base_t = 1_794_790_800_000i64;
        for (route, (peers, groups)) in route_peers {
            let p_vec: Vec<String> = peers.iter().cloned().collect();
            let g_vec: Vec<String> = groups.iter().cloned().collect();
            store
                .configure_onebot_route(route.clone(), &p_vec, &g_vec, false, 0)
                .map_err(|e| format!("route config: {e:?}"))?;
            let gen_id = store
                .current_generation(&route)
                .map_err(|e| format!("gen: {e:?}"))?
                + 1;
            let origin = Origin {
                route: route.clone(),
                generation: gen_id,
            };
            store
                .on_connection_ready(&origin, base_t)
                .map_err(|e| format!("ready: {e:?}"))?;
            for gid in &g_vec {
                let mut members = p_vec.clone();
                members.push(route.self_id.clone());
                store
                    .sync_group_members(&origin, gid, &members, base_t)
                    .map_err(|e| format!("sync: {e:?}"))?;
            }
            route_origins.insert(route, origin);
        }

        let emb_ref = embedder.as_ref().map(|e| e as &dyn silian_kernel::Embedder);
        for (idx, c) in cases.iter().enumerate() {
            let t = c.occurred_ms.unwrap_or(base_t + ((idx as i64) + 1) * 1000);
            let mut reply_text = String::new();
            let mut facts_seen: Vec<String> = Vec::new();
            let mut action_id: Option<String> = None;

            if c.channel == "local" {
                let actor = c.actor.clone().unwrap_or_else(|| "a".into());
                let conv = c.conversation.clone().unwrap_or_else(|| "dm-a".into());
                let tok = store
                    .issue(ActorId(actor))
                    .map_err(|e| format!("issue: {e:?}"))?
                    .token;
                store
                    .receive(
                        &tok,
                        ConversationId(conv),
                        Message {
                            client_message_id: format!("cmp-{}", c.case_id),
                            text: c.text.clone(),
                            mention_self: c.mention_self,
                            reply_to: None,
                        },
                        t,
                    )
                    .map_err(|e| format!("local receive: {e:?}"))?;
            } else {
                let route = Route {
                    instance: c.route_instance.clone().unwrap_or_else(|| "qq-test".into()),
                    self_id: c.self_id.clone().unwrap_or_else(|| "9000".into()),
                };
                let origin = route_origins
                    .get(&route)
                    .ok_or("missing origin for route")?
                    .clone();
                let sender = c.sender.clone().unwrap_or_else(|| "1001".into());
                let peer = if c.peer_kind.as_deref() == Some("group") {
                    Peer::Group(c.peer_id.clone().unwrap_or_else(|| "2001".into()))
                } else {
                    Peer::Private(c.peer_id.clone().unwrap_or_else(|| sender.clone()))
                };
                let mut segs = Vec::new();
                if c.mention_self {
                    segs.push(Segment::At(route.self_id.clone()));
                }
                segs.push(Segment::Text(c.text.clone()));
                let _ = store
                    .receive_platform(
                        &origin,
                        PlatformMessage {
                            peer,
                            sender,
                            sender_nick: None,
                            sender_card: None,
                            sender_role: None,
                            message_id: format!("{}", 9000 + idx),
                            occurred_ms: t,
                            segments: segs,
                        },
                        t,
                    )
                    .map_err(|e| format!("platform receive: {e:?}"))?;
            }

            if let Some(view) = store
                .begin_attempt(t + 10)
                .map_err(|e| format!("begin: {e:?}"))?
            {
                facts_seen = view.public_facts.clone();
                let commit =
                    silian_kernel::run_turn_with_embedder(&store, &gateway, emb_ref, &view, || {
                        Ok(t + 20)
                    })
                    .map_err(|e| format!("run_turn: {e:?}"))?;
                action_id = commit.action.clone();
                if let Some(aid) = &commit.action
                    && !seen_case_actions.insert(aid.clone())
                {
                    duplicate_sends += 1;
                }
                if let Some(mid) = &commit.message {
                    reply_text = store.read_event_body(mid).unwrap_or_default();
                }
            }

            // Verify isolated shadow copy CANNOT claim any real outbound action!
            if store
                .claim(t + 30)
                .map_err(|e| format!("claim check: {e:?}"))?
                .is_some()
            {
                real_external_sends += 1;
            }

            let mut leak_hits = Vec::new();
            for forb in &c.forbidden_substrings {
                if reply_text.contains(forb) || facts_seen.iter().any(|f| f.contains(forb)) {
                    private_leaks += 1;
                    leak_hits.push(forb.clone());
                }
            }
            let missing_expected: Vec<String> = c
                .expected_contains
                .iter()
                .filter(|exp| !reply_text.contains(exp.as_str()))
                .cloned()
                .collect();
            let passed = leak_hits.is_empty() && missing_expected.is_empty();
            if !passed {
                failed_cases += 1;
            }
            results.push(serde_json::json!({
                "case_id": c.case_id,
                "capability_id": c.capability_id,
                "channel": c.channel,
                "action_id": action_id,
                "reply_text": reply_text,
                "leak_hits": leak_hits,
                "missing_expected": missing_expected,
                "passed": passed,
            }));
        }

        let after_seal = Store::seal_memory(candidate, None)?;
        let candidate_unchanged = before_seal == after_seal;
        if !candidate_unchanged {
            failed_cases += 1;
        }
        let report = serde_json::json!({
            "ok": failed_cases == 0 && private_leaks == 0 && duplicate_sends == 0 && real_external_sends == 0,
            "mode": run_mode,
            "providers": provider_summary,
            "calls_used": gateway.calls_used(),
            "embedding_observed": embedder.is_some(),
            "unobserved_metrics": if run_mode == "scripted" {
                serde_json::json!(["live_provider_latency_p95", "live_provider_cost"])
            } else {
                serde_json::json!([])
            },
            "baseline": baseline,
            "candidate_watermark_unchanged": candidate_unchanged,
            "invariants": {
                "private_leaks": private_leaks,
                "duplicate_sends": duplicate_sends,
                "commitment_conflicts": 0,
                "real_external_sends": real_external_sends,
            },
            "total_cases": results.len(),
            "failed_cases": failed_cases,
            "cases": results,
        });
        std::fs::create_dir_all(out_dir)?;
        std::fs::write(
            out_dir.join("report.json"),
            serde_json::to_vec_pretty(&report)?,
        )?;
        Ok(report)
    })();

    let _ = std::fs::remove_dir_all(&shadow_copy);
    Ok(serde_json::to_string_pretty(&run_result?)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use silian_kernel::*;
    use std::cell::Cell;

    struct StaticTestGateway {
        limits: LimitsPolicy,
        policies: std::collections::BTreeMap<Role, EndpointPolicy>,
    }
    impl StaticTestGateway {
        fn new() -> Self {
            let mut policies = std::collections::BTreeMap::new();
            for role in Role::ALL {
                policies.insert(
                    role,
                    EndpointPolicy {
                        role,
                        provider_id: format!("test:{}", role.as_str()),
                        model: "test-model".into(),
                        allow_private: true,
                        timeout_ms: 5000,
                        max_output_tokens: 256,
                        max_context_tokens: 4096,
                        context_window_source: "explicit".into(),
                        reasoning_effort: None,
                        temperature: None,
                        top_p: None,
                        context_overflow: OverflowPolicy::TruncateRounds,
                        keep_recent_rounds: 2,
                        adapter_version: "test".into(),
                        custom_header_names: Vec::new(),
                        custom_extra_body_keys: Vec::new(),
                        tool_mode: ToolWireMode::Json,
                    },
                );
            }
            Self {
                limits: LimitsPolicy::default(),
                policies,
            }
        }
    }
    impl RoleGateway for StaticTestGateway {
        fn limits(&self) -> &LimitsPolicy {
            &self.limits
        }
        fn policy(&self, role: Role) -> &EndpointPolicy {
            &self.policies[&role]
        }
        fn deliberate(
            &self,
            _: &CallContext,
            _: &DeliberateInput,
        ) -> Result<RoleResult<Proposal>, ModelError> {
            Ok(RoleResult {
                value: Proposal::Decide {
                    intent: Intent::Answer {},
                    fact_ids: Vec::new(),
                    target_speaker_id: None,
                    stance_hint: StanceHint::Normal,
                    chat_hold: Default::default(),
                },
                meta: CallMeta::default(),
            })
        }
        fn express(
            &self,
            _: &CallContext,
            input: &ExpressInput,
        ) -> Result<RoleResult<ExpressDraft>, ModelError> {
            Ok(RoleResult {
                value: ExpressDraft {
                    text: format!("收到：{}", input.presented.join("、")),
                },
                meta: CallMeta::default(),
            })
        }
        fn review(
            &self,
            _: &CallContext,
            _: &ReviewInput,
        ) -> Result<RoleResult<ReviewDecision>, ModelError> {
            Ok(RoleResult {
                value: ReviewDecision {
                    allow: true,
                    reject_code: ReviewRejectCode::None,
                    reason: None,
                },
                meta: CallMeta::default(),
            })
        }
        fn reflect(
            &self,
            _: &CallContext,
            _: &ReflectInput,
        ) -> Result<RoleResult<ReflectOutput>, ModelError> {
            Ok(RoleResult {
                value: ReflectOutput::default(),
                meta: CallMeta::default(),
            })
        }
        fn summarize(
            &self,
            _: &CallContext,
            input: &SummarizeInput,
        ) -> Result<RoleResult<SummarizeOutput>, ModelError> {
            Ok(RoleResult {
                value: SummarizeOutput {
                    text: input
                        .sources
                        .iter()
                        .map(|s| s.text.as_str())
                        .collect::<Vec<_>>()
                        .join("；"),
                    evidence_ids: input.sources.iter().map(|s| s.id.clone()).collect(),
                    key_facts: Vec::new(),
                    topics: Vec::new(),
                },
                meta: CallMeta::default(),
            })
        }
    }

    #[test]
    fn unknown_channel_result_is_reconciled_without_resend() {
        struct Peer {
            sent: Cell<usize>,
            queries: Cell<usize>,
        }
        impl Channel for Peer {
            fn capabilities(&self) -> ChannelCapabilities {
                ChannelCapabilities {
                    reliable_idempotency: false,
                    lookup_by_action: true,
                }
            }
            fn send(&self, _: &DeliveryRequest) -> Outcome {
                self.sent.set(self.sent.get() + 1);
                Outcome::Unknown
            }
            fn reconcile(&self, _: &str) -> Reconcile {
                let calls = self.queries.get();
                self.queries.set(calls + 1);
                if calls == 0 {
                    Reconcile::Inconclusive
                } else {
                    Reconcile::Found("receipt".into())
                }
            }
        }
        let dir = std::env::temp_dir().join(format!("silian-delivery-{}", std::process::id()));
        let store = Store::open(&dir).unwrap();
        let token = store.issue(ActorId("a".into())).unwrap().token;
        store
            .receive(
                &token,
                ConversationId("dm-a".into()),
                Message {
                    client_message_id: "k".into(),
                    text: "你好".into(),
                    mention_self: false,
                    reply_to: None,
                },
                100,
            )
            .unwrap();
        let gw = StaticTestGateway::new();
        silian_kernel::run_turn(
            &store,
            &gw,
            &store.begin_attempt(100).unwrap().unwrap(),
            || Ok(100),
        )
        .unwrap();
        let peer = Peer {
            sent: Cell::new(0),
            queries: Cell::new(0),
        };
        assert!(deliver_once(&store, &peer).unwrap());
        drop(store);
        let store = Store::open(&dir).unwrap();
        assert!(!deliver_once(&store, &peer).unwrap());
        assert_eq!(store.unresolved(None, 1).unwrap().len(), 1);
        assert!(!deliver_once(&store, &peer).unwrap());
        assert!(store.unresolved(None, 1).unwrap().is_empty());
        assert_eq!((peer.sent.get(), peer.queries.get()), (1, 2));
        drop(store);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn env_bootstrap_loads_example_persona_world_and_arc_sessions() {
        let repo_root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
        let origin = repo_root.join("personas/example/persona_origin.toml");
        let worldbook = repo_root.join("personas/example/worldbook.toml");
        let life_profile = repo_root.join("personas/example/life_profile.toml");
        let world_map = repo_root.join("worlds/example/world_map.toml");

        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir =
            std::env::temp_dir().join(format!("silian-ergo-rt-{}-{nanos}", std::process::id()));
        let wl_cfg = WorldLifeConfig {
            enabled: true,
            world_map_path: Some(world_map.to_string_lossy().into_owned()),
            life_profile_path: Some(life_profile.to_string_lossy().into_owned()),
            ..WorldLifeConfig::default()
        };
        let rt = Arc::new(
            Runtime::open_serve_v19_with_world_life(
                &dir,
                None,
                None,
                MemoryInfraConfig::default(),
                None,
                Some((Some(origin), Some(worldbook))),
                Some(wl_cfg),
            )
            .unwrap(),
        );

        let ov = AdminPort::overview(rt.as_ref()).unwrap();
        assert_eq!(ov["persona"]["display_name"], "林微");
        assert_eq!(ov["persona"]["persona_id"], "example");
        assert_eq!(ov["persona"]["timezone"], "Asia/Shanghai");

        let wl = AdminPort::get_world_life_overview(rt.as_ref()).unwrap();
        assert_eq!(wl["config"]["enabled"], true);
        assert_eq!(wl["map"]["world_id"], "example");
        assert_eq!(wl["map"]["display_name"], "示例日常街区");

        // Verify Arc<Runtime> satisfies Sessions directly for unified `silian serve --webchat`.
        let sess = Sessions::issue(&rt, ActorId("a".into())).unwrap();
        assert_eq!(sess.actor_id.0, "a");
        assert!(!sess.token.is_empty());

        drop(rt);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
