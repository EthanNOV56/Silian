use serde::Deserialize;
use silian_protocol::{
    ChannelAdminConfig, ChatBatchingConfig, GlobalSocialConfig, GroupGateConfig, KnowledgeConfig,
    MemoryInfraConfig, OutboundMediaConfig, PluginsConfig, ProactiveCompanionConfig, Route,
    SegmentedReplyConfig, SocialFeedConfig, ToolConfig, VisionConfig, WorldLifeConfig,
};
use std::{collections::BTreeSet, net::SocketAddr, path::Path};

fn default_role() -> String {
    "Universal".into()
}
fn default_action_timeout_ms() -> u64 {
    20_000
}
fn default_max_pending_frames() -> usize {
    64
}
fn default_max_frame_bytes() -> usize {
    262_144
}
fn default_private_typing_extend_ms() -> i64 {
    3_500
}
fn default_private_max_wait_ms() -> i64 {
    9_000
}
fn default_group_batch_max_messages() -> usize {
    6
}
fn default_group_followup_window_ms() -> i64 {
    90_000
}
fn default_group_density_window_ms() -> i64 {
    300_000
}
fn default_group_density_max_replies() -> usize {
    4
}
fn default_group_fatigue_halflife_ms() -> i64 {
    300_000
}

fn default_true() -> bool {
    true
}
fn default_auto_embed_interval_ms() -> u64 {
    3_000
}
fn default_auto_summarize_rounds() -> usize {
    20
}
fn default_hybrid_prefilter_k() -> usize {
    24
}
fn default_fts_candidate_limit() -> usize {
    128
}
fn default_vector_scan_limit() -> usize {
    4096
}
fn default_graph_candidate_limit() -> usize {
    32
}
fn default_recency_reserve() -> usize {
    2
}
fn default_mmr_lambda() -> f32 {
    0.7
}
fn default_query_context_turns() -> usize {
    2
}
fn default_query_context_window_ms() -> i64 {
    600_000
}
fn default_summarize_idle_gap_ms() -> i64 {
    10_800_000
}
fn default_embed_batch_size() -> usize {
    8
}
fn default_embed_min_interval_ms() -> u64 {
    500
}
fn default_daily_decay_rate() -> f32 {
    0.01
}
fn default_protect_importance_bp() -> u16 {
    8000
}
fn default_archive_importance_bp() -> u16 {
    2000
}
fn default_archive_min_age_days() -> u32 {
    30
}
fn default_consolidation_min_age_days() -> u32 {
    7
}
fn default_consolidation_max_importance_bp() -> u16 {
    5000
}
fn default_consolidation_similarity() -> f32 {
    0.72
}
fn default_consolidation_min_group() -> usize {
    3
}
fn default_agentic_recall_max_steps() -> usize {
    2
}
fn default_admin_listen() -> String {
    "127.0.0.1:8174".into()
}
fn default_log_level() -> String {
    "info".into()
}
fn default_max_file_bytes() -> u64 {
    20 * 1024 * 1024
}
fn default_max_files() -> usize {
    7
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PersonaFileConfig {
    #[serde(default)]
    pub origin_path: Option<String>,
    #[serde(default)]
    pub worldbook_path: Option<String>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MemoryRuntimeConfig {
    #[serde(default = "default_true")]
    pub auto_embed: bool,
    #[serde(default = "default_auto_embed_interval_ms")]
    pub auto_embed_interval_ms: u64,
    #[serde(default = "default_auto_summarize_rounds")]
    pub auto_summarize_rounds: usize,
    #[serde(default = "default_hybrid_prefilter_k")]
    pub hybrid_prefilter_k: usize,
    #[serde(default = "default_fts_candidate_limit")]
    pub fts_candidate_limit: usize,
    #[serde(default = "default_vector_scan_limit")]
    pub vector_scan_limit: usize,
    #[serde(default = "default_graph_candidate_limit")]
    pub graph_candidate_limit: usize,
    #[serde(default = "default_recency_reserve")]
    pub recency_reserve: usize,
    #[serde(default = "default_mmr_lambda")]
    pub mmr_lambda: f32,
    #[serde(default = "default_query_context_turns")]
    pub query_context_turns: usize,
    #[serde(default = "default_query_context_window_ms")]
    pub query_context_window_ms: i64,
    #[serde(default = "default_summarize_idle_gap_ms")]
    pub summarize_idle_gap_ms: i64,
    #[serde(default = "default_true")]
    pub summarize_split_by_day: bool,
    #[serde(default = "default_embed_batch_size")]
    pub embed_batch_size: usize,
    #[serde(default = "default_embed_min_interval_ms")]
    pub embed_min_interval_ms: u64,
    #[serde(default = "default_true")]
    pub decay_enabled: bool,
    #[serde(default = "default_daily_decay_rate")]
    pub daily_decay_rate: f32,
    #[serde(default = "default_protect_importance_bp")]
    pub protect_importance_bp: u16,
    #[serde(default = "default_archive_importance_bp")]
    pub archive_importance_bp: u16,
    #[serde(default = "default_archive_min_age_days")]
    pub archive_min_age_days: u32,
    #[serde(default = "default_true")]
    pub consolidation_enabled: bool,
    #[serde(default = "default_consolidation_min_age_days")]
    pub consolidation_min_age_days: u32,
    #[serde(default = "default_consolidation_max_importance_bp")]
    pub consolidation_max_importance_bp: u16,
    #[serde(default = "default_consolidation_similarity")]
    pub consolidation_similarity: f32,
    #[serde(default = "default_consolidation_min_group")]
    pub consolidation_min_group: usize,
    #[serde(default = "default_agentic_recall_max_steps")]
    pub agentic_recall_max_steps: usize,
    #[serde(default = "default_true")]
    pub agentic_memorize_enabled: bool,
}

impl MemoryRuntimeConfig {
    pub fn to_infra_config(&self) -> MemoryInfraConfig {
        MemoryInfraConfig {
            auto_embed: self.auto_embed,
            auto_embed_interval_ms: self.auto_embed_interval_ms,
            auto_summarize_rounds: self.auto_summarize_rounds,
            hybrid_prefilter_k: self.hybrid_prefilter_k,
            fts_candidate_limit: self.fts_candidate_limit,
            vector_scan_limit: self.vector_scan_limit,
            graph_candidate_limit: self.graph_candidate_limit,
            recency_reserve: self.recency_reserve,
            mmr_lambda: self.mmr_lambda,
            query_context_turns: self.query_context_turns,
            query_context_window_ms: self.query_context_window_ms,
            summarize_idle_gap_ms: self.summarize_idle_gap_ms,
            summarize_split_by_day: self.summarize_split_by_day,
            embed_batch_size: self.embed_batch_size,
            embed_min_interval_ms: self.embed_min_interval_ms,
            decay_enabled: self.decay_enabled,
            daily_decay_rate: self.daily_decay_rate,
            protect_importance_bp: self.protect_importance_bp,
            archive_importance_bp: self.archive_importance_bp,
            archive_min_age_days: self.archive_min_age_days,
            consolidation_enabled: self.consolidation_enabled,
            consolidation_min_age_days: self.consolidation_min_age_days,
            consolidation_max_importance_bp: self.consolidation_max_importance_bp,
            consolidation_similarity: self.consolidation_similarity,
            consolidation_min_group: self.consolidation_min_group,
            agentic_recall_max_steps: self.agentic_recall_max_steps,
            agentic_memorize_enabled: self.agentic_memorize_enabled,
        }
    }
}

impl Default for MemoryRuntimeConfig {
    fn default() -> Self {
        let d = MemoryInfraConfig::default();
        Self {
            auto_embed: d.auto_embed,
            auto_embed_interval_ms: d.auto_embed_interval_ms,
            auto_summarize_rounds: d.auto_summarize_rounds,
            hybrid_prefilter_k: d.hybrid_prefilter_k,
            fts_candidate_limit: d.fts_candidate_limit,
            vector_scan_limit: d.vector_scan_limit,
            graph_candidate_limit: d.graph_candidate_limit,
            recency_reserve: d.recency_reserve,
            mmr_lambda: d.mmr_lambda,
            query_context_turns: d.query_context_turns,
            query_context_window_ms: d.query_context_window_ms,
            summarize_idle_gap_ms: d.summarize_idle_gap_ms,
            summarize_split_by_day: d.summarize_split_by_day,
            embed_batch_size: d.embed_batch_size,
            embed_min_interval_ms: d.embed_min_interval_ms,
            decay_enabled: d.decay_enabled,
            daily_decay_rate: d.daily_decay_rate,
            protect_importance_bp: d.protect_importance_bp,
            archive_importance_bp: d.archive_importance_bp,
            archive_min_age_days: d.archive_min_age_days,
            consolidation_enabled: d.consolidation_enabled,
            consolidation_min_age_days: d.consolidation_min_age_days,
            consolidation_max_importance_bp: d.consolidation_max_importance_bp,
            consolidation_similarity: d.consolidation_similarity,
            consolidation_min_group: d.consolidation_min_group,
            agentic_recall_max_steps: d.agentic_recall_max_steps,
            agentic_memorize_enabled: d.agentic_memorize_enabled,
        }
    }
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AdminWebConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "default_admin_listen")]
    pub listen: String,
    #[serde(default)]
    pub token_env: String,
    /// Explicitly opt into binding a non-loopback address (e.g. `0.0.0.0:8174` inside an
    /// isolated Docker container whose host port mapping stays strictly `127.0.0.1`).
    #[serde(default)]
    pub allow_non_loopback: bool,
}

