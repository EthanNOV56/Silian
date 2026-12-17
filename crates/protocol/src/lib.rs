pub mod channel_native;
pub mod group_gate;
pub mod knowledge;
pub mod media;
pub mod persona_visuals;
pub mod plugin;
pub mod proactive;
pub mod provider;
pub mod runtime_settings;
pub mod segmented;
pub mod social;
pub mod tools;
pub mod world_life;
pub use channel_native::{
    AdminChannelAdminAuditsQuery, AdminSocialFeedAuditsQuery, AdminSocialFeedPreviewReq,
    CardRefData, ChannelAdapter, ChannelAdminConfig,
    ChannelCapabilities as ChannelAdapterCapabilities, ChannelConnectionStatus, ChannelControl,
    ChannelDescriptor, ChannelError, ChannelGroupRole, ChannelKind, ChannelProxyConfig,
    GroupMemberInfo, GroupRole, OutboundMediaConfig, OutboundSegment, SocialFeedCommentView,
    SocialFeedConfig, SocialFeedPostView,
};
pub use group_gate::{GroupGateConfig, GroupGateOverride};
pub use knowledge::{
    AdminKbNotesQuery, AdminKbRollbackReq, DEFAULT_KB_L4_RECALL_MAX_NOTES,
    DEFAULT_KB_L4_RECALL_MAX_TOTAL_CHARS, DEFAULT_KB_L4_RULES_MAX_CHARS,
    DEFAULT_KB_MAX_NOTE_BODY_CHARS, DEFAULT_KB_MAX_NOTES_PER_NAMESPACE,
    DEFAULT_KB_MAX_REVISIONS_PER_NOTE, KbConfidence, KbNoteDto, KbNoteRevisionDto, KbSearchHit,
    KbUpsertReq, KnowledgeConfig, MAX_KB_RULES_FILE_BYTES, MAX_KB_SUMMARY_CHARS, MAX_KB_TAG_CHARS,
    MAX_KB_TAGS, MAX_KB_TITLE_CHARS, derive_kb_slug, validate_kb_namespace, validate_kb_slug,
};
pub use media::{
    AdminVisionAssetsQuery, AdminVisionAuditsQuery, DEFAULT_VISION_API_KEY_ENV,
    FetchedMediaPayload, ImageRefData, VisionConfig, VisionDetail,
};
pub use persona_visuals::{
    LivingSelfEvidenceView, LivingSelfEvolveResp, LivingSelfManualUpdateReq,
    LivingSelfOverviewResp, LivingSelfPinsReq, LivingSelfRollbackReq, LivingSelfStateDto,
    LivingSelfVersionView, PersonaMoodView, ProtectionGateUpdateReq, ProtectionGateView,
    VisualAssetCategoryDto, VisualAssetCreateReq, VisualAssetFileBlob, VisualAssetUpdateReq,
    VisualAssetView,
};
pub use plugin::{
    AdminPluginAuditsQuery, MAX_PLUGIN_ENTRIES, MAX_PLUGIN_SETTINGS_BYTES, PluginEntryConfig,
    PluginHostCapability, PluginHotConfigUpdate, PluginKind, PluginLifecycleStatus,
    PluginTransport, PluginsConfig, is_sensitive_env_key, validate_env_var_name,
    validate_feature_name, validate_loopback_http_endpoint, validate_plugin_id,
    validate_plugin_settings,
};
pub use proactive::{ProactiveCandidateCreateReq, ProactiveCompanionConfig};
pub use provider::{
    AUX_SLOTS, AuthMode, CORE_ROLE_SLOTS, CURRENT_SCHEMA_VERSION, DEFAULT_MAX_CALLS_PER_RUN,
    DEFAULT_MAX_CALLS_PER_TURN, DEFAULT_NO_PROXY, DEFAULT_TURN_TIMEOUT_MS, GlobalLimitsDto,
    GlobalProxyMode, HubHealthSummary, LIMITS_SLOT_KEY, MEDIA_SLOTS, ModelCapability,
    ModelInstanceRow, ModelInstanceUpsertReq, ModelInstanceView, ModelRoutingSlotRow,
    NetworkProxyConfigDto, ProviderProtocol, ProviderSourceRow, ProviderSourceUpsertReq,
    ProviderSourceView, ProviderStoreState, ProviderTestReq, ProviderTestResp,
    ProvidersOverviewResp, ProxyMode, RoutingSlotPatch, RoutingSlotView, RoutingUpdateReq,
    SecretStatus, SlotBindingMode, SlotMeta, TEXT_SUBTASK_SLOTS, all_slot_metas,
    is_valid_provider_identifier, slot_meta,
};
pub use runtime_settings::{LoggingRuntimeConfig, OneBotBehaviorConfig, OutboundMediaHotConfig};
pub use segmented::{
    IntervalMethod, ReplyOrigin, SegmentedPart, SegmentedReplyConfig, SegmentedReplyPreviewReq,
    SplitMode, compute_part_delay_ms, plan_segmented_reply,
};
pub use silian_channel_api::Error;
pub use social::{
    AdminDisclosureQuery, CrossChatSnippet, DisclosureLevel, GlobalSocialConfig,
    MemoryDisclosureUpsert, ProfileCategory,
};
pub use tools::{
    DEFAULT_DEEPSEEK_SEARCH_ENDPOINT, DEFAULT_SEARCH_API_KEY_ENV, SideEffectClass, ToolAuditQuery,
    ToolConfig, ToolSpec, ToolWireMode, WebSearchConfig,
};
pub use world_life::{
    AdminWorldLifeWakeReq, DEFAULT_OPEN_METEO_ENDPOINT, ExternalActivityLockReq,
    ExternalAnchorConfig, SharedWorldEventDto, SharedWorldEventsImportReq, SharedWorldEventsQuery,
    WorldLifeConfig,
};

