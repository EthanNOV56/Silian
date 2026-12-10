//! Persona-neutral protocol types and configuration contracts for the world map,
//! physiological sleep rhythm, presence-driven delayed reply, external reality anchors,
//! external activity locks, and cross-persona shared world events (`world-life-rhythm`).

use serde::{Deserialize, Serialize};

pub const DEFAULT_OPEN_METEO_ENDPOINT: &str = "https://api.open-meteo.com/v1/forecast";

fn default_true() -> bool {
    true
}
fn default_weather_provider() -> String {
    "open_meteo".into()
}
fn default_weather_endpoint() -> String {
    DEFAULT_OPEN_METEO_ENDPOINT.into()
}
fn default_weather_refresh_ms() -> i64 {
    7_200_000
}
fn default_weather_timeout_ms() -> u64 {
    6_000
}
fn default_tick_interval_ms() -> i64 {
    60_000
}
fn default_soft_busy_delay_min_ms() -> i64 {
    30_000
}
fn default_soft_busy_delay_max_ms() -> i64 {
    150_000
}
fn default_drowsy_delay_ms() -> i64 {
    45_000
}
fn default_hard_busy_max_defer_ms() -> i64 {
    14_400_000
}
fn default_sleep_max_defer_ms() -> i64 {
    43_200_000
}
fn default_chat_hold_normal_ms() -> i64 {
    240_000
}
fn default_chat_hold_keep_ms() -> i64 {
    480_000
}
fn default_group_chat_hold_ms() -> i64 {
    150_000
}
fn default_proactive_hold_ms() -> i64 {
    300_000
}
fn default_urgent_interrupt_window_ms() -> i64 {
    300_000
}
fn default_urgent_interrupt_min_messages() -> usize {
    3
}
fn default_urgent_interrupt_cooldown_ms() -> i64 {
    1_800_000
}
fn default_meal_daily_llm_budget() -> u32 {
    6
}
fn default_meal_recent_count() -> usize {
    8
}
fn default_intentions_trigger_minute() -> u16 {
    450
}
fn default_intentions_count() -> usize {
    4
}
fn default_daily_life_llm_budget() -> u32 {
    4
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ExternalAnchorConfig {
    pub weather_enabled: bool,
    #[serde(default = "default_weather_provider")]
    pub weather_provider: String,
    #[serde(default = "default_weather_endpoint")]
    pub weather_endpoint: String,
    #[serde(default = "default_weather_refresh_ms")]
    pub weather_refresh_ms: i64,
    #[serde(default = "default_weather_timeout_ms")]
    pub weather_timeout_ms: u64,
    pub allow_private_endpoint: bool,
    #[serde(default)]
    pub holiday_dates: Vec<String>,
    #[serde(default)]
    pub workday_override_dates: Vec<String>,
}

impl Default for ExternalAnchorConfig {
    fn default() -> Self {
        Self {
            weather_enabled: false,
            weather_provider: default_weather_provider(),
            weather_endpoint: default_weather_endpoint(),
            weather_refresh_ms: default_weather_refresh_ms(),
            weather_timeout_ms: default_weather_timeout_ms(),
            allow_private_endpoint: false,
            holiday_dates: Vec::new(),
            workday_override_dates: Vec::new(),
        }
    }
}

fn valid_iso_date(s: &str) -> bool {
    if !s.is_ascii() {
        return false;
    }
    let b = s.as_bytes();
    if b.len() != 10 || b.get(4) != Some(&b'-') || b.get(7) != Some(&b'-') {
        return false;
    }
    let y: Option<u32> = s.get(0..4).and_then(|p| p.parse().ok());
    let m: Option<u32> = s.get(5..7).and_then(|p| p.parse().ok());
    let d: Option<u32> = s.get(8..10).and_then(|p| p.parse().ok());
    matches!((y, m, d), (Some(y), Some(1..=12), Some(1..=31)) if (1970..=2100).contains(&y))
}

impl ExternalAnchorConfig {
    pub fn validate(&self) -> Result<(), String> {
        let provider = self.weather_provider.trim();
        if provider != "open_meteo" {
            return Err(format!(
                "world_life.external_anchor.weather_provider unsupported: '{provider}' (expected 'open_meteo')"
            ));
        }
        let ep = self.weather_endpoint.trim();
        if ep.is_empty() || ep.len() > 256 {
            return Err("world_life.external_anchor.weather_endpoint must be 1..=256 chars".into());
        }
        if !ep.starts_with("https://") {
            let loopback = ep.starts_with("http://127.0.0.1") || ep.starts_with("http://[::1]");
            if !(self.allow_private_endpoint && loopback) {
                return Err(
                    "world_life.external_anchor.weather_endpoint must use https:// (or loopback when allow_private_endpoint=true)"
                        .into(),
                );
            }
        }
        if !(300_000..=86_400_000).contains(&self.weather_refresh_ms) {
            return Err(
                "world_life.external_anchor.weather_refresh_ms must be in 300000..=86400000".into(),
            );
        }
        if !(500..=30_000).contains(&self.weather_timeout_ms) {
            return Err(
                "world_life.external_anchor.weather_timeout_ms must be in 500..=30000".into(),
            );
        }
        if self.holiday_dates.len() > 200 || self.workday_override_dates.len() > 200 {
            return Err("world_life.external_anchor date overrides exceed 200 entries".into());
        }
        for d in &self.holiday_dates {
            if !valid_iso_date(d.trim()) {
                return Err(format!(
                    "invalid holiday_dates entry '{d}', expected YYYY-MM-DD"
                ));
            }
        }
        for d in &self.workday_override_dates {
            if !valid_iso_date(d.trim()) {
                return Err(format!(
                    "invalid workday_override_dates entry '{d}', expected YYYY-MM-DD"
                ));
            }
        }
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct WorldLifeConfig {
    pub enabled: bool,
    pub world_map_path: Option<String>,
    pub life_profile_path: Option<String>,
    #[serde(default = "default_tick_interval_ms")]
    pub tick_interval_ms: i64,
    #[serde(default = "default_true")]
    pub presence_delay_enabled: bool,
    #[serde(default = "default_soft_busy_delay_min_ms")]
    pub soft_busy_delay_min_ms: i64,
    #[serde(default = "default_soft_busy_delay_max_ms")]
    pub soft_busy_delay_max_ms: i64,
    #[serde(default = "default_drowsy_delay_ms")]
    pub drowsy_delay_ms: i64,
    #[serde(default = "default_hard_busy_max_defer_ms")]
    pub hard_busy_max_defer_ms: i64,
    #[serde(default = "default_sleep_max_defer_ms")]
    pub sleep_max_defer_ms: i64,
    #[serde(default = "default_chat_hold_normal_ms")]
    pub chat_hold_normal_ms: i64,
    #[serde(default = "default_chat_hold_keep_ms")]
    pub chat_hold_keep_ms: i64,
    #[serde(default = "default_group_chat_hold_ms")]
    pub group_chat_hold_ms: i64,
    #[serde(default = "default_proactive_hold_ms")]
    pub proactive_hold_ms: i64,
    #[serde(default = "default_true")]
    pub allow_close_urgent_interrupt: bool,
    #[serde(default = "default_urgent_interrupt_window_ms")]
    pub urgent_interrupt_window_ms: i64,
    #[serde(default = "default_urgent_interrupt_min_messages")]
    pub urgent_interrupt_min_messages: usize,
    #[serde(default = "default_urgent_interrupt_cooldown_ms")]
    pub urgent_interrupt_cooldown_ms: i64,
    #[serde(default = "default_true")]
    pub natural_closing_silence: bool,
    #[serde(default = "default_true")]
    pub hunger_enabled: bool,
    #[serde(default = "default_true")]
    pub meal_planner_enabled: bool,
    #[serde(default = "default_meal_daily_llm_budget")]
    pub meal_daily_llm_budget: u32,
    #[serde(default = "default_meal_recent_count")]
    pub meal_recent_count: usize,
    #[serde(default = "default_true")]
    pub intentions_enabled: bool,
    #[serde(default = "default_intentions_trigger_minute")]
    pub intentions_trigger_minute: u16,
    #[serde(default = "default_intentions_count")]
    pub intentions_count: usize,
    #[serde(default = "default_true")]
    pub diary_enabled: bool,
    #[serde(default = "default_daily_life_llm_budget")]
    pub daily_life_llm_budget: u32,
    #[serde(default)]
    pub external_anchor: ExternalAnchorConfig,
}

impl Default for WorldLifeConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            world_map_path: None,
            life_profile_path: None,
            tick_interval_ms: default_tick_interval_ms(),
            presence_delay_enabled: true,
            soft_busy_delay_min_ms: default_soft_busy_delay_min_ms(),
            soft_busy_delay_max_ms: default_soft_busy_delay_max_ms(),
            drowsy_delay_ms: default_drowsy_delay_ms(),
            hard_busy_max_defer_ms: default_hard_busy_max_defer_ms(),
            sleep_max_defer_ms: default_sleep_max_defer_ms(),
            chat_hold_normal_ms: default_chat_hold_normal_ms(),
            chat_hold_keep_ms: default_chat_hold_keep_ms(),
            group_chat_hold_ms: default_group_chat_hold_ms(),
            proactive_hold_ms: default_proactive_hold_ms(),
            allow_close_urgent_interrupt: true,
            urgent_interrupt_window_ms: default_urgent_interrupt_window_ms(),
            urgent_interrupt_min_messages: default_urgent_interrupt_min_messages(),
            urgent_interrupt_cooldown_ms: default_urgent_interrupt_cooldown_ms(),
            natural_closing_silence: true,
            hunger_enabled: true,
            meal_planner_enabled: true,
            meal_daily_llm_budget: default_meal_daily_llm_budget(),
            meal_recent_count: default_meal_recent_count(),
            intentions_enabled: true,
            intentions_trigger_minute: default_intentions_trigger_minute(),
            intentions_count: default_intentions_count(),
            diary_enabled: true,
            daily_life_llm_budget: default_daily_life_llm_budget(),
            external_anchor: ExternalAnchorConfig::default(),
        }
    }
}