impl Default for AdminWebConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            listen: default_admin_listen(),
            token_env: String::new(),
            allow_non_loopback: false,
        }
    }
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LoggingFileConfig {
    #[serde(default)]
    pub dir: Option<String>,
    #[serde(default = "default_log_level")]
    pub level: String,
    #[serde(default = "default_max_file_bytes")]
    pub max_file_bytes: u64,
    #[serde(default = "default_max_files")]
    pub max_files: usize,
    #[serde(default)]
    pub wire_debug: bool,
}

impl Default for LoggingFileConfig {
    fn default() -> Self {
        Self {
            dir: None,
            level: default_log_level(),
            max_file_bytes: default_max_file_bytes(),
            max_files: default_max_files(),
            wire_debug: false,
        }
    }
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ServeConfig {
    pub onebot: OneBotConfig,
    #[serde(default)]
    pub persona: Option<PersonaFileConfig>,
    #[serde(default)]
    pub memory: MemoryRuntimeConfig,
    #[serde(default)]
    pub admin: AdminWebConfig,
    #[serde(default)]
    pub logging: LoggingFileConfig,
    #[serde(default)]
    pub segmented_reply: SegmentedReplyConfig,
    #[serde(default)]
    pub global_social: GlobalSocialConfig,
    #[serde(default)]
    pub tools: ToolConfig,
    #[serde(default)]
    pub vision: VisionConfig,
    #[serde(default)]
    pub world_life: WorldLifeConfig,
    #[serde(default)]
    pub proactive_companion: ProactiveCompanionConfig,
    #[serde(default)]
    pub outbound_media: OutboundMediaConfig,
    #[serde(default, alias = "qq_admin")]
    pub channel_admin: ChannelAdminConfig,
    #[serde(default, alias = "qzone")]
    pub social_feed: SocialFeedConfig,
    #[serde(default)]
    pub plugins: PluginsConfig,
    #[serde(default)]
    pub group_gate: GroupGateConfig,
    #[serde(default)]
    pub knowledge: KnowledgeConfig,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OneBotConfig {
    pub instance: String,
    pub listen: String,
    pub path: String,
    pub self_id: String,
    pub token_env: String,
    #[serde(default)]
    pub owner_ids: Vec<String>,
    #[serde(default = "default_true")]
    pub private_chat_enabled: bool,
    #[serde(default)]
    pub private_peers: Vec<String>,
    #[serde(default)]
    pub enabled_groups: Vec<String>,
    #[serde(default)]
    pub provider: Option<String>,
    #[serde(default = "default_role")]
    pub client_role: String,
    #[serde(default = "default_action_timeout_ms")]
    pub action_timeout_ms: u64,
    #[serde(default, rename = "member_ttl_ms")]
    _deprecated_member_ttl_ms: Option<i64>,
    #[serde(default = "default_max_pending_frames")]
    pub max_pending_frames: usize,
    #[serde(default = "default_max_frame_bytes")]
    pub max_frame_bytes: usize,
    #[serde(default)]
    pub group_require_mention: bool,
    #[serde(default)]
    pub group_cooldown_ms: i64,
    #[serde(default)]
    pub private_debounce_ms: i64,
    #[serde(default = "default_private_typing_extend_ms")]
    pub private_typing_extend_ms: i64,
    #[serde(default = "default_private_max_wait_ms")]
    pub private_max_wait_ms: i64,
    #[serde(default)]
    pub group_batch_window_ms: i64,
    #[serde(default = "default_group_batch_max_messages")]
    pub group_batch_max_messages: usize,
    #[serde(default)]
    pub group_natural_join: bool,
    #[serde(default = "default_group_followup_window_ms")]
    pub group_followup_window_ms: i64,
    #[serde(default = "default_group_density_window_ms")]
    pub group_density_window_ms: i64,
    #[serde(default = "default_group_density_max_replies")]
    pub group_density_max_replies: usize,
    #[serde(default = "default_group_fatigue_halflife_ms")]
    pub group_fatigue_halflife_ms: i64,
}

#[derive(Clone, Debug)]
pub struct ValidatedAdminConfig {
    pub enabled: bool,
    pub listen: SocketAddr,
    pub token: String,
    pub allow_non_loopback: bool,
}

#[derive(Clone, Debug)]
pub struct ValidatedLoggingConfig {
    pub dir: Option<std::path::PathBuf>,
    pub level: String,
    pub max_file_bytes: u64,
    pub max_files: usize,
    pub wire_debug: bool,
}

#[derive(Clone, Debug)]
pub struct ValidatedOneBotConfig {
    pub route: Route,
    pub listen: SocketAddr,
    pub path: String,
    pub token: String,
    pub client_role: String,
    pub owner_ids: Vec<String>,
    pub private_chat_enabled: bool,
    pub private_peers: Vec<String>,
    pub enabled_groups: Vec<String>,
    pub provider: Option<String>,
    pub action_timeout_ms: u64,
    pub max_pending_frames: usize,
    pub max_frame_bytes: usize,
    pub group_require_mention: bool,
    pub group_cooldown_ms: i64,
    pub batching: ChatBatchingConfig,
    pub persona: Option<PersonaFileConfig>,
    pub memory: MemoryRuntimeConfig,
    pub admin: Option<ValidatedAdminConfig>,
    pub logging: ValidatedLoggingConfig,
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

pub fn validate_positive_id(raw: &str) -> Result<String, String> {
    if raw.is_empty() || !raw.bytes().all(|b| b.is_ascii_digit()) {
        return Err(format!("invalid positive integer ID: {raw:?}"));
    }
    if raw.starts_with('0') {
        return Err(format!("non-canonical positive integer ID: {raw:?}"));
    }
    let val: u64 = raw
        .parse()
        .map_err(|_| format!("integer ID overflow: {raw:?}"))?;
    if val == 0 {
        return Err("ID must be positive".into());
    }
    Ok(val.to_string())
}

/// Minimal environment-driven bootstrap config when `silian serve` is launched without `--config`.
#[derive(Clone, Debug)]
pub struct EnvBootstrapConfig {
    pub admin: ValidatedAdminConfig,
    pub logging: ValidatedLoggingConfig,
    pub onebot: Option<ValidatedOneBotConfig>,
    pub persona: Option<PersonaFileConfig>,
    pub world_life: WorldLifeConfig,
    pub memory: MemoryRuntimeConfig,
}

fn non_empty_env(key: &str) -> Option<String> {
    std::env::var(key)
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
}

fn parse_env_bool(key: &str) -> bool {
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

impl ServeConfig {
    /// Load minimal zero-config bootstrap strictly from environment variables.
    ///
    /// Required:
    /// - `SILIAN_ADMIN_TOKEN` (literal >= 16 bytes) OR `SILIAN_ADMIN_TOKEN_ENV` (pointing to an env var >= 16 bytes)
    ///
    /// Optional:
    /// - `SILIAN_ADMIN_BIND` (default `127.0.0.1:8174`)
    /// - `SILIAN_ADMIN_ALLOW_NON_LOOPBACK` (`true`/`1`, default `false`)
    /// - `SILIAN_LOG_DIR`, `SILIAN_LOG_LEVEL` (default `info`)
    /// - `SILIAN_PERSONA_DIR` (auto-resolves `persona_origin.toml`, optional `worldbook.toml`, optional `life_profile.toml`)
    /// - `SILIAN_PERSONA_ORIGIN`, `SILIAN_PERSONA_WORLDBOOK` (explicit paths taking precedence over `SILIAN_PERSONA_DIR`)
    /// - `SILIAN_WORLD_DIR` (auto-resolves `world_map.toml`), `SILIAN_WORLD_MAP`, `SILIAN_LIFE_PROFILE`
    /// - OneBot reverse-WS vars (`SILIAN_ONEBOT_LISTEN`, `SILIAN_ONEBOT_SELF_ID`, `SILIAN_ONEBOT_TOKEN` or `SILIAN_ONEBOT_TOKEN_ENV`, `SILIAN_ONEBOT_INSTANCE`, `SILIAN_ONEBOT_PATH`)
    pub fn from_env_minimal() -> Result<EnvBootstrapConfig, String> {
        let admin_bind_raw =
            non_empty_env("SILIAN_ADMIN_BIND").unwrap_or_else(default_admin_listen);
        let listen: SocketAddr = admin_bind_raw
            .parse()
            .map_err(|e| format!("invalid SILIAN_ADMIN_BIND {admin_bind_raw:?}: {e}"))?;
        let allow_non_loopback = parse_env_bool("SILIAN_ADMIN_ALLOW_NON_LOOPBACK");
        if !allow_non_loopback && !listen.ip().is_loopback() {
            return Err(format!(
                "SILIAN_ADMIN_BIND must be a loopback address (127.0.0.1 or ::1) unless SILIAN_ADMIN_ALLOW_NON_LOOPBACK=true, got {}",
                listen.ip()
            ));
        }

        let token = if let Some(direct) = non_empty_env("SILIAN_ADMIN_TOKEN") {
            direct
        } else if let Some(env_name) = non_empty_env("SILIAN_ADMIN_TOKEN_ENV") {
            std::env::var(&env_name)
                .map_err(|_| {
                    format!(
                        "missing admin token env var referenced by SILIAN_ADMIN_TOKEN_ENV: {env_name}"
                    )
                })?
                .trim()
                .to_owned()
        } else {
            return Err(
                "missing SILIAN_ADMIN_TOKEN (or SILIAN_ADMIN_TOKEN_ENV) for zero-config `silian serve`; set a token >= 16 bytes, e.g.:\n  export SILIAN_ADMIN_TOKEN=\"$(openssl rand -hex 24)\""
                    .into(),
            );
        };
        if token.len() < 16 {
            return Err(
                "SILIAN_ADMIN_TOKEN must be at least 16 non-whitespace bytes; generate one with:\n  export SILIAN_ADMIN_TOKEN=\"$(openssl rand -hex 24)\""
                    .into(),
            );
        }

        let admin = ValidatedAdminConfig {
            enabled: true,
            listen,
            token,
            allow_non_loopback,
        };

        let log_level = std::env::var("SILIAN_LOG_LEVEL")
            .ok()
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| matches!(s.as_str(), "trace" | "debug" | "info" | "warn" | "error"))
            .unwrap_or_else(default_log_level);
        let log_dir = non_empty_env("SILIAN_LOG_DIR").map(std::path::PathBuf::from);
        let logging = ValidatedLoggingConfig {
            dir: log_dir,
            level: log_level,
            max_file_bytes: default_max_file_bytes(),
            max_files: default_max_files(),
            wire_debug: false,
        };

        let persona_dir = non_empty_env("SILIAN_PERSONA_DIR");
        if let Some(ref pdir) = persona_dir
            && !Path::new(pdir).is_dir()
        {
            return Err(format!("SILIAN_PERSONA_DIR is not a directory: {pdir:?}"));
        }
        let explicit_persona_origin = non_empty_env("SILIAN_PERSONA_ORIGIN");
        let explicit_persona_worldbook = non_empty_env("SILIAN_PERSONA_WORLDBOOK");
        if let Some(ref op) = explicit_persona_origin
            && !Path::new(op).is_file()
        {
            return Err(format!("SILIAN_PERSONA_ORIGIN not found: {op:?}"));
        }
        if let Some(ref wp) = explicit_persona_worldbook
            && !Path::new(wp).is_file()
        {
            return Err(format!("SILIAN_PERSONA_WORLDBOOK not found: {wp:?}"));
        }

        let persona_origin = match (explicit_persona_origin, persona_dir.as_deref()) {
            (Some(op), _) => Some(op),
            (None, Some(pdir)) => {
                let candidate = Path::new(pdir).join("persona_origin.toml");
                if !candidate.is_file() {
                    return Err(format!(
                        "SILIAN_PERSONA_DIR {pdir:?} is missing required persona_origin.toml (expected {})",
                        candidate.display()
                    ));
                }
                Some(candidate.to_string_lossy().into_owned())
            }
            (None, None) => None,
        };
        let persona_worldbook = match (explicit_persona_worldbook, persona_dir.as_deref()) {
            (Some(wp), _) => Some(wp),
            (None, Some(pdir)) => {
                let candidate = Path::new(pdir).join("worldbook.toml");
                if candidate.is_file() {
                    Some(candidate.to_string_lossy().into_owned())
                } else {
                    None
                }
            }
            (None, None) => None,
        };
        let persona = if persona_origin.is_some() || persona_worldbook.is_some() {
            Some(PersonaFileConfig {
                origin_path: persona_origin,
                worldbook_path: persona_worldbook,
            })
        } else {
            None
        };

        let world_dir = non_empty_env("SILIAN_WORLD_DIR");
        if let Some(ref wdir) = world_dir
            && !Path::new(wdir).is_dir()
        {
            return Err(format!("SILIAN_WORLD_DIR is not a directory: {wdir:?}"));
        }
        let explicit_world_map = non_empty_env("SILIAN_WORLD_MAP");
        if let Some(ref mp) = explicit_world_map
            && !Path::new(mp).is_file()
        {
            return Err(format!("SILIAN_WORLD_MAP not found: {mp:?}"));
        }
        let world_map_path = match (explicit_world_map, world_dir.as_deref()) {
            (Some(mp), _) => Some(mp),
            (None, Some(wdir)) => {
                let candidate = Path::new(wdir).join("world_map.toml");
                if !candidate.is_file() {
                    return Err(format!(
                        "SILIAN_WORLD_DIR {wdir:?} is missing required world_map.toml (expected {})",
                        candidate.display()
                    ));
                }
                Some(candidate.to_string_lossy().into_owned())
            }
            (None, None) => None,
        };
        let explicit_life_profile = non_empty_env("SILIAN_LIFE_PROFILE");
        if let Some(ref lp) = explicit_life_profile
            && !Path::new(lp).is_file()
        {
            return Err(format!("SILIAN_LIFE_PROFILE not found: {lp:?}"));
        }
        let life_profile_path = match explicit_life_profile {
            Some(lp) => Some(lp),
            None if world_map_path.is_some() => persona_dir
                .as_deref()
                .map(|d| Path::new(d).join("life_profile.toml"))
                .filter(|p| p.is_file())
                .or_else(|| {
                    world_dir
                        .as_deref()
                        .map(|d| Path::new(d).join("life_profile.toml"))
                        .filter(|p| p.is_file())
                })
                .map(|p| p.to_string_lossy().into_owned()),
            None => None,
        };
        if life_profile_path.is_some() && world_map_path.is_none() {
            return Err("SILIAN_LIFE_PROFILE requires SILIAN_WORLD_DIR or SILIAN_WORLD_MAP".into());
        }
        let world_life = WorldLifeConfig {
            enabled: world_map_path.is_some() && life_profile_path.is_some(),
            world_map_path,
            life_profile_path,
            ..WorldLifeConfig::default()
        };

        let ob_listen = std::env::var("SILIAN_ONEBOT_LISTEN")
            .ok()
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty());
        let ob_self_id = std::env::var("SILIAN_ONEBOT_SELF_ID")
            .ok()
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty());
        let ob_token_direct = std::env::var("SILIAN_ONEBOT_TOKEN")
            .ok()
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty());
        let ob_token_env = std::env::var("SILIAN_ONEBOT_TOKEN_ENV")
            .ok()
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty());