use serde::{Deserialize, Serialize};
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct ActorId(pub String);
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct ConversationId(pub String);
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct InputId(pub String);
#[derive(Serialize)]
pub struct Session {
    pub token: String,
    pub actor_id: ActorId,
}
#[derive(Serialize)]
pub enum Kind {
    #[serde(rename = "private")]
    Private,
    #[serde(rename = "group")]
    Group,
}
#[derive(Serialize)]
pub struct Conversation {
    pub id: ConversationId,
    pub kind: Kind,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Message {
    pub client_message_id: String,
    pub text: String,
    #[serde(default)]
    pub mention_self: bool,
    #[serde(default)]
    pub reply_to: Option<String>,
}
#[derive(Debug, Serialize)]
pub struct Event {
    pub seq: i64,
    #[serde(rename = "type")]
    pub kind: String,
    pub message_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub input_id: Option<InputId>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub actor_id: Option<ActorId>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub action_id: Option<String>,
    pub text: String,
}
pub trait Sessions: Send + Sync + 'static {
    fn issue(&self, identity: ActorId) -> Result<Session, Error>;
    fn conversations(&self, token: &str) -> Result<Vec<Conversation>, Error>;
    fn events(&self, token: &str, id: &ConversationId, after: i64) -> Result<Vec<Event>, Error>;
    fn receive(&self, token: &str, id: ConversationId, message: Message) -> Result<InputId, Error>;
    fn advance_clock(&self, _now: i64) -> Result<Option<i64>, Error> {
        Err(Error::Unauthorized)
    }
    fn current_clock(&self) -> Result<i64, Error> {
        Err(Error::Unauthorized)
    }
}

impl<T: Sessions + ?Sized> Sessions for std::sync::Arc<T> {
    fn issue(&self, identity: ActorId) -> Result<Session, Error> {
        (**self).issue(identity)
    }
    fn conversations(&self, token: &str) -> Result<Vec<Conversation>, Error> {
        (**self).conversations(token)
    }
    fn events(&self, token: &str, id: &ConversationId, after: i64) -> Result<Vec<Event>, Error> {
        (**self).events(token, id, after)
    }
    fn receive(&self, token: &str, id: ConversationId, message: Message) -> Result<InputId, Error> {
        (**self).receive(token, id, message)
    }
    fn advance_clock(&self, now: i64) -> Result<Option<i64>, Error> {
        (**self).advance_clock(now)
    }
    fn current_clock(&self) -> Result<i64, Error> {
        (**self).current_clock()
    }
}

#[derive(Clone, Debug)]
pub struct DeliveryRequest {
    pub action: String,
    pub number: i64,
    pub target: ConversationId,
    pub message: String,
    pub text: String,
}
pub enum Outcome {
    Confirmed(String),
    NotExecuted { retryable: bool },
    Unknown,
}
pub enum Reconcile {
    Found(String),
    ProvenAbsent,
    Inconclusive,
}
#[derive(Clone, Copy)]
pub struct ChannelCapabilities {
    pub reliable_idempotency: bool,
    pub lookup_by_action: bool,
}
pub trait Channel {
    fn capabilities(&self) -> ChannelCapabilities;
    fn send(&self, request: &DeliveryRequest) -> Outcome;
    fn reconcile(&self, action: &str) -> Reconcile;
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct Route {
    pub instance: String,
    pub self_id: String,
}

impl Route {
    pub fn local() -> Self {
        Self {
            instance: "local:dev".into(),
            self_id: "local".into(),
        }
    }

    pub fn is_local(&self) -> bool {
        self.instance == "local:dev" && self.self_id == "local"
    }

    pub fn namespace(&self) -> String {
        if self.is_local() {
            "local:dev".into()
        } else {
            format!("onebot:{}:{}", self.instance, self.self_id)
        }
    }

    pub fn actor_id(&self, user_id: &str) -> ActorId {
        if self.is_local() {
            ActorId(user_id.into())
        } else {
            ActorId(format!("{}:user:{}", self.namespace(), user_id))
        }
    }