impl WorldLifeConfig {
    pub fn validate(&self) -> Result<(), String> {
        if !(10_000..=600_000).contains(&self.tick_interval_ms) {
            return Err("world_life.tick_interval_ms must be in 10000..=600000".into());
        }
        if !(0..=3_600_000).contains(&self.soft_busy_delay_min_ms) {
            return Err("world_life.soft_busy_delay_min_ms must be in 0..=3600000".into());
        }
        if self.soft_busy_delay_max_ms < self.soft_busy_delay_min_ms
            || self.soft_busy_delay_max_ms > 3_600_000
        {
            return Err(
                "world_life.soft_busy_delay_max_ms must be in soft_busy_delay_min_ms..=3600000"
                    .into(),
            );
        }
        if !(0..=600_000).contains(&self.drowsy_delay_ms) {
            return Err("world_life.drowsy_delay_ms must be in 0..=600000".into());
        }
        if !(60_000..=43_200_000).contains(&self.hard_busy_max_defer_ms) {
            return Err("world_life.hard_busy_max_defer_ms must be in 60000..=43200000".into());
        }
        if !(300_000..=86_400_000).contains(&self.sleep_max_defer_ms) {
            return Err("world_life.sleep_max_defer_ms must be in 300000..=86400000".into());
        }
        if !(0..=3_600_000).contains(&self.chat_hold_normal_ms) {
            return Err("world_life.chat_hold_normal_ms must be in 0..=3600000".into());
        }
        if !(0..=3_600_000).contains(&self.chat_hold_keep_ms) {
            return Err("world_life.chat_hold_keep_ms must be in 0..=3600000".into());
        }
        if !(0..=1_800_000).contains(&self.group_chat_hold_ms) {
            return Err("world_life.group_chat_hold_ms must be in 0..=1800000".into());
        }
        if !(0..=1_800_000).contains(&self.proactive_hold_ms) {
            return Err("world_life.proactive_hold_ms must be in 0..=1800000".into());
        }
        if !(30_000..=1_800_000).contains(&self.urgent_interrupt_window_ms) {
            return Err("world_life.urgent_interrupt_window_ms must be in 30000..=1800000".into());
        }
        if !(2..=10).contains(&self.urgent_interrupt_min_messages) {
            return Err("world_life.urgent_interrupt_min_messages must be in 2..=10".into());
        }
        if !(60_000..=14_400_000).contains(&self.urgent_interrupt_cooldown_ms) {
            return Err(
                "world_life.urgent_interrupt_cooldown_ms must be in 60000..=14400000".into(),
            );
        }
        if self.meal_daily_llm_budget > 24 {
            return Err("world_life.meal_daily_llm_budget must be in 0..=24".into());
        }
        if !(1..=20).contains(&self.meal_recent_count) {
            return Err("world_life.meal_recent_count must be in 1..=20".into());
        }
        if self.intentions_trigger_minute > 1439 {
            return Err("world_life.intentions_trigger_minute must be in 0..=1439".into());
        }
        if !(3..=5).contains(&self.intentions_count) {
            return Err("world_life.intentions_count must be in 3..=5".into());
        }
        if self.daily_life_llm_budget > 20 {
            return Err("world_life.daily_life_llm_budget must be in 0..=20".into());
        }
        self.external_anchor.validate()?;
        Ok(())
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct ExternalActivityLockReq {
    pub lock_id: String,
    pub source: String,
    pub title: String,
    #[serde(default)]
    pub location_id: Option<String>,
    pub interruptibility: String,
    pub ttl_ms: i64,
    #[serde(default)]
    pub share_summary: String,
}

impl ExternalActivityLockReq {
    pub fn validate(&self) -> Result<(), String> {
        let lid = self.lock_id.trim();
        if lid.is_empty()
            || lid.len() > 64
            || !lid
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | ':'))
        {
            return Err("lock_id must be 1..=64 ASCII [a-zA-Z0-9_:-]".into());
        }
        let src = self.source.trim();
        if src.is_empty() || src.len() > 64 {
            return Err("source must be 1..=64 chars".into());
        }
        let title = self.title.trim();
        let title_chars = title.chars().count();
        if title_chars == 0 || title_chars > 48 || title.chars().any(|c| c.is_control()) {
            return Err("title must be 1..=48 printable chars".into());
        }
        if !matches!(self.interruptibility.as_str(), "soft_busy" | "hard_busy") {
            return Err("interruptibility must be 'soft_busy' or 'hard_busy'".into());
        }
        if !(60_000..=14_400_000).contains(&self.ttl_ms) {
            return Err("ttl_ms must be in 60000..=14400000".into());
        }
        if self.share_summary.chars().count() > 200
            || self.share_summary.chars().any(|c| c.is_control())
        {
            return Err("share_summary must be <= 200 printable chars".into());
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct AdminWorldLifeWakeReq {
    #[serde(default)]
    pub conversation: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub struct SharedWorldEventDto {
    pub event_id: String,
    pub world_id: String,
    pub origin_persona_id: String,
    pub location_id: String,
    pub event_kind: String,
    pub summary: String,
    pub visibility: String,
    pub occurred_at_ms: i64,
}

impl SharedWorldEventDto {
    pub fn validate(&self) -> Result<(), String> {
        if self.event_id.trim().is_empty() || self.event_id.len() > 96 {
            return Err("event_id must be 1..=96 chars".into());
        }
        if self.world_id.trim().is_empty() || self.world_id.len() > 64 {
            return Err("world_id must be 1..=64 chars".into());
        }
        if self.origin_persona_id.trim().is_empty() || self.origin_persona_id.len() > 64 {
            return Err("origin_persona_id must be 1..=64 chars".into());
        }
        if self.location_id.trim().is_empty() || self.location_id.len() > 64 {
            return Err("location_id must be 1..=64 chars".into());
        }
        if self.event_kind.trim().is_empty() || self.event_kind.len() > 48 {
            return Err("event_kind must be 1..=48 chars".into());
        }
        let sum_chars = self.summary.trim().chars().count();
        if sum_chars == 0 || sum_chars > 240 || self.summary.chars().any(|c| c.is_control()) {
            return Err("summary must be 1..=240 printable chars".into());
        }
        if !matches!(self.visibility.as_str(), "world_public" | "location_local") {
            return Err("visibility must be 'world_public' or 'location_local'".into());
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct SharedWorldEventsQuery {
    pub world_id: Option<String>,
    pub after_ms: Option<i64>,
    pub limit: Option<usize>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct SharedWorldEventsImportReq {
    pub events: Vec<SharedWorldEventDto>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn valid_iso_date_rejects_non_ascii_without_panic() {
        assert!(valid_iso_date("2026-11-22"));
        assert!(!valid_iso_date("2026年-1-1"));
        assert!(!valid_iso_date("中a-b-cdef"));
        assert!(!valid_iso_date("2026-13-01"));
    }

    #[test]
    fn stab_08_world_life_rejects_misplaced_weather_enabled() {
        let bad = r#"{"enabled": true, "weather_enabled": true}"#;
        let res = serde_json::from_str::<WorldLifeConfig>(bad);
        assert!(
            res.is_err(),
            "misplaced top-level weather_enabled must fail deserialization instead of being ignored"
        );
        let good = r#"{"enabled": true, "external_anchor": {"weather_enabled": true}}"#;
        let parsed = serde_json::from_str::<WorldLifeConfig>(good).unwrap();
        assert!(parsed.external_anchor.weather_enabled);
    }
}
