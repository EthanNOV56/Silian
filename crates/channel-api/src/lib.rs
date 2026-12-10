//! Platform-agnostic channel adapter contracts, capability descriptors,
//! moderation/social-feed control traits, and generalized channel DTOs.

use serde::{Deserialize, Serialize};
use std::path::Path;
use std::sync::Arc;

/// Unified protocol/channel domain error.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    Invalid,
    Unauthorized,
    Missing,
    Conflict,
    Unavailable,
}

pub type ChannelError = Error;

/// Identifies the transport family of a Silian channel adapter.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChannelKind {
    #[default]
    WebChat,
    OneBotV11,
    Custom(String),
}

impl ChannelKind {
    pub fn as_str(&self) -> &str {
        match self {
            Self::WebChat => "webchat",
            Self::OneBotV11 => "onebot_v11",
            Self::Custom(name) => name.as_str(),
        }
    }
}

/// Capability matrix advertised by a channel adapter.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChannelCapabilities {
    pub private_chat: bool,
    pub group_chat: bool,
    pub rich_media: bool,
    pub group_admin: bool,
    pub social_feed: bool,
    pub input_status: bool,
    pub recall: bool,
}

/// Static metadata describing a registered channel adapter instance.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChannelDescriptor {
    pub id: String,
    pub kind: ChannelKind,
    pub display_name: String,
    pub capabilities: ChannelCapabilities,
}

/// Runtime connection and liveness snapshot exposed by a channel adapter.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChannelConnectionStatus {
    #[serde(default)]
    pub kind: ChannelKind,
    pub instance: String,
    pub self_id: String,
    pub connected: bool,
    #[serde(default)]
    pub peer_online: bool,
    pub generation: u64,
    pub listen: String,
}

/// Lightweight outbound HTTP/SOCKS proxy settings forwarded to channel adapters.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChannelProxyConfig {
    #[serde(default)]
    pub default_proxy_mode: String,
    #[serde(default)]
    pub default_proxy_url: String,
    #[serde(default)]
    pub no_proxy: String,
}

/// Inbound share card / rich link summary (tokens & secrets stripped at adapter boundary).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CardRefData {
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub desc: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub app: Option<String>,
}

/// Structured channel-agnostic outbound message segment (backward-compatible with plain `text`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum OutboundSegment {
    Text {
        text: String,
    },
    /// Positive numeric user ID mention (outbound `@all` is intentionally forbidden).
    At {
        #[serde(alias = "user_id")]
        qq: String,
    },
    /// Platform message reply reference.
    Reply {
        message_id: String,
    },
    /// Local staged image file strictly contained inside startup-configured `allowed_outbound_roots`.
    Image {
        local_path: String,
        mime: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        alt_text: Option<String>,
    },
}

/// Group member role reported by a channel adapter.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GroupRole {
    Owner,
    Admin,
    #[default]
    Member,
}

pub type ChannelGroupRole = GroupRole;

impl GroupRole {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Owner => "owner",
            Self::Admin => "admin",
            Self::Member => "member",
        }
    }

    pub fn zh_label(&self) -> &'static str {
        match self {
            Self::Owner => "群主",
            Self::Admin => "管理员",
            Self::Member => "普通成员",
        }
    }

    pub fn parse(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "owner" | "4" => Self::Owner,
            "admin" | "3" => Self::Admin,
            _ => Self::Member,
        }
    }

    pub fn can_moderate(&self) -> bool {
        matches!(self, Self::Owner | Self::Admin)
    }
}

/// Detailed group member metadata returned by group membership sync.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GroupMemberInfo {
    pub user_id: String,
    #[serde(default)]
    pub role: GroupRole,
    #[serde(default)]
    pub nick: String,
    #[serde(default)]
    pub card: String,
}

/// Media fetch result returned by `ChannelControl::fetch_image` or test stubs.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FetchedMediaPayload {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bytes_base64: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub md5: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mime: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file_size: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub width: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub height: Option<u32>,
}

/// Platform-agnostic social feed comment view.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SocialFeedCommentView {
    pub comment_id: String,
    #[serde(alias = "author_uin")]
    pub author_id: String,
    pub author_name: String,
    #[serde(default)]
    pub is_self: bool,
    pub content: String,
    #[serde(default)]
    pub created_at_sec: i64,
}