    pub fn conversation_id(&self, peer: &Peer) -> ConversationId {
        match peer {
            Peer::Private(uid) => ConversationId(format!("{}:private:{}", self.namespace(), uid)),
            Peer::Group(gid) => ConversationId(format!("{}:group:{}", self.namespace(), gid)),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum Peer {
    Private(String),
    Group(String),
}

impl Peer {
    pub fn kind_str(&self) -> &'static str {
        match self {
            Self::Private(_) => "private",
            Self::Group(_) => "group",
        }
    }

    pub fn id(&self) -> &str {
        match self {
            Self::Private(id) | Self::Group(id) => id,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Origin {
    pub route: Route,
    pub generation: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", content = "data", rename_all = "snake_case")]
pub enum Segment {
    Text(String),
    At(String),
    Reply(String),
    ImageRef(String),
    Image(ImageRefData),
    Card(CardRefData),
    Forward(String),
    Unsupported(String),
}

impl Segment {
    pub fn image_ref_data(&self) -> Option<ImageRefData> {
        match self {
            Self::Image(data) => Some(data.clone()),
            Self::ImageRef(s) => Some(ImageRefData {
                file: s.clone(),
                ..Default::default()
            }),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlatformMessage {
    pub peer: Peer,
    pub sender: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sender_nick: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sender_card: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sender_role: Option<GroupRole>,
    pub message_id: String,
    pub occurred_ms: i64,
    pub segments: Vec<Segment>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Ingress {
    Accepted(InputId),
    Duplicate(InputId),
    Ignored,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PlatformNotice {
    GroupMemberLeft {
        group_id: String,
        user_id: String,
        occurred_ms: i64,
    },
    GroupMemberJoined {
        group_id: String,
        user_id: String,
        occurred_ms: i64,
    },
    MessageRecalled {
        peer: Peer,
        message_id: String,
        occurred_ms: i64,
    },
    InputStatus {
        peer: Peer,
        user_id: String,
        typing: bool,
        occurred_ms: i64,
    },
    BotOffline {
        tag: Option<String>,
        message: Option<String>,
        occurred_ms: i64,
    },
}

/// Optional chat batching and restrained natural group-join configuration.
/// Default values preserve exact P1-P7 behavior (private debounce off, group batch window 0,
/// natural join off).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatBatchingConfig {
    pub private_debounce_ms: i64,
    pub private_typing_extend_ms: i64,
    pub private_max_wait_ms: i64,
    pub group_batch_window_ms: i64,
    pub group_batch_max_messages: usize,
    pub group_natural_join: bool,
    pub group_followup_window_ms: i64,
    pub group_density_window_ms: i64,
    pub group_density_max_replies: usize,
    pub group_fatigue_halflife_ms: i64,
}

impl Default for ChatBatchingConfig {
    fn default() -> Self {
        Self {
            private_debounce_ms: 0,
            private_typing_extend_ms: 3_500,
            private_max_wait_ms: 9_000,
            group_batch_window_ms: 0,
            group_batch_max_messages: 6,
            group_natural_join: false,
            group_followup_window_ms: 90_000,
            group_density_window_ms: 300_000,
            group_density_max_replies: 4,
            group_fatigue_halflife_ms: 300_000,
        }
    }
}

impl ChatBatchingConfig {
    pub fn validate(&self) -> Result<(), String> {
        if !(0..=5_000).contains(&self.private_debounce_ms) {
            return Err("onebot.private_debounce_ms must be in 0..=5000".into());
        }
        if !(0..=6_000).contains(&self.private_typing_extend_ms) {
            return Err("onebot.private_typing_extend_ms must be in 0..=6000".into());
        }
        if self.private_max_wait_ms < self.private_debounce_ms || self.private_max_wait_ms > 15_000
        {
            return Err(
                "onebot.private_max_wait_ms must be >= private_debounce_ms and <= 15000".into(),
            );
        }
        if !(0..=5_000).contains(&self.group_batch_window_ms) {
            return Err("onebot.group_batch_window_ms must be in 0..=5000".into());
        }
        if !(1..=12).contains(&self.group_batch_max_messages) {
            return Err("onebot.group_batch_max_messages must be in 1..=12".into());
        }
        if self.group_followup_window_ms < 0 {
            return Err("onebot.group_followup_window_ms must be >= 0".into());
        }
        if self.group_density_window_ms <= 0 {
            return Err("onebot.group_density_window_ms must be > 0".into());
        }
        if self.group_fatigue_halflife_ms <= 0 {
            return Err("onebot.group_fatigue_halflife_ms must be > 0".into());
        }
        Ok(())
    }
}

pub trait ChannelIngress: Send + Sync + 'static {
    fn receive_platform(&self, origin: &Origin, msg: PlatformMessage) -> Result<Ingress, Error>;
    fn handle_notice(&self, _origin: &Origin, _notice: PlatformNotice) -> Result<(), Error> {
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OutboundAttempt {
    pub action: String,
    pub number: i64,
    pub term: i64,
    pub peer: Peer,
    pub needs_member_refresh: bool,
    pub part_index: Option<u32>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OutboundDispatch {
    pub action: String,
    pub number: i64,
    pub peer: Peer,
    pub message_id: String,
    pub text: String,
    pub segments: Vec<OutboundSegment>,
    pub echo: String,
    pub part_index: Option<u32>,
    pub part_total: Option<u32>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OutboundReceipt {
    Confirmed {
        platform_msg_id: String,
        status: String,
        retcode: i64,
    },
    NotExecuted {
        retryable: bool,
        status: String,
        retcode: i64,
        detail: String,
    },
    Unknown {
        status: String,
        retcode: i64,
        detail: String,
    },
}

pub trait OneBotPort: ChannelIngress {
    fn current_generation(&self, _route: &Route) -> Result<u64, Error> {
        Ok(0)
    }
    fn enabled_groups(&self, _route: &Route) -> Result<Vec<String>, Error> {
        Ok(Vec::new())
    }
    fn is_group_membership_ready(&self, _route: &Route, _group_id: &str) -> bool {
        true
    }
    fn is_group_metadata_known(&self, _route: &Route, _group_id: &str) -> bool {
        true
    }
    fn upsert_group_metadata(
        &self,
        _route: &Route,
        _group_id: &str,
        _group_name: &str,
        _member_count: Option<u32>,
        _updated_by: &str,
        _at_ms: i64,
    ) -> Result<(), Error> {
        Ok(())
    }
    fn on_connection_ready(&self, origin: &Origin, at_ms: i64) -> Result<(), Error>;
    fn on_connection_closed(&self, origin: &Origin, at_ms: i64, reason: &str) -> Result<(), Error>;
    fn on_heartbeat(&self, origin: &Origin, at_ms: i64) -> Result<(), Error>;
    fn on_receive_gap(&self, origin: &Origin, at_ms: i64, reason: &str) -> Result<(), Error>;
    fn sync_group_members(
        &self,
        origin: &Origin,
        group_id: &str,
        members: &[String],
        at_ms: i64,
    ) -> Result<(), Error>;
    fn sync_group_members_detailed(
        &self,
        origin: &Origin,
        group_id: &str,
        members: &[GroupMemberInfo],
        at_ms: i64,
    ) -> Result<(), Error> {
        let ids: Vec<String> = members.iter().map(|m| m.user_id.clone()).collect();
        self.sync_group_members(origin, group_id, &ids, at_ms)
    }
    fn invalidate_group_members(
        &self,
        origin: &Origin,
        group_id: &str,
        at_ms: i64,
    ) -> Result<(), Error>;
    fn claim_outbound(&self, origin: &Origin, at_ms: i64)
    -> Result<Option<OutboundAttempt>, Error>;
    fn prepare_outbound(
        &self,
        origin: &Origin,
        action: &str,
        number: i64,
        echo: &str,
        at_ms: i64,
    ) -> Result<Option<OutboundDispatch>, Error>;
    fn prepare_outbound_part(
        &self,
        origin: &Origin,
        action: &str,
        part_index: Option<u32>,
        number: i64,
        echo: &str,
        at_ms: i64,
    ) -> Result<Option<OutboundDispatch>, Error> {
        if part_index.is_some() {
            return Err(Error::Unavailable);
        }
        self.prepare_outbound(origin, action, number, echo, at_ms)
    }
    fn settle_outbound(
        &self,
        origin: &Origin,
        echo: &str,
        receipt: OutboundReceipt,
        at_ms: i64,
    ) -> Result<(), Error>;
    fn record_anomaly(
        &self,
        route: &Route,
        generation: u64,
        kind: &str,
        detail: &str,
        at_ms: i64,
    ) -> Result<(), Error>;
}

/// Optional query filter for reading structured runtime logs via AdminPort.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct AdminLogQuery {
    pub level: Option<String>,
    pub module: Option<String>,
    pub q: Option<String>,
    pub limit: Option<usize>,
}

/// Optional memory infrastructure configuration shared across config, storage, and runtime.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct MemoryInfraConfig {
    pub auto_embed: bool,
    pub auto_embed_interval_ms: u64,
    pub auto_summarize_rounds: usize,
    pub hybrid_prefilter_k: usize,
    pub fts_candidate_limit: usize,
    pub vector_scan_limit: usize,
    pub graph_candidate_limit: usize,
    pub recency_reserve: usize,
    pub mmr_lambda: f32,
    pub query_context_turns: usize,
    pub query_context_window_ms: i64,
    pub summarize_idle_gap_ms: i64,
    pub summarize_split_by_day: bool,
    pub embed_batch_size: usize,
    pub embed_min_interval_ms: u64,
    pub decay_enabled: bool,
    pub daily_decay_rate: f32,
    pub protect_importance_bp: u16,
    pub archive_importance_bp: u16,
    pub archive_min_age_days: u32,
    pub consolidation_enabled: bool,
    pub consolidation_min_age_days: u32,
    pub consolidation_max_importance_bp: u16,
    pub consolidation_similarity: f32,
    pub consolidation_min_group: usize,
    pub agentic_recall_max_steps: usize,
    pub agentic_memorize_enabled: bool,
}

impl Default for MemoryInfraConfig {
    fn default() -> Self {
        Self {
            auto_embed: true,
            auto_embed_interval_ms: 3_000,
            auto_summarize_rounds: 20,
            hybrid_prefilter_k: 24,
            fts_candidate_limit: 128,
            vector_scan_limit: 4096,
            graph_candidate_limit: 32,
            recency_reserve: 2,
            mmr_lambda: 0.7,
            query_context_turns: 2,
            query_context_window_ms: 600_000,
            summarize_idle_gap_ms: 10_800_000,
            summarize_split_by_day: true,
            embed_batch_size: 8,
            embed_min_interval_ms: 500,
            decay_enabled: true,
            daily_decay_rate: 0.01,
            protect_importance_bp: 8000,
            archive_importance_bp: 2000,
            archive_min_age_days: 30,
            consolidation_enabled: true,
            consolidation_min_age_days: 7,
            consolidation_max_importance_bp: 5000,
            consolidation_similarity: 0.72,
            consolidation_min_group: 3,
            agentic_recall_max_steps: 2,
            agentic_memorize_enabled: true,
        }
    }
}

impl MemoryInfraConfig {
    pub fn validate(&self) -> Result<(), String> {
        if !(500..=60_000).contains(&self.auto_embed_interval_ms) {
            return Err("memory.auto_embed_interval_ms must be in 500..=60000".into());
        }
        if !(4..=64).contains(&self.hybrid_prefilter_k) {
            return Err("memory.hybrid_prefilter_k must be in 4..=64".into());
        }
        if !(16..=512).contains(&self.fts_candidate_limit) {
            return Err("memory.fts_candidate_limit must be in 16..=512".into());
        }
        if !(64..=16_384).contains(&self.vector_scan_limit) {
            return Err("memory.vector_scan_limit must be in 64..=16384".into());
        }
        if self.graph_candidate_limit > 128 {
            return Err("memory.graph_candidate_limit must be in 0..=128".into());
        }
        if self.recency_reserve > 8 {
            return Err("memory.recency_reserve must be in 0..=8".into());
        }
        if !self.mmr_lambda.is_finite() || !(0.3..=1.0).contains(&self.mmr_lambda) {
            return Err("memory.mmr_lambda must be in 0.3..=1.0".into());
        }
        if self.query_context_turns > 4 {
            return Err("memory.query_context_turns must be in 0..=4".into());
        }
        if !(0..=3_600_000).contains(&self.query_context_window_ms) {
            return Err("memory.query_context_window_ms must be in 0..=3600000".into());
        }
        if !(60_000..=86_400_000).contains(&self.summarize_idle_gap_ms) {
            return Err("memory.summarize_idle_gap_ms must be in 60000..=86400000".into());
        }
        if !(1..=32).contains(&self.embed_batch_size) {
            return Err("memory.embed_batch_size must be in 1..=32".into());
        }
        if self.embed_min_interval_ms > 30_000 {
            return Err("memory.embed_min_interval_ms must be in 0..=30000".into());
        }
        if !self.daily_decay_rate.is_finite() || !(0.0..=0.2).contains(&self.daily_decay_rate) {
            return Err("memory.daily_decay_rate must be in 0.0..=0.2".into());
        }
        if self.protect_importance_bp > 10_000 {
            return Err("memory.protect_importance_bp must be in 0..=10000".into());
        }
        if self.archive_importance_bp > 10_000 {
            return Err("memory.archive_importance_bp must be in 0..=10000".into());
        }
        if !(1..=3650).contains(&self.archive_min_age_days) {
            return Err("memory.archive_min_age_days must be in 1..=3650".into());
        }
        if !(1..=365).contains(&self.consolidation_min_age_days) {
            return Err("memory.consolidation_min_age_days must be in 1..=365".into());
        }
        if self.consolidation_max_importance_bp > 10_000 {
            return Err("memory.consolidation_max_importance_bp must be in 0..=10000".into());
        }
        if !self.consolidation_similarity.is_finite()
            || !(0.5..=0.98).contains(&self.consolidation_similarity)
        {
            return Err("memory.consolidation_similarity must be in 0.5..=0.98".into());
        }
        if !(2..=16).contains(&self.consolidation_min_group) {
            return Err("memory.consolidation_min_group must be in 2..=16".into());
        }
        if self.agentic_recall_max_steps > 4 {
            return Err("memory.agentic_recall_max_steps must be in 0..=4".into());
        }
        Ok(())
    }
}

/// Optional query filter for searching memory sources via AdminPort.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct AdminMemoryQuery {
    pub q: Option<String>,
    pub scope: Option<String>,
    pub state: Option<String>,
    pub room: Option<String>,
    pub kind: Option<String>,
    pub status: Option<String>,
    pub atom_type: Option<String>,
    pub pinned: Option<bool>,
    pub limit: Option<usize>,
    pub offset: Option<usize>,
}

/// Optional query filter for model call audits via AdminPort.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct AdminAuditQuery {
    pub limit: Option<usize>,
    pub role: Option<String>,
    pub turn: Option<String>,
}

/// Request payload for updating global access policy toggles.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct AccessPolicyPatch {
    pub private_chat_enabled: Option<bool>,
    pub auto_record_pending: Option<bool>,
}

/// Request payload for adding or updating an authorized private peer feature.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct PrivateAllowUpsert {
    pub user_id: String,
    #[serde(default = "default_chat_feature")]
    pub feature: String,
    #[serde(default = "default_true_bool")]
    pub enabled: bool,
    #[serde(default)]
    pub note: String,
}

fn default_chat_feature() -> String {
    "chat".into()
}

fn default_true_bool() -> bool {
    true
}

/// Request payload for adding an authorized group.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct GroupAllowUpsert {
    pub group_id: String,
    #[serde(default = "default_true_bool")]
    pub enabled: bool,
    #[serde(default)]
    pub require_mention: bool,
    #[serde(default = "default_true_bool")]
    pub natural_join: bool,
    #[serde(default)]
    pub cooldown_ms: i64,
    #[serde(default)]
    pub note: String,
}

/// Request payload for patching an existing group policy.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct GroupAllowPatch {
    pub enabled: Option<bool>,
    pub require_mention: Option<bool>,
    pub natural_join: Option<bool>,
    pub cooldown_ms: Option<i64>,
    pub note: Option<String>,
}

/// Request payload for blocking or applying a cooldown to a specific actor.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct ActorSafetyBlockReq {
    pub actor_id: String,
    #[serde(default = "default_true_bool")]
    pub blocked: bool,
    pub cooldown_minutes: Option<i64>,
    #[serde(default)]
    pub note: String,
}

/// Request payload for memory forget / correct operations via Admin WebUI.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct AdminMemoryForgetReq {
    pub instance: String,
    pub kind: String,
    pub id: String,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct AdminMemoryCorrectReq {
    pub instance: String,
    pub kind: String,
    pub id: String,
    pub text: String,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct AdminMemoryTargetReq {
    pub instance: String,
    pub kind: String,
    pub id: String,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct AdminMemoryPinReq {
    pub instance: String,
    pub kind: String,
    pub id: String,
    pub pinned: bool,
}

/// Request payload for social bindings and baselines updates.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct SocialBindingUpsert {
    pub actor: String,
    pub person: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
pub struct SocialObservationsFilter {
    #[serde(default)]
    pub person_id: Option<String>,
    #[serde(default)]
    pub kind: Option<String>,
    #[serde(default)]
    pub retracted: Option<bool>,
    #[serde(default)]
    pub limit: usize,
    #[serde(default)]
    pub offset: usize,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct SocialBaselineUpsert {
    pub person_id: String,
    #[serde(default)]
    pub audience: Option<String>,
    #[serde(default)]
    pub group_scope: Option<String>,
    pub familiarity: i32,
    pub trust: i32,
    pub warmth: i32,
    pub tension: i32,
}

/// Request payload for creating a world activity.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct WorldActivityCreate {
    pub id: String,
    pub goal_id: String,
    pub title: String,
    #[serde(default = "default_activity_kind")]
    pub kind: String,
    #[serde(default = "default_public_share")]
    pub share: String,
    pub step_ms: Option<i64>,
    pub total_steps: Option<u32>,
}

fn default_activity_kind() -> String {
    "routine".into()
}

fn default_public_share() -> String {
    "public".into()
}

/// Request payload for updating proactive messaging configuration.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct ProactiveConfigUpdate {
    pub mode: String,
    pub target_conversation: Option<String>,
    pub target_actor: Option<String>,
    pub quiet_start_hour: u8,
    pub quiet_end_hour: u8,
    pub min_interval_ms: i64,
    pub daily_budget: i64,
}

/// Domain port decoupling `silian-admin` HTTP handlers from storage, runtime, and model details.
pub trait AdminPort: Send + Sync + 'static {
    fn healthz(&self) -> serde_json::Value {
        serde_json::json!({ "ok": true })
    }
    fn overview(&self) -> Result<serde_json::Value, Error>;
    fn logs(&self, query: &AdminLogQuery) -> Result<serde_json::Value, Error>;
    fn audits(&self, query: &AdminAuditQuery) -> Result<serde_json::Value, Error>;
    fn anomalies(&self, limit: usize) -> Result<serde_json::Value, Error>;
    fn deliveries(&self, state: Option<&str>, limit: usize) -> Result<serde_json::Value, Error>;

    fn access_snapshot(&self) -> Result<serde_json::Value, Error>;
    fn patch_access_policy(&self, patch: &AccessPolicyPatch) -> Result<serde_json::Value, Error>;
    fn add_owner(&self, user_id: &str) -> Result<serde_json::Value, Error>;
    fn remove_owner(&self, user_id: &str) -> Result<serde_json::Value, Error>;
    fn upsert_private_allow(&self, req: &PrivateAllowUpsert) -> Result<serde_json::Value, Error>;
    fn remove_private_allow(
        &self,
        user_id: &str,
        feature: &str,
    ) -> Result<serde_json::Value, Error>;
    fn upsert_group_allow(&self, req: &GroupAllowUpsert) -> Result<serde_json::Value, Error>;
    fn patch_group_allow(
        &self,
        group_id: &str,
        patch: &GroupAllowPatch,
    ) -> Result<serde_json::Value, Error>;
    fn remove_group_allow(&self, group_id: &str) -> Result<serde_json::Value, Error>;
    fn refresh_group_members(&self, group_id: &str) -> Result<serde_json::Value, Error>;
    fn approve_access_request(
        &self,
        peer_kind: &str,
        peer_id: &str,
    ) -> Result<serde_json::Value, Error>;
    fn ignore_access_request(
        &self,
        peer_kind: &str,
        peer_id: &str,
    ) -> Result<serde_json::Value, Error>;

    fn safety_actors(&self) -> Result<serde_json::Value, Error>;
    fn block_safety_actor(&self, req: &ActorSafetyBlockReq) -> Result<serde_json::Value, Error>;
    fn clear_safety_actor(&self, actor_id: &str) -> Result<serde_json::Value, Error>;

    fn get_persona(&self) -> Result<serde_json::Value, Error>;
    fn update_persona(&self, payload: &serde_json::Value) -> Result<serde_json::Value, Error>;
    fn preview_persona(&self, payload: &serde_json::Value) -> Result<serde_json::Value, Error>;
    fn list_worldbook(&self) -> Result<serde_json::Value, Error>;
    fn upsert_worldbook(&self, payload: &serde_json::Value) -> Result<serde_json::Value, Error>;
    fn patch_worldbook(
        &self,
        id: &str,
        payload: &serde_json::Value,
    ) -> Result<serde_json::Value, Error>;

    fn memory_sources(&self, query: &AdminMemoryQuery) -> Result<serde_json::Value, Error>;
    fn memory_summaries(
        &self,
        room: Option<&str>,
        limit: usize,
    ) -> Result<serde_json::Value, Error>;
    fn memory_relations(&self, q: Option<&str>, limit: usize) -> Result<serde_json::Value, Error>;
    fn memory_stats(&self) -> Result<serde_json::Value, Error>;
    fn memory_reindex(&self) -> Result<serde_json::Value, Error>;
    fn memory_forget(&self, req: &AdminMemoryForgetReq) -> Result<serde_json::Value, Error>;
    fn memory_correct(&self, req: &AdminMemoryCorrectReq) -> Result<serde_json::Value, Error>;
    fn memory_archive(&self, _req: &AdminMemoryTargetReq) -> Result<serde_json::Value, Error> {
        Err(Error::Unavailable)
    }
    fn memory_restore(&self, _req: &AdminMemoryTargetReq) -> Result<serde_json::Value, Error> {
        Err(Error::Unavailable)
    }
    fn memory_pin(&self, _req: &AdminMemoryPinReq) -> Result<serde_json::Value, Error> {
        Err(Error::Unavailable)
    }
    fn memory_index_status(&self) -> Result<serde_json::Value, Error> {
        Err(Error::Unavailable)
    }
    fn memory_reindex_fts(&self) -> Result<serde_json::Value, Error> {
        Err(Error::Unavailable)
    }
    fn memory_graph(&self, _q: Option<&str>, _limit: usize) -> Result<serde_json::Value, Error> {
        Err(Error::Unavailable)
    }

    fn social_states(&self) -> Result<serde_json::Value, Error>;
    fn social_bindings(&self) -> Result<serde_json::Value, Error>;
    fn upsert_social_binding(&self, req: &SocialBindingUpsert) -> Result<serde_json::Value, Error>;
    fn delete_social_binding(&self, actor: &str) -> Result<serde_json::Value, Error>;
    fn upsert_social_baseline(
        &self,
        req: &SocialBaselineUpsert,
    ) -> Result<serde_json::Value, Error>;
    fn social_observations(
        &self,
        person_id: Option<&str>,
        limit: usize,
    ) -> Result<serde_json::Value, Error>;
    fn social_observations_filtered(
        &self,
        filter: &SocialObservationsFilter,
    ) -> Result<serde_json::Value, Error> {
        self.social_observations(filter.person_id.as_deref(), filter.limit)
    }
    fn retract_social_observation(&self, id: &str) -> Result<serde_json::Value, Error>;

    fn world_overview(&self) -> Result<serde_json::Value, Error>;
    fn create_world_activity(&self, req: &WorldActivityCreate) -> Result<serde_json::Value, Error>;
    fn pause_world_activity(&self, id: &str) -> Result<serde_json::Value, Error>;
    fn resume_world_activity(&self, id: &str) -> Result<serde_json::Value, Error>;
    fn world_commitments(&self) -> Result<serde_json::Value, Error>;
    fn world_events(&self, limit: usize) -> Result<serde_json::Value, Error>;
    fn update_proactive(&self, req: &ProactiveConfigUpdate) -> Result<serde_json::Value, Error>;

    fn get_segmented_reply_config(&self) -> Result<serde_json::Value, Error> {
        Err(Error::Unavailable)
    }
    fn update_segmented_reply_config(
        &self,
        _cfg: &SegmentedReplyConfig,
    ) -> Result<serde_json::Value, Error> {
        Err(Error::Unavailable)
    }
    fn preview_segmented_reply(
        &self,
        _req: &SegmentedReplyPreviewReq,
    ) -> Result<serde_json::Value, Error> {
        Err(Error::Unavailable)
    }

    fn get_global_social_config(&self) -> Result<serde_json::Value, Error> {
        Err(Error::Unavailable)
    }
    fn update_global_social_config(
        &self,
        _cfg: &GlobalSocialConfig,
    ) -> Result<serde_json::Value, Error> {
        Err(Error::Unavailable)
    }
    fn social_disclosures(
        &self,
        _query: &AdminDisclosureQuery,
    ) -> Result<serde_json::Value, Error> {
        Err(Error::Unavailable)
    }
    fn upsert_memory_disclosure(
        &self,
        _req: &MemoryDisclosureUpsert,
    ) -> Result<serde_json::Value, Error> {
        Err(Error::Unavailable)
    }

    fn tool_registry_summary(&self) -> Result<serde_json::Value, Error> {
        Err(Error::Unavailable)
    }
    fn get_tool_config(&self) -> Result<serde_json::Value, Error> {
        Err(Error::Unavailable)
    }
    fn update_tool_config(&self, _cfg: &ToolConfig) -> Result<serde_json::Value, Error> {
        Err(Error::Unavailable)
    }
    fn tool_audits(&self, _query: &ToolAuditQuery) -> Result<serde_json::Value, Error> {
        Err(Error::Unavailable)
    }

    fn get_vision_overview(&self) -> Result<serde_json::Value, Error> {
        Err(Error::Unavailable)
    }
    fn update_vision_config(&self, _cfg: &VisionConfig) -> Result<serde_json::Value, Error> {
        Err(Error::Unavailable)
    }
    fn vision_assets(&self, _query: &AdminVisionAssetsQuery) -> Result<serde_json::Value, Error> {
        Err(Error::Unavailable)
    }
    fn delete_vision_asset(&self, _asset_id: &str) -> Result<serde_json::Value, Error> {
        Err(Error::Unavailable)
    }
    fn vision_audits(&self, _query: &AdminVisionAuditsQuery) -> Result<serde_json::Value, Error> {
        Err(Error::Unavailable)
    }

    fn get_world_life_overview(&self) -> Result<serde_json::Value, Error> {
        Err(Error::Unavailable)
    }
    fn update_world_life_config(&self, _cfg: &WorldLifeConfig) -> Result<serde_json::Value, Error> {
        Err(Error::Unavailable)
    }
    fn wake_world_life_pending(
        &self,
        _req: &AdminWorldLifeWakeReq,
    ) -> Result<serde_json::Value, Error> {
        Err(Error::Unavailable)
    }
    fn acquire_external_activity_lock(
        &self,
        _req: &ExternalActivityLockReq,
    ) -> Result<serde_json::Value, Error> {
        Err(Error::Unavailable)
    }
    fn release_external_activity_lock(&self, _lock_id: &str) -> Result<serde_json::Value, Error> {
        Err(Error::Unavailable)
    }
    fn list_shared_world_events(
        &self,
        _query: &SharedWorldEventsQuery,
    ) -> Result<serde_json::Value, Error> {
        Err(Error::Unavailable)
    }
    fn import_shared_world_events(
        &self,
        _req: &SharedWorldEventsImportReq,
    ) -> Result<serde_json::Value, Error> {
        Err(Error::Unavailable)
    }

    fn get_proactive_companion_overview(&self) -> Result<serde_json::Value, Error> {
        Err(Error::Unavailable)
    }
    fn update_proactive_companion_config(
        &self,
        _cfg: &ProactiveCompanionConfig,
    ) -> Result<serde_json::Value, Error> {
        Err(Error::Unavailable)
    }
    fn create_proactive_candidate(
        &self,
        _req: &ProactiveCandidateCreateReq,
    ) -> Result<serde_json::Value, Error> {
        Err(Error::Unavailable)
    }
    fn step_proactive_companion_now(&self) -> Result<serde_json::Value, Error> {
        Err(Error::Unavailable)
    }
    fn cancel_proactive_candidate(&self, _candidate_id: &str) -> Result<serde_json::Value, Error> {
        Err(Error::Unavailable)
    }

    fn get_channel_admin_overview(&self) -> Result<serde_json::Value, Error> {
        Err(Error::Unavailable)
    }
    fn update_channel_admin_config(
        &self,
        _cfg: &ChannelAdminConfig,
    ) -> Result<serde_json::Value, Error> {
        Err(Error::Unavailable)
    }
    fn channel_admin_audits(
        &self,
        _query: &AdminChannelAdminAuditsQuery,
    ) -> Result<serde_json::Value, Error> {
        Err(Error::Unavailable)
    }

    fn get_social_feed_overview(&self) -> Result<serde_json::Value, Error> {
        Err(Error::Unavailable)
    }
    fn update_social_feed_config(
        &self,
        _cfg: &SocialFeedConfig,
    ) -> Result<serde_json::Value, Error> {
        Err(Error::Unavailable)
    }
    fn preview_social_feed_post(
        &self,
        _req: &AdminSocialFeedPreviewReq,
    ) -> Result<serde_json::Value, Error> {
        Err(Error::Unavailable)
    }
    fn social_feed_audits(
        &self,
        _query: &AdminSocialFeedAuditsQuery,
    ) -> Result<serde_json::Value, Error> {
        Err(Error::Unavailable)
    }

    fn list_plugins(&self) -> Result<serde_json::Value, Error> {
        Err(Error::Unavailable)
    }
    fn update_plugin_config(
        &self,
        _plugin_id: &str,
        _req: &PluginHotConfigUpdate,
    ) -> Result<serde_json::Value, Error> {
        Err(Error::Unavailable)
    }
    fn start_plugin(&self, _plugin_id: &str) -> Result<serde_json::Value, Error> {
        Err(Error::Unavailable)
    }
    fn stop_plugin(&self, _plugin_id: &str) -> Result<serde_json::Value, Error> {
        Err(Error::Unavailable)
    }
    fn restart_plugin(&self, _plugin_id: &str) -> Result<serde_json::Value, Error> {
        Err(Error::Unavailable)
    }
    fn plugin_audits(&self, _query: &AdminPluginAuditsQuery) -> Result<serde_json::Value, Error> {
        Err(Error::Unavailable)
    }

    fn step_world_life_daily(&self) -> Result<serde_json::Value, Error> {
        Err(Error::Unavailable)
    }
    fn get_group_gate_overview(&self) -> Result<serde_json::Value, Error> {
        Err(Error::Unavailable)
    }
    fn update_group_gate_config(&self, _cfg: &GroupGateConfig) -> Result<serde_json::Value, Error> {
        Err(Error::Unavailable)
    }
    fn upsert_group_gate_override(
        &self,
        _group_id: &str,
        _ov: &GroupGateOverride,
    ) -> Result<serde_json::Value, Error> {
        Err(Error::Unavailable)
    }
    fn delete_group_gate_override(&self, _group_id: &str) -> Result<serde_json::Value, Error> {
        Err(Error::Unavailable)
    }

    fn health_summary(&self) -> HubHealthSummary {
        HubHealthSummary {
            schema_version: CURRENT_SCHEMA_VERSION,
            providers_configured: true,
            ready_for_chat: true,
            degraded: false,
            master_key_status: "ok".to_owned(),
            degraded_reasons: Vec::new(),
        }
    }
    fn providers_overview(&self) -> Result<serde_json::Value, Error> {
        Err(Error::Unavailable)
    }
    fn create_provider_source(
        &self,
        _req: &ProviderSourceUpsertReq,
    ) -> Result<serde_json::Value, Error> {
        Err(Error::Unavailable)
    }
    fn update_provider_source(
        &self,
        _source_id: &str,
        _req: &ProviderSourceUpsertReq,
    ) -> Result<serde_json::Value, Error> {
        Err(Error::Unavailable)
    }
    fn delete_provider_source(&self, _source_id: &str) -> Result<serde_json::Value, Error> {
        Err(Error::Unavailable)
    }
    fn create_model_instance(
        &self,
        _req: &ModelInstanceUpsertReq,
    ) -> Result<serde_json::Value, Error> {
        Err(Error::Unavailable)
    }
    fn update_model_instance(
        &self,
        _model_id: &str,
        _req: &ModelInstanceUpsertReq,
    ) -> Result<serde_json::Value, Error> {
        Err(Error::Unavailable)
    }
    fn delete_model_instance(&self, _model_id: &str) -> Result<serde_json::Value, Error> {
        Err(Error::Unavailable)
    }
    fn update_model_routing(&self, _req: &RoutingUpdateReq) -> Result<serde_json::Value, Error> {
        Err(Error::Unavailable)
    }
    fn test_provider_connection(&self, _req: &ProviderTestReq) -> Result<serde_json::Value, Error> {
        Err(Error::Unavailable)
    }
    fn get_network_proxy(&self) -> Result<serde_json::Value, Error> {
        Err(Error::Unavailable)
    }
    fn update_network_proxy(
        &self,
        _cfg: &NetworkProxyConfigDto,
    ) -> Result<serde_json::Value, Error> {
        Err(Error::Unavailable)
    }

    // Milestone 2: Protection gates, persistent mood, Living Self, and visual reference assets.
    fn list_protection_gates(&self) -> Result<serde_json::Value, Error> {
        Err(Error::Unavailable)
    }
    fn update_protection_gate(
        &self,
        _person_id: &str,
        _req: &ProtectionGateUpdateReq,
    ) -> Result<serde_json::Value, Error> {
        Err(Error::Unavailable)
    }
    fn get_persona_mood(&self) -> Result<serde_json::Value, Error> {
        Err(Error::Unavailable)
    }
    fn get_living_self_overview(&self) -> Result<serde_json::Value, Error> {
        Err(Error::Unavailable)
    }
    fn trigger_living_self_evolve(&self) -> Result<serde_json::Value, Error> {
        Err(Error::Unavailable)
    }
    fn rollback_living_self(&self, _target_version: i64) -> Result<serde_json::Value, Error> {
        Err(Error::Unavailable)
    }
    fn update_living_self_pins(
        &self,
        _req: &LivingSelfPinsReq,
    ) -> Result<serde_json::Value, Error> {
        Err(Error::Unavailable)
    }
    fn update_living_self_manual(
        &self,
        _req: &LivingSelfManualUpdateReq,
    ) -> Result<serde_json::Value, Error> {
        Err(Error::Unavailable)
    }
    fn list_visual_assets(&self) -> Result<serde_json::Value, Error> {
        Err(Error::Unavailable)
    }
    fn get_visual_asset_file(&self, _asset_id: &str) -> Result<VisualAssetFileBlob, Error> {
        Err(Error::Unavailable)
    }
    fn create_visual_asset(&self, _req: &VisualAssetCreateReq) -> Result<serde_json::Value, Error> {
        Err(Error::Unavailable)
    }
    fn update_visual_asset(
        &self,
        _asset_id: &str,
        _req: &VisualAssetUpdateReq,
    ) -> Result<serde_json::Value, Error> {
        Err(Error::Unavailable)
    }
    fn delete_visual_asset(&self, _asset_id: &str) -> Result<serde_json::Value, Error> {
        Err(Error::Unavailable)
    }

    // Milestone 3: Persisted runtime settings hot management (v21).
    fn get_runtime_settings(&self) -> Result<serde_json::Value, Error> {
        Err(Error::Unavailable)
    }
    fn update_runtime_memory_config(
        &self,
        _cfg: &MemoryInfraConfig,
    ) -> Result<serde_json::Value, Error> {
        Err(Error::Unavailable)
    }
    fn update_runtime_onebot_config(
        &self,
        _cfg: &OneBotBehaviorConfig,
    ) -> Result<serde_json::Value, Error> {
        Err(Error::Unavailable)
    }
    fn update_runtime_logging_config(
        &self,
        _cfg: &LoggingRuntimeConfig,
    ) -> Result<serde_json::Value, Error> {
        Err(Error::Unavailable)
    }
    fn update_runtime_outbound_media_config(
        &self,
        _cfg: &OutboundMediaHotConfig,
    ) -> Result<serde_json::Value, Error> {
        Err(Error::Unavailable)
    }

    // Admin WebUI v2: Persisted Admin Login Sessions (v23).
    fn insert_admin_session(
        &self,
        _rec: &AdminSessionRecord,
        _max_sessions: usize,
        _now_ms: i64,
    ) -> Result<(), Error> {
        Err(Error::Unavailable)
    }
    fn verify_and_touch_admin_session(
        &self,
        _sid_hash: &str,
        _token_fingerprint: &str,
        _now_ms: i64,
        _renew_interval_ms: i64,
        _ttl_ms: i64,
    ) -> Result<Option<bool>, Error> {
        Err(Error::Unavailable)
    }
    fn delete_admin_session(&self, _sid_hash: &str) -> Result<(), Error> {
        Err(Error::Unavailable)
    }
    fn prune_admin_sessions(&self, _now_ms: i64, _token_fingerprint: &str) -> Result<usize, Error> {
        Err(Error::Unavailable)
    }

    // Generic Domain Knowledge Base & External Rules (v24).
    fn list_kb_namespaces(&self) -> Result<serde_json::Value, Error> {
        Err(Error::Unavailable)
    }
    fn list_kb_notes(&self, _query: &AdminKbNotesQuery) -> Result<serde_json::Value, Error> {
        Err(Error::Unavailable)
    }
    fn upsert_kb_note(&self, _req: &KbUpsertReq) -> Result<serde_json::Value, Error> {
        Err(Error::Unavailable)
    }
    fn delete_kb_note(&self, _note_id: &str) -> Result<serde_json::Value, Error> {
        Err(Error::Unavailable)
    }
    fn list_kb_note_revisions(&self, _note_id: &str) -> Result<serde_json::Value, Error> {
        Err(Error::Unavailable)
    }
    fn rollback_kb_note(&self, _note_id: &str, _version: i64) -> Result<serde_json::Value, Error> {
        Err(Error::Unavailable)
    }
    fn reload_kb_rules(&self) -> Result<serde_json::Value, Error> {
        Err(Error::Unavailable)
    }
}

/// Persisted Admin WebUI session record (stores only SHA-256 digests, never plaintext tokens or cookies).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AdminSessionRecord {
    pub sid_hash: String,
    pub token_fingerprint: String,
    pub created_at_ms: i64,
    pub last_seen_at_ms: i64,
    pub expires_at_ms: i64,
}

/// Constant-time byte slice comparison to prevent timing side-channels when verifying tokens/secrets.
pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    let max_len = a.len().max(b.len());
    let mut diff: u8 = u8::from(a.len() != b.len());
    for i in 0..max_len {
        let ba = a.get(i).copied().unwrap_or(0);
        let bb = b.get(i).copied().unwrap_or(0);
        diff |= ba ^ bb;
    }
    std::hint::black_box(diff) == 0
}

#[cfg(test)]
mod tests {
    use super::constant_time_eq;

    #[test]
    fn constant_time_eq_checks_exact_bytes_and_lengths() {
        assert!(constant_time_eq(b"secret-token-1234", b"secret-token-1234"));
        assert!(constant_time_eq(b"", b""));
        assert!(!constant_time_eq(
            b"secret-token-1234",
            b"secret-token-1235"
        ));
        assert!(!constant_time_eq(b"secret", b"secret-longer"));
    }
}
