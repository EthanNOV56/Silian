use serde::{Deserialize, Serialize};
use std::path::Path;

pub const DEFAULT_VISION_API_KEY_ENV: &str = "VISION_API_KEY";

/// Extended channel image segment metadata (backward-compatible with `Segment::ImageRef(String)`).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImageRefData {
    pub file: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub md5: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub media_ref: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mime: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub width: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub height: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file_size: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sub_type: Option<u8>,
}

pub use silian_channel_api::FetchedMediaPayload;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VisionDetail {
    Low,
    #[default]
    Auto,
    High,
}

impl VisionDetail {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Low => "low",
            Self::Auto => "auto",
            Self::High => "high",
        }
    }
}

/// Top-level `[vision]` runtime configuration (also persisted in SQLite `vision_config`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct VisionConfig {
    /// Enabled by default so private, `@self`, and open-floor group images work out of the box
    /// when `[providers.vision]` and `VISION_API_KEY` are configured; open-floor group images can
    /// still be disabled via config or Admin UI, and missing provider/key degrades fail-closed.
    pub enabled: bool,
    pub dhash_enabled: bool,
    pub dhash_max_distance: u32,
    pub dhash_scan_limit: usize,
    pub max_images_per_message: usize,
    pub max_images_per_turn: usize,
    pub max_image_bytes: usize,
    pub fetch_timeout_ms: u64,
    pub image_detail: VisionDetail,
    pub allow_group_open_floor_images: bool,
    pub persist_media_memory: bool,
    /// Startup-only whitelist of host roots for local image/staging reads (locked against Admin mutation).
    pub allowed_local_roots: Vec<String>,
    /// Startup-only flag allowing HTTPS remote URL fetch fallback (locked against Admin mutation).
    pub allow_remote_url_fetch: bool,
    pub remote_fetch_timeout_ms: u64,
    pub person_hourly_limit: u32,
    pub global_hourly_limit: u32,
    pub turn_limit: u32,
    pub max_retries: u32,
    pub retry_backoff_ms: u64,
}

impl Default for VisionConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            dhash_enabled: true,
            dhash_max_distance: 6,
            dhash_scan_limit: 2_000,
            max_images_per_message: 3,
            max_images_per_turn: 4,
            max_image_bytes: 5 * 1024 * 1024,
            fetch_timeout_ms: 8_000,
            image_detail: VisionDetail::Auto,
            allow_group_open_floor_images: true,
            persist_media_memory: true,
            allowed_local_roots: Vec::new(),
            allow_remote_url_fetch: false,
            remote_fetch_timeout_ms: 8_000,
            person_hourly_limit: 30,
            global_hourly_limit: 120,
            turn_limit: 4,
            max_retries: 1,
            retry_backoff_ms: 500,
        }
    }
}

impl VisionConfig {
    pub fn validate(&self) -> Result<(), String> {
        if self.dhash_max_distance > 16 {
            return Err("vision.dhash_max_distance must be in 0..=16".into());
        }
        if !(100..=10_000).contains(&self.dhash_scan_limit) {
            return Err("vision.dhash_scan_limit must be in 100..=10000".into());
        }
        if !(1..=8).contains(&self.max_images_per_message) {
            return Err("vision.max_images_per_message must be in 1..=8".into());
        }
        if !(1..=8).contains(&self.max_images_per_turn) {
            return Err("vision.max_images_per_turn must be in 1..=8".into());
        }
        if !(262_144..=10_485_760).contains(&self.max_image_bytes) {
            return Err("vision.max_image_bytes must be in 262144..=10485760".into());
        }
        if !(1_000..=30_000).contains(&self.fetch_timeout_ms) {
            return Err("vision.fetch_timeout_ms must be in 1000..=30000".into());
        }
        if !(1_000..=30_000).contains(&self.remote_fetch_timeout_ms) {
            return Err("vision.remote_fetch_timeout_ms must be in 1000..=30000".into());
        }
        if !(1..=1_000).contains(&self.person_hourly_limit) {
            return Err("vision.person_hourly_limit must be in 1..=1000".into());
        }
        if !(1..=10_000).contains(&self.global_hourly_limit) {
            return Err("vision.global_hourly_limit must be in 1..=10000".into());
        }
        if !(1..=8).contains(&self.turn_limit) {
            return Err("vision.turn_limit must be in 1..=8".into());
        }
        if self.max_retries > 3 {
            return Err("vision.max_retries must be in 0..=3".into());
        }
        if self.retry_backoff_ms > 5_000 {
            return Err("vision.retry_backoff_ms must be in 0..=5000".into());
        }
        for root in &self.allowed_local_roots {
            let trimmed = root.trim();
            if trimmed.is_empty() || trimmed.chars().any(char::is_control) {
                return Err(
                    "vision.allowed_local_roots entries must be non-empty paths without control chars"
                        .into(),
                );
            }
            let p = Path::new(trimmed);
            if !p.is_absolute()
                || p.components()
                    .any(|c| matches!(c, std::path::Component::ParentDir))
            {
                return Err(format!(
                    "vision.allowed_local_roots entry '{trimmed}' must be an absolute path without '..'"
                ));
            }
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct AdminVisionAssetsQuery {
    pub cache_scope: Option<String>,
    pub status: Option<String>,
    pub limit: Option<usize>,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct AdminVisionAuditsQuery {
    pub status: Option<String>,
    pub cache_hit: Option<String>,
    pub limit: Option<usize>,
}