/// Platform-agnostic social feed post view.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SocialFeedPostView {
    pub tid: String,
    #[serde(alias = "author_uin")]
    pub author_id: String,
    pub author_name: String,
    #[serde(default)]
    pub is_self: bool,
    pub content: String,
    #[serde(default)]
    pub created_at_sec: i64,
    #[serde(default)]
    pub image_count: usize,
    #[serde(default)]
    pub comments: Vec<SocialFeedCommentView>,
}

/// Hot-updatable `[outbound_media]` policy controls. Intentionally excludes startup-locked
/// `allowed_outbound_roots` so admin updates can never expand host filesystem boundaries.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct OutboundMediaHotConfig {
    pub enabled: bool,
    pub max_image_bytes: usize,
    pub max_audio_bytes: usize,
    pub max_segments_per_message: usize,
    pub allow_remote_http_url: bool,
    pub allowed_remote_hosts: Vec<String>,
}

impl Default for OutboundMediaHotConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            max_image_bytes: 10 * 1024 * 1024,
            max_audio_bytes: 10 * 1024 * 1024,
            max_segments_per_message: 8,
            allow_remote_http_url: false,
            allowed_remote_hosts: Vec::new(),
        }
    }
}

impl OutboundMediaHotConfig {
    pub fn normalized(&self) -> Self {
        Self {
            enabled: self.enabled,
            max_image_bytes: self.max_image_bytes,
            max_audio_bytes: self.max_audio_bytes,
            max_segments_per_message: self.max_segments_per_message,
            allow_remote_http_url: self.allow_remote_http_url,
            allowed_remote_hosts: self
                .allowed_remote_hosts
                .iter()
                .map(|h| h.trim().to_ascii_lowercase())
                .filter(|h| !h.is_empty())
                .collect(),
        }
    }

    pub fn validate(&self) -> Result<(), String> {
        if !(65_536..=20_971_520).contains(&self.max_image_bytes) {
            return Err("outbound_media.max_image_bytes must be in 65536..=20971520".into());
        }
        if !(65_536..=20_971_520).contains(&self.max_audio_bytes) {
            return Err("outbound_media.max_audio_bytes must be in 65536..=20971520".into());
        }
        if !(1..=16).contains(&self.max_segments_per_message) {
            return Err("outbound_media.max_segments_per_message must be in 1..=16".into());
        }
        if self.allowed_remote_hosts.len() > 32 {
            return Err("outbound_media.allowed_remote_hosts must have at most 32 entries".into());
        }
        for host in &self.allowed_remote_hosts {
            let trimmed = host.trim();
            if trimmed.is_empty()
                || trimmed.len() > 128
                || !trimmed
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-')
                || trimmed.starts_with('.')
                || trimmed.ends_with('.')
                || trimmed.starts_with('-')
                || trimmed.ends_with('-')
                || trimmed.contains("..")
            {
                return Err(format!(
                    "outbound_media.allowed_remote_hosts contains invalid host: {host:?}"
                ));
            }
        }
        Ok(())
    }
}

/// Outbound media containment & policy configuration (`[outbound_media]`).
/// `allowed_outbound_roots` is strictly startup-locked; policy switches and size/count bounds
/// may be hot-updated at runtime via `OutboundMediaHotConfig`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct OutboundMediaConfig {
    pub allowed_outbound_roots: Vec<String>,
    pub enabled: bool,
    pub max_image_bytes: usize,
    pub max_audio_bytes: usize,
    pub max_images_per_message: usize,
    pub max_segments_per_message: usize,
    pub allow_remote_http_url: bool,
    pub allowed_remote_hosts: Vec<String>,
}

impl Default for OutboundMediaConfig {
    fn default() -> Self {
        Self {
            allowed_outbound_roots: Vec::new(),
            enabled: true,
            max_image_bytes: 10 * 1024 * 1024,
            max_audio_bytes: 10 * 1024 * 1024,
            max_images_per_message: 4,
            max_segments_per_message: 8,
            allow_remote_http_url: false,
            allowed_remote_hosts: Vec::new(),
        }
    }
}