        let onebot = if ob_listen.is_some()
            || ob_self_id.is_some()
            || ob_token_direct.is_some()
            || ob_token_env.is_some()
        {
            let self_id_raw = ob_self_id.ok_or_else(|| {
                "SILIAN_ONEBOT_SELF_ID is required when OneBot env vars are set".to_owned()
            })?;
            let self_id = validate_positive_id(&self_id_raw)?;
            let ob_listen_str = ob_listen.unwrap_or_else(|| "127.0.0.1:6199".to_owned());
            let ob_addr: SocketAddr = ob_listen_str
                .parse()
                .map_err(|e| format!("invalid SILIAN_ONEBOT_LISTEN {ob_listen_str:?}: {e}"))?;
            let ob_token = if let Some(t) = ob_token_direct {
                t
            } else if let Some(env_k) = ob_token_env {
                let v = std::env::var(&env_k)
                    .map_err(|_| format!("missing OneBot token env var: {env_k}"))?;
                if v.trim().is_empty() {
                    return Err(format!("OneBot token env var {env_k} is empty"));
                }
                v
            } else {
                return Err(
                    "SILIAN_ONEBOT_TOKEN (or SILIAN_ONEBOT_TOKEN_ENV) is required when OneBot env vars are set"
                        .into(),
                );
            };
            let inst = std::env::var("SILIAN_ONEBOT_INSTANCE")
                .ok()
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "qq-default".to_owned());
            if inst.chars().any(char::is_whitespace) || inst.contains(':') || inst == "local:dev" {
                return Err(format!("invalid SILIAN_ONEBOT_INSTANCE: {inst:?}"));
            }
            let path = std::env::var("SILIAN_ONEBOT_PATH")
                .ok()
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "/ws".to_owned());
            if !path.starts_with('/') || path.chars().any(char::is_whitespace) || path.contains('?')
            {
                return Err(format!("invalid SILIAN_ONEBOT_PATH: {path:?}"));
            }
            let owner_ids = std::env::var("SILIAN_ONEBOT_OWNER_IDS")
                .ok()
                .map(|raw| {
                    raw.split(',')
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(validate_positive_id)
                        .collect::<Result<Vec<_>, _>>()
                })
                .transpose()?
                .unwrap_or_default();

            Some(ValidatedOneBotConfig {
                route: Route {
                    instance: inst,
                    self_id,
                },
                listen: ob_addr,
                path,
                token: ob_token,
                client_role: default_role(),
                owner_ids,
                private_chat_enabled: true,
                private_peers: Vec::new(),
                enabled_groups: Vec::new(),
                provider: None,
                action_timeout_ms: default_action_timeout_ms(),
                max_pending_frames: default_max_pending_frames(),
                max_frame_bytes: default_max_frame_bytes(),
                group_require_mention: false,
                group_cooldown_ms: 0,
                batching: ChatBatchingConfig::default(),
                persona: persona.clone(),
                memory: MemoryRuntimeConfig::default(),
                admin: Some(admin.clone()),
                logging: logging.clone(),
                segmented_reply: SegmentedReplyConfig::default(),
                global_social: GlobalSocialConfig::default(),
                tools: ToolConfig::default(),
                vision: VisionConfig::default(),
                world_life: if world_life.enabled {
                    world_life.clone()
                } else {
                    WorldLifeConfig::default()
                },
                proactive_companion: ProactiveCompanionConfig::default(),
                outbound_media: OutboundMediaConfig::default(),
                channel_admin: ChannelAdminConfig::default(),
                social_feed: SocialFeedConfig::default(),
                plugins: PluginsConfig::default(),
                group_gate: GroupGateConfig::default(),
                knowledge: KnowledgeConfig::default(),
            })
        } else {
            None
        };

        Ok(EnvBootstrapConfig {
            admin,
            logging,
            onebot,
            persona,
            world_life,
            memory: MemoryRuntimeConfig::default(),
        })
    }

    pub fn load_and_validate(path: &Path) -> Result<ValidatedOneBotConfig, String> {
        let raw = std::fs::read_to_string(path)
            .map_err(|e| format!("failed to read config {}: {e}", path.display()))?;
        let parsed: ServeConfig =
            toml::from_str(&raw).map_err(|e| format!("invalid TOML config: {e}"))?;
        let mut validated = parsed.onebot.validate()?;

        // Validate optional [persona] paths if present.
        if let Some(p) = &parsed.persona {
            if let Some(op) = &p.origin_path {
                let trimmed = op.trim();
                if trimmed.is_empty() || !Path::new(trimmed).is_file() {
                    return Err(format!("persona.origin_path not found: {trimmed:?}"));
                }
            }
            if let Some(wp) = &p.worldbook_path {
                let trimmed = wp.trim();
                if trimmed.is_empty() || !Path::new(trimmed).is_file() {
                    return Err(format!("persona.worldbook_path not found: {trimmed:?}"));
                }
            }
        }
        validated.persona = parsed.persona;

        // Validate [memory] bounds.
        parsed.memory.to_infra_config().validate()?;
        validated.memory = parsed.memory;

        // Validate optional [segmented_reply] bounds.
        parsed.segmented_reply.validate()?;
        validated.segmented_reply = parsed.segmented_reply;

        // Validate optional [global_social] bounds.
        parsed.global_social.validate()?;
        validated.global_social = parsed.global_social;

        // Validate optional [tools] bounds (including [tools.web_search]).
        parsed.tools.validate()?;
        validated.tools = parsed.tools;

        // Validate optional [vision] bounds.
        parsed.vision.validate()?;
        validated.vision = parsed.vision;

        // Validate optional [world_life] bounds & paths.
        parsed.world_life.validate()?;
        if let Some(mp) = parsed
            .world_life
            .world_map_path
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            && !Path::new(mp).is_file()
        {
            return Err(format!("world_life.world_map_path not found: {mp:?}"));
        }
        if let Some(lp) = parsed
            .world_life
            .life_profile_path
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            && !Path::new(lp).is_file()
        {
            return Err(format!("world_life.life_profile_path not found: {lp:?}"));
        }
        validated.world_life = parsed.world_life;

        // Validate optional [proactive_companion] bounds.
        parsed.proactive_companion.validate()?;
        validated.proactive_companion = parsed.proactive_companion;

        // Validate optional [outbound_media], [channel_admin], [social_feed] bounds.
        parsed.outbound_media.validate()?;
        validated.outbound_media = parsed.outbound_media;
        parsed.channel_admin.validate()?;
        validated.channel_admin = parsed.channel_admin;
        parsed.social_feed.validate()?;
        validated.social_feed = parsed.social_feed;

        // Validate optional [plugins] bounds & startup-locked transport/env rules.
        parsed.plugins.validate()?;
        validated.plugins = parsed.plugins;

        // Validate optional [group_gate] keyword & probability light gate bounds.
        parsed.group_gate.validate()?;
        validated.group_gate = parsed.group_gate;

        // Validate optional [knowledge] domain knowledge base & rules bounds.
        parsed.knowledge.validate()?;
        validated.knowledge = parsed.knowledge;

        // Validate [admin] security boundary: loopback only + token >= 16 bytes.
        if parsed.admin.enabled {
            let addr: SocketAddr = parsed
                .admin
                .listen
                .parse()
                .map_err(|e| format!("invalid admin.listen {:?}: {e}", parsed.admin.listen))?;
            if !parsed.admin.allow_non_loopback && !addr.ip().is_loopback() {
                return Err(format!(
                    "admin.listen must be a loopback address (127.0.0.1 or ::1) unless admin.allow_non_loopback=true, got {}",
                    addr.ip()
                ));
            }
            let env_name = parsed.admin.token_env.trim();
            if env_name.is_empty() || env_name != parsed.admin.token_env {
                return Err("admin.token_env must be a non-empty environment variable name".into());
            }
            let token_raw = std::env::var(env_name)
                .map_err(|_| format!("missing admin token env var: {env_name}"))?;
            let token = token_raw.trim().to_owned();
            if token.len() < 16 {
                return Err(format!(
                    "admin token env var {env_name} must be at least 16 non-whitespace bytes"
                ));
            }
            validated.admin = Some(ValidatedAdminConfig {
                enabled: true,
                listen: addr,
                token,
                allow_non_loopback: parsed.admin.allow_non_loopback,
            });
        }

        // Validate [logging].
        let level_norm = parsed.logging.level.trim().to_ascii_lowercase();
        if !matches!(
            level_norm.as_str(),
            "trace" | "debug" | "info" | "warn" | "error"
        ) {
            return Err(format!("invalid logging.level: {:?}", parsed.logging.level));
        }
        if !(4096..=104_857_600).contains(&parsed.logging.max_file_bytes) {
            return Err("logging.max_file_bytes must be in 4096..=104857600".into());
        }
        if !(1..=30).contains(&parsed.logging.max_files) {
            return Err("logging.max_files must be in 1..=30".into());
        }
        validated.logging = ValidatedLoggingConfig {
            dir: parsed
                .logging
                .dir
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(std::path::PathBuf::from),
            level: level_norm,
            max_file_bytes: parsed.logging.max_file_bytes,
            max_files: parsed.logging.max_files,
            wire_debug: parsed.logging.wire_debug,
        };

        Ok(validated)
    }
}