impl OutboundMediaConfig {
    pub fn to_hot_config(&self) -> OutboundMediaHotConfig {
        OutboundMediaHotConfig {
            enabled: self.enabled,
            max_image_bytes: self.max_image_bytes,
            max_audio_bytes: self.max_audio_bytes,
            max_segments_per_message: self.max_segments_per_message,
            allow_remote_http_url: self.allow_remote_http_url,
            allowed_remote_hosts: self.allowed_remote_hosts.clone(),
        }
    }

    /// Apply validated hot-updatable policy fields while ALWAYS preserving
    /// startup-locked `allowed_outbound_roots`.
    pub fn apply_hot_config(&mut self, hot: &OutboundMediaHotConfig) {
        self.enabled = hot.enabled;
        self.max_image_bytes = hot.max_image_bytes;
        self.max_audio_bytes = hot.max_audio_bytes;
        self.max_segments_per_message = hot.max_segments_per_message;
        self.allow_remote_http_url = hot.allow_remote_http_url;
        self.allowed_remote_hosts = hot.allowed_remote_hosts.clone();
    }

    pub fn validate(&self) -> Result<(), String> {
        self.to_hot_config().validate()?;
        if !(1..=9).contains(&self.max_images_per_message) {
            return Err("outbound_media.max_images_per_message must be in 1..=9".into());
        }
        for root in &self.allowed_outbound_roots {
            let trimmed = root.trim();
            if trimmed.is_empty()
                || trimmed.chars().any(|c| c.is_control())
                || !Path::new(trimmed).is_absolute()
                || Path::new(trimmed)
                    .components()
                    .any(|c| matches!(c, std::path::Component::ParentDir))
            {
                return Err(format!(
                    "outbound_media.allowed_outbound_roots entry must be clean absolute path: {root:?}"
                ));
            }
        }
        Ok(())
    }
}

#[derive(Deserialize)]
#[serde(default, deny_unknown_fields)]
struct ChannelAdminConfigWire {
    permission_awareness_enabled: bool,
    proactive_moderation_enabled: bool,
    mute_window_ms: i64,
    max_mutes_per_window: u32,
    default_mute_seconds: u32,
    max_mute_seconds: u32,
    #[serde(default, rename = "role_cache_ttl_ms")]
    _deprecated_role_cache_ttl_ms: Option<i64>,
}

impl Default for ChannelAdminConfigWire {
    fn default() -> Self {
        let d = ChannelAdminConfig::default();
        Self {
            permission_awareness_enabled: d.permission_awareness_enabled,
            proactive_moderation_enabled: d.proactive_moderation_enabled,
            mute_window_ms: d.mute_window_ms,
            max_mutes_per_window: d.max_mutes_per_window,
            default_mute_seconds: d.default_mute_seconds,
            max_mute_seconds: d.max_mute_seconds,
            _deprecated_role_cache_ttl_ms: None,
        }
    }
}

impl From<ChannelAdminConfigWire> for ChannelAdminConfig {
    fn from(w: ChannelAdminConfigWire) -> Self {
        Self {
            permission_awareness_enabled: w.permission_awareness_enabled,
            proactive_moderation_enabled: w.proactive_moderation_enabled,
            mute_window_ms: w.mute_window_ms,
            max_mutes_per_window: w.max_mutes_per_window,
            default_mute_seconds: w.default_mute_seconds,
            max_mute_seconds: w.max_mute_seconds,
        }
    }
}

/// Group administration governance configuration (`[channel_admin]`, legacy alias `[qq_admin]`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(from = "ChannelAdminConfigWire")]
pub struct ChannelAdminConfig {
    pub permission_awareness_enabled: bool,
    pub proactive_moderation_enabled: bool,
    pub mute_window_ms: i64,
    pub max_mutes_per_window: u32,
    pub default_mute_seconds: u32,
    pub max_mute_seconds: u32,
}

impl Default for ChannelAdminConfig {
    fn default() -> Self {
        Self {
            permission_awareness_enabled: true,
            proactive_moderation_enabled: true,
            mute_window_ms: 600_000,
            max_mutes_per_window: 6,
            default_mute_seconds: 60,
            max_mute_seconds: 86_400,
        }
    }
}

impl ChannelAdminConfig {
    pub fn validate(&self) -> Result<(), String> {
        if !(60_000..=3_600_000).contains(&self.mute_window_ms) {
            return Err("channel_admin.mute_window_ms must be in 60000..=3600000".into());
        }
        if !(1..=20).contains(&self.max_mutes_per_window) {
            return Err("channel_admin.max_mutes_per_window must be in 1..=20".into());
        }
        if !(1..=86_400).contains(&self.default_mute_seconds) {
            return Err("channel_admin.default_mute_seconds must be in 1..=86400".into());
        }
        if !(60..=2_592_000).contains(&self.max_mute_seconds) {
            return Err("channel_admin.max_mute_seconds must be in 60..=2592000".into());
        }
        if self.default_mute_seconds > self.max_mute_seconds {
            return Err("channel_admin.default_mute_seconds must be <= max_mute_seconds".into());
        }
        Ok(())
    }
}

/// Social feed scheduling and governance configuration (`[social_feed]`, legacy alias `[qzone]`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SocialFeedConfig {
    pub enabled: bool,
    pub dry_run: bool,
    pub inject_recent_posts: bool,
    pub inject_recent_posts_limit: usize,
    pub auto_publish_enabled: bool,
    pub publish_hours: Vec<u8>,
    pub daily_publish_limit: u32,
    pub min_publish_interval_ms: i64,
    pub require_review: bool,
    pub llm_manage_enabled: bool,
    pub action_timeout_ms: u64,
}

impl Default for SocialFeedConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            dry_run: true,
            inject_recent_posts: true,
            inject_recent_posts_limit: 3,
            auto_publish_enabled: false,
            publish_hours: vec![12, 21],
            daily_publish_limit: 1,
            min_publish_interval_ms: 21_600_000,
            require_review: true,
            llm_manage_enabled: true,
            action_timeout_ms: 15_000,
        }
    }
}