impl OneBotConfig {
    pub fn validate(&self) -> Result<ValidatedOneBotConfig, String> {
        let inst = self.instance.trim();
        if inst.is_empty()
            || inst != self.instance
            || inst.chars().any(char::is_whitespace)
            || inst == "local:dev"
            || inst.contains(':')
        {
            return Err(format!("invalid onebot.instance: {:?}", self.instance));
        }
        let listen: SocketAddr = self
            .listen
            .parse()
            .map_err(|e| format!("invalid onebot.listen {:?}: {e}", self.listen))?;
        if !self.path.starts_with('/')
            || self.path.chars().any(char::is_whitespace)
            || self.path.contains('?')
        {
            return Err(format!("invalid onebot.path: {:?}", self.path));
        }
        let self_id = validate_positive_id(&self.self_id)?;
        let token_env = self.token_env.trim();
        if token_env.is_empty() || token_env != self.token_env {
            return Err("onebot.token_env must be a non-empty environment variable name".into());
        }
        let token = std::env::var(token_env)
            .map_err(|_| format!("missing OneBot token env var: {token_env}"))?;
        if token.trim().is_empty() {
            return Err(format!("OneBot token env var {token_env} is empty"));
        }
        if self.client_role != "Universal" {
            return Err(format!(
                "unsupported onebot.client_role {:?}; P5 requires Universal",
                self.client_role
            ));
        }
        if self._deprecated_member_ttl_ms.is_some() {
            tracing::warn!(
                instance = %self.instance,
                "onebot.member_ttl_ms is deprecated and ignored; group membership stays valid for the active connection generation"
            );
        }
        if self.action_timeout_ms == 0
            || self.max_pending_frames == 0
            || self.max_frame_bytes < 1024
            || self.group_cooldown_ms < 0
        {
            return Err("invalid timeout, buffer, or cooldown parameter".into());
        }

        let mut owner_set = BTreeSet::new();
        let mut owner_ids = Vec::with_capacity(self.owner_ids.len());
        for o in &self.owner_ids {
            let norm = validate_positive_id(o)?;
            if norm == self_id {
                return Err("owner_ids cannot include self_id".into());
            }
            if !owner_set.insert(norm.clone()) {
                return Err(format!("duplicate owner_id: {norm}"));
            }
            owner_ids.push(norm);
        }

        let mut peer_set = BTreeSet::new();
        let mut private_peers = Vec::with_capacity(self.private_peers.len());
        for p in &self.private_peers {
            let norm = validate_positive_id(p)?;
            if norm == self_id {
                return Err("private_peers cannot include self_id".into());
            }
            if !peer_set.insert(norm.clone()) {
                return Err(format!("duplicate private_peer: {norm}"));
            }
            private_peers.push(norm);
        }

        let mut group_set = BTreeSet::new();
        let mut enabled_groups = Vec::with_capacity(self.enabled_groups.len());
        for g in &self.enabled_groups {
            let norm = validate_positive_id(g)?;
            if !group_set.insert(norm.clone()) {
                return Err(format!("duplicate enabled_group: {norm}"));
            }
            enabled_groups.push(norm);
        }

        let batching = ChatBatchingConfig {
            private_debounce_ms: self.private_debounce_ms,
            private_typing_extend_ms: self.private_typing_extend_ms,
            private_max_wait_ms: self.private_max_wait_ms,
            group_batch_window_ms: self.group_batch_window_ms,
            group_batch_max_messages: self.group_batch_max_messages,
            group_natural_join: self.group_natural_join,
            group_followup_window_ms: self.group_followup_window_ms,
            group_density_window_ms: self.group_density_window_ms,
            group_density_max_replies: self.group_density_max_replies,
            group_fatigue_halflife_ms: self.group_fatigue_halflife_ms,
        };
        batching.validate()?;

        Ok(ValidatedOneBotConfig {
            route: Route {
                instance: inst.to_owned(),
                self_id,
            },
            listen,
            path: self.path.clone(),
            token,
            client_role: self.client_role.clone(),
            owner_ids,
            private_chat_enabled: self.private_chat_enabled,
            private_peers,
            enabled_groups,
            provider: self.provider.clone(),
            action_timeout_ms: self.action_timeout_ms,
            max_pending_frames: self.max_pending_frames,
            max_frame_bytes: self.max_frame_bytes,
            group_require_mention: self.group_require_mention,
            group_cooldown_ms: self.group_cooldown_ms,
            batching,
            persona: None,
            memory: MemoryRuntimeConfig::default(),
            admin: None,
            logging: ValidatedLoggingConfig {
                dir: None,
                level: default_log_level(),
                max_file_bytes: default_max_file_bytes(),
                max_files: default_max_files(),
                wire_debug: false,
            },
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
        })
    }
}

#[cfg(test)]
#[allow(unsafe_code)]
mod tests {
    use super::*;

    fn base_cfg() -> OneBotConfig {
        toml::from_str(
            r#"
instance = "qq-cb"
listen = "127.0.0.1:6199"
path = "/ws"
self_id = "9000"
token_env = "SILIAN_TEST_CB_CFG_TOKEN"
private_peers = ["1001"]
enabled_groups = ["2001"]
"#,
        )
        .unwrap()
    }

    #[test]
    fn batching_config_defaults_and_bounds() {
        // SAFETY: unit test sets a dedicated test-only env var name.
        unsafe { std::env::set_var("SILIAN_TEST_CB_CFG_TOKEN", "secret") };
        let def = base_cfg().validate().unwrap();
        assert_eq!(def.batching, ChatBatchingConfig::default());
        assert_eq!(def.batching.private_debounce_ms, 0);
        assert_eq!(def.batching.group_batch_window_ms, 0);
        assert!(!def.batching.group_natural_join);

        let mut bad = base_cfg();
        bad.private_debounce_ms = 3_000;
        bad.private_max_wait_ms = 2_000;
        assert!(bad.validate().is_err());

        let mut bad2 = base_cfg();
        bad2.group_batch_max_messages = 0;
        assert!(bad2.validate().is_err());

        let mut bad3 = base_cfg();
        bad3.private_max_wait_ms = 20_000;
        assert!(bad3.validate().is_err());

        let mut bad4 = base_cfg();
        bad4.group_density_window_ms = 0;
        assert!(bad4.validate().is_err());
    }