impl SocialFeedConfig {
    pub fn validate(&self) -> Result<(), String> {
        if !(1..=5).contains(&self.inject_recent_posts_limit) {
            return Err("social_feed.inject_recent_posts_limit must be in 1..=5".into());
        }
        if self.publish_hours.len() > 6 {
            return Err("social_feed.publish_hours must have at most 6 entries".into());
        }
        for &h in &self.publish_hours {
            if h > 23 {
                return Err(format!(
                    "social_feed.publish_hours entry out of range 0..=23: {h}"
                ));
            }
        }
        if !(1..=5).contains(&self.daily_publish_limit) {
            return Err("social_feed.daily_publish_limit must be in 1..=5".into());
        }
        if !(1_800_000..=86_400_000).contains(&self.min_publish_interval_ms) {
            return Err("social_feed.min_publish_interval_ms must be in 1800000..=86400000".into());
        }
        if !(3_000..=60_000).contains(&self.action_timeout_ms) {
            return Err("social_feed.action_timeout_ms must be in 3000..=60000".into());
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct AdminChannelAdminAuditsQuery {
    pub group_id: Option<String>,
    pub action_kind: Option<String>,
    pub limit: Option<usize>,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct AdminSocialFeedAuditsQuery {
    pub status: Option<String>,
    pub limit: Option<usize>,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct AdminSocialFeedPreviewReq {
    #[serde(default)]
    pub topic: Option<String>,
}

/// Platform-agnostic runtime control port allowing admin/owner/tool actions to interact
/// with live channel adapters (group moderation, media fetch, social feed, proxy updates)
/// without coupling storage or runtime logic to any specific IM transport.
pub trait ChannelControl: Send + Sync + 'static {
    fn descriptor(&self) -> ChannelDescriptor {
        let snap = self.connection_snapshot();
        ChannelDescriptor {
            id: snap.instance,
            kind: snap.kind.clone(),
            display_name: snap.kind.as_str().to_owned(),
            capabilities: ChannelCapabilities::default(),
        }
    }

    fn trigger_group_member_refresh(&self, group_id: &str) -> bool;
    fn connection_snapshot(&self) -> ChannelConnectionStatus;
    fn notify_outbound(&self) {}

    fn fetch_image(
        &self,
        _file: &str,
        _media_ref: Option<&str>,
        _md5: Option<&str>,
        _timeout_ms: u64,
    ) -> Result<FetchedMediaPayload, Error> {
        Err(Error::Unavailable)
    }

    fn set_group_ban(
        &self,
        _group_id: &str,
        _user_id: &str,
        _duration_sec: u32,
        _timeout_ms: u64,
    ) -> Result<(), Error> {
        Err(Error::Unavailable)
    }

    fn set_group_whole_ban(
        &self,
        _group_id: &str,
        _enable: bool,
        _timeout_ms: u64,
    ) -> Result<(), Error> {
        Err(Error::Unavailable)
    }

    fn set_group_kick(
        &self,
        _group_id: &str,
        _user_id: &str,
        _reject_add_request: bool,
        _timeout_ms: u64,
    ) -> Result<(), Error> {
        Err(Error::Unavailable)
    }

    fn delete_msg(&self, _message_id: &str, _timeout_ms: u64) -> Result<(), Error> {
        Err(Error::Unavailable)
    }

    fn set_group_card(
        &self,
        _group_id: &str,
        _user_id: &str,
        _card: &str,
        _timeout_ms: u64,
    ) -> Result<(), Error> {
        Err(Error::Unavailable)
    }

    fn social_feed_list_self(
        &self,
        _limit: usize,
        _refresh: bool,
        _timeout_ms: u64,
    ) -> Result<Vec<SocialFeedPostView>, Error> {
        Err(Error::Unavailable)
    }

    fn social_feed_publish(
        &self,
        _content: &str,
        _image_paths: &[String],
        _timeout_ms: u64,
    ) -> Result<String, Error> {
        Err(Error::Unavailable)
    }

    fn social_feed_reply_comment(
        &self,
        _tid: &str,
        _target_id: &str,
        _comment_id: Option<&str>,
        _content: &str,
        _timeout_ms: u64,
    ) -> Result<(), Error> {
        Err(Error::Unavailable)
    }

    fn social_feed_delete_post(&self, _tid: &str, _timeout_ms: u64) -> Result<(), Error> {
        Err(Error::Unavailable)
    }

    fn social_feed_view_feed(
        &self,
        _target_id: Option<&str>,
        _limit: usize,
        _timeout_ms: u64,
    ) -> Result<Vec<SocialFeedPostView>, Error> {
        Err(Error::Unavailable)
    }

    fn update_network_proxy(&self, _cfg: &ChannelProxyConfig) {}
}

/// Lifecycle & metadata contract implemented by every Silian channel adapter.
pub trait ChannelAdapter: Send + Sync + 'static {
    fn descriptor(&self) -> ChannelDescriptor;

    fn capabilities(&self) -> ChannelCapabilities {
        self.descriptor().capabilities
    }

    fn status(&self) -> ChannelConnectionStatus;

    fn control(&self) -> Option<Arc<dyn ChannelControl>> {
        None
    }

    /// Trigger graceful shutdown of this channel adapter.
    fn request_shutdown(&self, _reason: &str) {}
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn channel_configs_validate_defaults_and_reject_invalid() {
        assert!(ChannelAdminConfig::default().validate().is_ok());
        assert!(SocialFeedConfig::default().validate().is_ok());
        assert!(OutboundMediaConfig::default().validate().is_ok());

        let bad_admin = ChannelAdminConfig {
            default_mute_seconds: 120,
            max_mute_seconds: 60,
            ..ChannelAdminConfig::default()
        };
        assert!(bad_admin.validate().is_err());

        let bad_feed = SocialFeedConfig {
            publish_hours: vec![24],
            ..SocialFeedConfig::default()
        };
        assert!(bad_feed.validate().is_err());
    }

    #[test]
    fn channel_kind_and_group_role_roundtrip() {
        assert_eq!(ChannelKind::WebChat.as_str(), "webchat");
        assert_eq!(ChannelKind::OneBotV11.as_str(), "onebot_v11");
        assert_eq!(ChannelKind::Custom("matrix".into()).as_str(), "matrix");

        assert_eq!(GroupRole::parse("owner"), GroupRole::Owner);
        assert_eq!(GroupRole::parse("admin"), GroupRole::Admin);
        assert_eq!(GroupRole::parse("member"), GroupRole::Member);
        assert!(GroupRole::Owner.can_moderate());
        assert!(GroupRole::Admin.can_moderate());
        assert!(!GroupRole::Member.can_moderate());
    }
}