    #[test]
    fn segmented_reply_toml_defaults_and_bounds() {
        // SAFETY: test-dedicated env var name.
        unsafe { std::env::set_var("SILIAN_TEST_SR_CFG_TOKEN", "secret") };
        let dir = std::env::temp_dir().join(format!(
            "silian-sr-cfg-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();

        let base_path = dir.join("default.toml");
        std::fs::write(
            &base_path,
            r#"
[onebot]
instance = "qq-sr"
listen = "127.0.0.1:6199"
path = "/ws"
self_id = "9000"
token_env = "SILIAN_TEST_SR_CFG_TOKEN"
private_peers = ["1001"]
"#,
        )
        .unwrap();
        let def = ServeConfig::load_and_validate(&base_path).unwrap();
        assert!(!def.segmented_reply.enabled);
        assert_eq!(def.segmented_reply, SegmentedReplyConfig::default());

        let enabled_path = dir.join("enabled.toml");
        std::fs::write(
            &enabled_path,
            r#"
[onebot]
instance = "qq-sr"
listen = "127.0.0.1:6199"
path = "/ws"
self_id = "9000"
token_env = "SILIAN_TEST_SR_CFG_TOKEN"
private_peers = ["1001"]

[segmented_reply]
enabled = true
max_segments = 4
split_mode = "words"
split_words = ["||", "。"]
interval_method = "random"
min_interval_ms = 500
max_interval_ms = 1800
"#,
        )
        .unwrap();
        let ok = ServeConfig::load_and_validate(&enabled_path).unwrap();
        assert!(ok.segmented_reply.enabled);
        assert_eq!(ok.segmented_reply.max_segments, 4);
        assert_eq!(
            ok.segmented_reply.split_mode,
            silian_protocol::SplitMode::Words
        );
        assert_eq!(
            ok.segmented_reply.interval_method,
            silian_protocol::IntervalMethod::Random
        );

        let bad_path = dir.join("bad.toml");
        std::fs::write(
            &bad_path,
            r#"
[onebot]
instance = "qq-sr"
listen = "127.0.0.1:6199"
path = "/ws"
self_id = "9000"
token_env = "SILIAN_TEST_SR_CFG_TOKEN"
private_peers = ["1001"]

[segmented_reply]
enabled = true
min_interval_ms = 5000
max_interval_ms = 1000
"#,
        )
        .unwrap();
        assert!(ServeConfig::load_and_validate(&bad_path).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn global_social_toml_defaults_and_bounds() {
        // SAFETY: dedicated test-only env var name.
        unsafe { std::env::set_var("SILIAN_TEST_GS_CFG_TOKEN", "secret-gs") };
        let dir = std::env::temp_dir().join(format!(
            "silian-gs-cfg-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();

        let def_path = dir.join("default.toml");
        std::fs::write(
            &def_path,
            r#"
[onebot]
instance = "qq-gs"
listen = "127.0.0.1:6199"
path = "/ws"
self_id = "9000"
token_env = "SILIAN_TEST_GS_CFG_TOKEN"
private_peers = ["1001"]
"#,
        )
        .unwrap();
        let def = ServeConfig::load_and_validate(&def_path).unwrap();
        assert_eq!(def.global_social, GlobalSocialConfig::default());
        assert!(def.global_social.group_to_private_enabled);
        assert!(def.global_social.private_to_group_deliberate_enabled);
        assert!(def.global_social.shareable_profile_in_group_enabled);

        let custom_path = dir.join("custom.toml");
        std::fs::write(
            &custom_path,
            r#"
[onebot]
instance = "qq-gs"
listen = "127.0.0.1:6199"
path = "/ws"
self_id = "9000"
token_env = "SILIAN_TEST_GS_CFG_TOKEN"
private_peers = ["1001"]

[global_social]
group_to_private_enabled = false
group_to_private_window_ms = 3600000
max_group_to_private_items = 4
private_to_group_deliberate_enabled = true
shareable_profile_in_group_enabled = true
max_private_context_items = 3
max_shareable_profile_items = 2
"#,
        )
        .unwrap();
        let custom = ServeConfig::load_and_validate(&custom_path).unwrap();
        assert!(!custom.global_social.group_to_private_enabled);
        assert_eq!(custom.global_social.group_to_private_window_ms, 3_600_000);
        assert_eq!(custom.global_social.max_group_to_private_items, 4);
        assert_eq!(custom.global_social.max_private_context_items, 3);
        assert_eq!(custom.global_social.max_shareable_profile_items, 2);

        let bad_path = dir.join("bad.toml");
        std::fs::write(
            &bad_path,
            r#"
[onebot]
instance = "qq-gs"
listen = "127.0.0.1:6199"
path = "/ws"
self_id = "9000"
token_env = "SILIAN_TEST_GS_CFG_TOKEN"
private_peers = ["1001"]

[global_social]
group_to_private_window_ms = 1000
"#,
        )
        .unwrap();
        assert!(ServeConfig::load_and_validate(&bad_path).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn deprecated_member_ttl_ms_and_role_cache_ttl_ms_ignored_cleanly() {
        // SAFETY: unit test sets a dedicated test-only env var name.
        unsafe { std::env::set_var("SILIAN_TEST_LEGACY_TTL_TOKEN", "secret-legacy-token") };
        let dir = std::env::temp_dir().join(format!("silian-legacy-ttl-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let legacy_path = dir.join("legacy.toml");
        std::fs::write(
            &legacy_path,
            r#"
[onebot]
instance = "qq-legacy"
listen = "127.0.0.1:6199"
path = "/ws"
self_id = "9000"
token_env = "SILIAN_TEST_LEGACY_TTL_TOKEN"
private_peers = ["1001"]
enabled_groups = ["2001"]
member_ttl_ms = 300000

[qq_admin]
permission_awareness_enabled = true
role_cache_ttl_ms = 120000
"#,
        )
        .unwrap();
        let loaded = ServeConfig::load_and_validate(&legacy_path).unwrap();
        assert_eq!(loaded.route.instance, "qq-legacy");
        assert_eq!(loaded.channel_admin, ChannelAdminConfig::default());
        // Serializing ChannelAdminConfig omits deprecated role_cache_ttl_ms, and legacy SQLite JSON reads cleanly.
        let serialized = serde_json::to_string(&loaded.channel_admin).unwrap();
        assert!(!serialized.contains("role_cache_ttl_ms"));
        let from_legacy_json: ChannelAdminConfig = serde_json::from_str(
            r#"{"permission_awareness_enabled":true,"proactive_moderation_enabled":false,"mute_window_ms":600000,"max_mutes_per_window":6,"default_mute_seconds":60,"max_mute_seconds":86400,"role_cache_ttl_ms":120000}"#,
        )
        .unwrap();
        assert!(!from_legacy_json.proactive_moderation_enabled);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ops_02_admin_allow_non_loopback_validation() {
        // SAFETY: unit test sets dedicated test-only env var names.
        unsafe {
            std::env::set_var("SILIAN_TEST_OPS02_OB_TOKEN", "secret-ops02-ob-token");
            std::env::set_var(
                "SILIAN_TEST_OPS02_ADMIN_TOKEN",
                "secret-ops02-admin-token-16b",
            );
        }
        let dir = std::env::temp_dir().join(format!("silian-ops02-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();

        let bad_path = dir.join("bad.toml");
        std::fs::write(
            &bad_path,
            r#"
[onebot]
instance = "qq-ops02"
listen = "0.0.0.0:6199"
path = "/ws"
self_id = "9000"
token_env = "SILIAN_TEST_OPS02_OB_TOKEN"

[admin]
enabled = true
listen = "0.0.0.0:8174"
token_env = "SILIAN_TEST_OPS02_ADMIN_TOKEN"
"#,
        )
        .unwrap();
        assert!(
            ServeConfig::load_and_validate(&bad_path).is_err(),
            "non-loopback admin.listen must fail closed when allow_non_loopback is omitted/false"
        );

        let good_path = dir.join("good.toml");
        std::fs::write(
            &good_path,
            r#"
[onebot]
instance = "qq-ops02"
listen = "0.0.0.0:6199"
path = "/ws"
self_id = "9000"
token_env = "SILIAN_TEST_OPS02_OB_TOKEN"

[admin]
enabled = true
listen = "0.0.0.0:8174"
token_env = "SILIAN_TEST_OPS02_ADMIN_TOKEN"
allow_non_loopback = true
"#,
        )
        .unwrap();
        let loaded = ServeConfig::load_and_validate(&good_path).unwrap();
        let admin = loaded.admin.expect("admin config expected");
        assert!(admin.allow_non_loopback);
        assert_eq!(admin.listen.to_string(), "0.0.0.0:8174");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn knowledge_toml_defaults_and_bounds() {
        // SAFETY: unit test sets a dedicated test-only env var name.
        unsafe { std::env::set_var("SILIAN_TEST_KB_CFG_TOKEN", "secret-kb-token") };
        let dir = std::env::temp_dir().join(format!("silian-kb-cfg-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();

        let default_path = dir.join("default.toml");
        std::fs::write(
            &default_path,
            r#"
[onebot]
instance = "qq-kb"
listen = "127.0.0.1:6199"
path = "/ws"
self_id = "9000"
token_env = "SILIAN_TEST_KB_CFG_TOKEN"
private_peers = ["1001"]
"#,
        )
        .unwrap();
        let def = ServeConfig::load_and_validate(&default_path).unwrap();
        assert_eq!(def.knowledge, KnowledgeConfig::default());
        assert!(def.knowledge.enabled);
        assert_eq!(def.knowledge.max_notes_per_namespace, 200);
        assert_eq!(def.knowledge.l4_rules_max_chars, 600);

        let custom_path = dir.join("custom.toml");
        std::fs::write(
            &custom_path,
            r#"
[onebot]
instance = "qq-kb"
listen = "127.0.0.1:6199"
path = "/ws"
self_id = "9000"
token_env = "SILIAN_TEST_KB_CFG_TOKEN"
private_peers = ["1001"]

[knowledge]
enabled = false
rules_dir = "/tmp/silian-kb-rules"
max_notes_per_namespace = 500
max_note_body_chars = 2400
max_revisions_per_note = 12
l4_rules_max_chars = 450
l4_recall_max_notes = 2
l4_recall_max_total_chars = 700
"#,
        )
        .unwrap();
        let custom = ServeConfig::load_and_validate(&custom_path).unwrap();
        assert!(!custom.knowledge.enabled);
        assert_eq!(
            custom.knowledge.rules_dir.as_deref(),
            Some("/tmp/silian-kb-rules")
        );
        assert_eq!(custom.knowledge.max_notes_per_namespace, 500);
        assert_eq!(custom.knowledge.max_note_body_chars, 2400);
        assert_eq!(custom.knowledge.max_revisions_per_note, 12);
        assert_eq!(custom.knowledge.l4_rules_max_chars, 450);
        assert_eq!(custom.knowledge.l4_recall_max_notes, 2);
        assert_eq!(custom.knowledge.l4_recall_max_total_chars, 700);

        let bad_quota_path = dir.join("bad_quota.toml");
        std::fs::write(
            &bad_quota_path,
            r#"
[onebot]
instance = "qq-kb"
listen = "127.0.0.1:6199"
path = "/ws"
self_id = "9000"
token_env = "SILIAN_TEST_KB_CFG_TOKEN"
private_peers = ["1001"]

[knowledge]
max_notes_per_namespace = 5
"#,
        )
        .unwrap();
        assert!(ServeConfig::load_and_validate(&bad_quota_path).is_err());

        let bad_recall_path = dir.join("bad_recall.toml");
        std::fs::write(
            &bad_recall_path,
            r#"
[onebot]
instance = "qq-kb"
listen = "127.0.0.1:6199"
path = "/ws"
self_id = "9000"
token_env = "SILIAN_TEST_KB_CFG_TOKEN"
private_peers = ["1001"]

[knowledge]
l4_recall_max_notes = 8
"#,
        )
        .unwrap();
        assert!(ServeConfig::load_and_validate(&bad_recall_path).is_err());

        let bad_dir_path = dir.join("bad_dir.toml");
        std::fs::write(
            &bad_dir_path,
            r#"
[onebot]
instance = "qq-kb"
listen = "127.0.0.1:6199"
path = "/ws"
self_id = "9000"
token_env = "SILIAN_TEST_KB_CFG_TOKEN"
private_peers = ["1001"]

[knowledge]
rules_dir = "   "
"#,
        )
        .unwrap();
        assert!(ServeConfig::load_and_validate(&bad_dir_path).is_err());

        let _ = std::fs::remove_dir_all(&dir);
    }

    static ENV_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    struct ScopedEnv {
        _guard: std::sync::MutexGuard<'static, ()>,
        saved: Vec<(String, Option<String>)>,
    }

    impl ScopedEnv {
        fn lock(keys: &[&str]) -> Self {
            let guard = ENV_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            let saved = keys
                .iter()
                .map(|k| ((*k).to_owned(), std::env::var(k).ok()))
                .collect();
            for k in keys {
                // SAFETY: protected by ENV_TEST_LOCK within single-process unit tests.
                unsafe { std::env::remove_var(k) };
            }
            Self {
                _guard: guard,
                saved,
            }
        }

        fn set(&self, k: &str, v: &str) {
            // SAFETY: protected by ENV_TEST_LOCK within single-process unit tests.
            unsafe { std::env::set_var(k, v) };
        }

        fn remove(&self, k: &str) {
            // SAFETY: protected by ENV_TEST_LOCK within single-process unit tests.
            unsafe { std::env::remove_var(k) };
        }
    }

    impl Drop for ScopedEnv {
        fn drop(&mut self) {
            for (k, v) in &self.saved {
                match v {
                    Some(val) => {
                        // SAFETY: protected by ENV_TEST_LOCK within single-process unit tests.
                        unsafe { std::env::set_var(k, val) };
                    }
                    None => {
                        // SAFETY: protected by ENV_TEST_LOCK within single-process unit tests.
                        unsafe { std::env::remove_var(k) };
                    }
                }
            }
        }
    }

    #[test]
    fn env_minimal_missing_admin_token_suggests_openssl_oneliner() {
        let _env = ScopedEnv::lock(&[
            "SILIAN_ADMIN_TOKEN",
            "SILIAN_ADMIN_TOKEN_ENV",
            "SILIAN_ADMIN_BIND",
            "SILIAN_ADMIN_ALLOW_NON_LOOPBACK",
            "SILIAN_PERSONA_DIR",
            "SILIAN_PERSONA_ORIGIN",
            "SILIAN_PERSONA_WORLDBOOK",
            "SILIAN_WORLD_DIR",
            "SILIAN_WORLD_MAP",
            "SILIAN_LIFE_PROFILE",
            "SILIAN_ONEBOT_LISTEN",
            "SILIAN_ONEBOT_SELF_ID",
            "SILIAN_ONEBOT_TOKEN",
            "SILIAN_ONEBOT_TOKEN_ENV",
        ]);
        let err = ServeConfig::from_env_minimal().unwrap_err();
        assert!(
            err.contains(r#"export SILIAN_ADMIN_TOKEN="$(openssl rand -hex 24)""#),
            "expected actionable openssl hint in error, got: {err}"
        );
    }

    #[test]
    fn env_minimal_resolves_persona_dir_and_world_dir_with_precedence() {
        let env = ScopedEnv::lock(&[
            "SILIAN_ADMIN_TOKEN",
            "SILIAN_ADMIN_TOKEN_ENV",
            "SILIAN_ADMIN_BIND",
            "SILIAN_ADMIN_ALLOW_NON_LOOPBACK",
            "SILIAN_PERSONA_DIR",
            "SILIAN_PERSONA_ORIGIN",
            "SILIAN_PERSONA_WORLDBOOK",
            "SILIAN_WORLD_DIR",
            "SILIAN_WORLD_MAP",
            "SILIAN_LIFE_PROFILE",
            "SILIAN_ONEBOT_LISTEN",
            "SILIAN_ONEBOT_SELF_ID",
            "SILIAN_ONEBOT_TOKEN",
            "SILIAN_ONEBOT_TOKEN_ENV",
        ]);
        env.set("SILIAN_ADMIN_TOKEN", "test-ergo-admin-token-0123456789");

        let root = std::env::temp_dir().join(format!("silian-env-dirs-{}", uuid::Uuid::new_v4()));
        let p_dir = root.join("persona");
        let p_min_dir = root.join("persona-minimal");
        let p_empty_dir = root.join("persona-empty");
        let w_dir = root.join("world");
        let w_empty_dir = root.join("world-empty");
        std::fs::create_dir_all(&p_dir).unwrap();
        std::fs::create_dir_all(&p_min_dir).unwrap();
        std::fs::create_dir_all(&p_empty_dir).unwrap();
        std::fs::create_dir_all(&w_dir).unwrap();
        std::fs::create_dir_all(&w_empty_dir).unwrap();

        let p_origin = p_dir.join("persona_origin.toml");
        let p_wb = p_dir.join("worldbook.toml");
        let p_life = p_dir.join("life_profile.toml");
        let custom_origin = root.join("custom_origin.toml");
        let custom_wb = root.join("custom_wb.toml");
        let w_map = w_dir.join("world_map.toml");
        let custom_map = root.join("custom_map.toml");
        let custom_life = root.join("custom_life.toml");
        for f in [
            &p_origin,
            &p_wb,
            &p_life,
            &custom_origin,
            &custom_wb,
            &w_map,
            &custom_map,
            &custom_life,
            &p_min_dir.join("persona_origin.toml"),
        ] {
            std::fs::write(f, "# stub\n").unwrap();
        }

        // 1. SILIAN_PERSONA_DIR + SILIAN_WORLD_DIR resolve all 4 files and enable world_life.
        env.set("SILIAN_PERSONA_DIR", &p_dir.to_string_lossy());
        env.set("SILIAN_WORLD_DIR", &w_dir.to_string_lossy());
        let cfg = ServeConfig::from_env_minimal().unwrap();
        let persona = cfg.persona.expect("persona expected");
        assert_eq!(
            persona.origin_path.as_deref(),
            Some(p_origin.to_string_lossy().as_ref())
        );
        assert_eq!(
            persona.worldbook_path.as_deref(),
            Some(p_wb.to_string_lossy().as_ref())
        );
        assert!(cfg.world_life.enabled);
        assert_eq!(
            cfg.world_life.world_map_path.as_deref(),
            Some(w_map.to_string_lossy().as_ref())
        );
        assert_eq!(
            cfg.world_life.life_profile_path.as_deref(),
            Some(p_life.to_string_lossy().as_ref())
        );

        // 2. Explicit SILIAN_PERSONA_ORIGIN / WORLDBOOK / WORLD_MAP / LIFE_PROFILE take precedence.
        env.set("SILIAN_PERSONA_ORIGIN", &custom_origin.to_string_lossy());
        env.set("SILIAN_PERSONA_WORLDBOOK", &custom_wb.to_string_lossy());
        env.set("SILIAN_WORLD_MAP", &custom_map.to_string_lossy());
        env.set("SILIAN_LIFE_PROFILE", &custom_life.to_string_lossy());
        let override_cfg = ServeConfig::from_env_minimal().unwrap();
        let override_persona = override_cfg.persona.expect("persona expected");
        assert_eq!(
            override_persona.origin_path.as_deref(),
            Some(custom_origin.to_string_lossy().as_ref())
        );
        assert_eq!(
            override_persona.worldbook_path.as_deref(),
            Some(custom_wb.to_string_lossy().as_ref())
        );
        assert_eq!(
            override_cfg.world_life.world_map_path.as_deref(),
            Some(custom_map.to_string_lossy().as_ref())
        );
        assert_eq!(
            override_cfg.world_life.life_profile_path.as_deref(),
            Some(custom_life.to_string_lossy().as_ref())
        );

        // 3. SILIAN_PERSONA_DIR alone (without worldbook or SILIAN_WORLD_DIR) succeeds cleanly.
        env.remove("SILIAN_PERSONA_ORIGIN");
        env.remove("SILIAN_PERSONA_WORLDBOOK");
        env.remove("SILIAN_WORLD_DIR");
        env.remove("SILIAN_WORLD_MAP");
        env.remove("SILIAN_LIFE_PROFILE");
        env.set("SILIAN_PERSONA_DIR", &p_min_dir.to_string_lossy());
        let min_cfg = ServeConfig::from_env_minimal().unwrap();
        let min_persona = min_cfg.persona.expect("persona expected");
        assert!(min_persona.origin_path.is_some());
        assert!(min_persona.worldbook_path.is_none());
        assert!(!min_cfg.world_life.enabled);
        assert!(min_cfg.world_life.world_map_path.is_none());
        assert!(min_cfg.world_life.life_profile_path.is_none());

        // 4. SILIAN_WORLD_DIR alone (without life_profile.toml) loads world_map_path with enabled=false.
        env.remove("SILIAN_PERSONA_DIR");
        env.set("SILIAN_WORLD_DIR", &w_dir.to_string_lossy());
        let map_only_cfg = ServeConfig::from_env_minimal().unwrap();
        assert!(!map_only_cfg.world_life.enabled);
        assert_eq!(
            map_only_cfg.world_life.world_map_path.as_deref(),
            Some(w_map.to_string_lossy().as_ref())
        );
        assert!(map_only_cfg.world_life.life_profile_path.is_none());

        // 5. Missing persona_origin.toml or world_map.toml returns clear error.
        env.set("SILIAN_PERSONA_DIR", &p_empty_dir.to_string_lossy());
        let p_err = ServeConfig::from_env_minimal().unwrap_err();
        assert!(
            p_err.contains("persona_origin.toml"),
            "expected persona_origin.toml error, got: {p_err}"
        );
        env.remove("SILIAN_PERSONA_DIR");
        env.set("SILIAN_WORLD_DIR", &w_empty_dir.to_string_lossy());
        let w_err = ServeConfig::from_env_minimal().unwrap_err();
        assert!(
            w_err.contains("world_map.toml"),
            "expected world_map.toml error, got: {w_err}"
        );

        let _ = std::fs::remove_dir_all(&root);
    }
}
