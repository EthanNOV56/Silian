//! Persona-neutral & account-neutral configuration and DTO contracts for
//! multi-source restrained proactive messaging and Shadow observation (`proactive-companion`, v15).

use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

fn default_mode() -> String {
    "shadow".into()
}
fn default_quiet_start_hour() -> u8 {
    23
}
fn default_quiet_end_hour() -> u8 {
    7
}
fn default_min_interval_ms() -> i64 {
    10_800_000 // 3h
}
fn default_daily_budget() -> i64 {
    3
}
fn default_max_unreplied_streak() -> u32 {
    2
}
fn default_backoff_base_ms() -> i64 {
    21_600_000 // 6h
}
fn default_recent_chat_cooldown_ms() -> i64 {
    900_000 // 15m
}
fn default_checkin_idle_threshold_ms() -> i64 {
    129_600_000 // 36h
}
fn default_scan_interval_ms() -> i64 {
    60_000
}
fn default_true() -> bool {
    true
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ProactiveCompanionConfig {
    pub enabled: bool,
    #[serde(default = "default_mode")]
    pub mode: String, // "off" | "shadow" | "send"
    #[serde(default)]
    pub allowed_private_peers: Vec<String>,
    #[serde(default = "default_quiet_start_hour")]
    pub quiet_start_hour: u8,
    #[serde(default = "default_quiet_end_hour")]
    pub quiet_end_hour: u8,
    #[serde(default = "default_min_interval_ms")]
    pub min_interval_ms: i64,
    #[serde(default = "default_daily_budget")]
    pub daily_budget: i64,
    #[serde(default = "default_max_unreplied_streak")]
    pub max_unreplied_streak: u32,
    #[serde(default = "default_backoff_base_ms")]
    pub backoff_base_ms: i64,
    #[serde(default = "default_recent_chat_cooldown_ms")]
    pub recent_chat_cooldown_ms: i64,
    #[serde(default = "default_checkin_idle_threshold_ms")]
    pub checkin_idle_threshold_ms: i64,
    #[serde(default = "default_scan_interval_ms")]
    pub scan_interval_ms: i64,
    #[serde(default = "default_true")]
    pub enable_follow_up: bool,
    #[serde(default = "default_true")]
    pub enable_life_spillover: bool,
    #[serde(default = "default_true")]
    pub enable_commitment_reminder: bool,
    #[serde(default = "default_true")]
    pub enable_idle_checkin: bool,
}

impl Default for ProactiveCompanionConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            mode: default_mode(),
            allowed_private_peers: Vec::new(),
            quiet_start_hour: default_quiet_start_hour(),
            quiet_end_hour: default_quiet_end_hour(),
            min_interval_ms: default_min_interval_ms(),
            daily_budget: default_daily_budget(),
            max_unreplied_streak: default_max_unreplied_streak(),
            backoff_base_ms: default_backoff_base_ms(),
            recent_chat_cooldown_ms: default_recent_chat_cooldown_ms(),
            checkin_idle_threshold_ms: default_checkin_idle_threshold_ms(),
            scan_interval_ms: default_scan_interval_ms(),
            enable_follow_up: true,
            enable_life_spillover: true,
            enable_commitment_reminder: true,
            enable_idle_checkin: true,
        }
    }
}

impl ProactiveCompanionConfig {
    pub fn validate(&self) -> Result<(), String> {
        if !matches!(self.mode.as_str(), "off" | "shadow" | "send") {
            return Err(format!(
                "proactive_companion.mode must be 'off', 'shadow', or 'send', got {:?}",
                self.mode
            ));
        }
        if self.allowed_private_peers.len() > 64 {
            return Err("proactive_companion.allowed_private_peers exceeds 64 entries".into());
        }
        let mut seen = BTreeSet::new();
        for p in &self.allowed_private_peers {
            let trimmed = p.trim();
            if trimmed.is_empty()
                || trimmed.len() > 64
                || trimmed.chars().any(|c| c.is_control() || c.is_whitespace())
            {
                return Err(format!(
                    "proactive_companion.allowed_private_peers contains invalid peer '{p}'"
                ));
            }
            if !seen.insert(trimmed.to_owned()) {
                return Err(format!(
                    "proactive_companion.allowed_private_peers contains duplicate '{trimmed}'"
                ));
            }
        }
        if self.quiet_start_hour > 23 || self.quiet_end_hour > 23 {
            return Err("proactive_companion quiet hours must be in 0..=23".into());
        }
        if !(60_000..=86_400_000).contains(&self.min_interval_ms) {
            return Err("proactive_companion.min_interval_ms must be in 60000..=86400000".into());
        }
        if !(1..=20).contains(&self.daily_budget) {
            return Err("proactive_companion.daily_budget must be in 1..=20".into());
        }
        if !(1..=5).contains(&self.max_unreplied_streak) {
            return Err("proactive_companion.max_unreplied_streak must be in 1..=5".into());
        }
        if !(300_000..=172_800_000).contains(&self.backoff_base_ms) {
            return Err("proactive_companion.backoff_base_ms must be in 300000..=172800000".into());
        }
        if !(0..=7_200_000).contains(&self.recent_chat_cooldown_ms) {
            return Err(
                "proactive_companion.recent_chat_cooldown_ms must be in 0..=7200000".into(),
            );
        }
        if !(3_600_000..=604_800_000).contains(&self.checkin_idle_threshold_ms) {
            return Err(
                "proactive_companion.checkin_idle_threshold_ms must be in 3600000..=604800000"
                    .into(),
            );
        }
        if !(10_000..=600_000).contains(&self.scan_interval_ms) {
            return Err("proactive_companion.scan_interval_ms must be in 10000..=600000".into());
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct ProactiveCandidateCreateReq {
    pub peer_id: String,
    pub trigger_kind: String,
    pub topic: String,
    pub context_fact: String,
    pub due_at_ms: i64,
    pub expires_at_ms: i64,
    #[serde(default)]
    pub source_ref: Option<String>,
}

impl ProactiveCandidateCreateReq {
    pub fn validate(&self) -> Result<(), String> {
        let peer = self.peer_id.trim();
        if peer.is_empty() || peer.len() > 64 || peer.chars().any(|c| c.is_control()) {
            return Err("peer_id must be 1..=64 printable chars".into());
        }
        if !matches!(
            self.trigger_kind.as_str(),
            "follow_up" | "life_spillover" | "commitment_reminder" | "idle_checkin"
        ) {
            return Err("unsupported trigger_kind".into());
        }
        let tc = self.topic.trim().chars().count();
        if tc == 0 || tc > 80 || self.topic.chars().any(|c| c.is_control()) {
            return Err("topic must be 1..=80 printable chars".into());
        }
        let fc = self.context_fact.trim().chars().count();
        if fc == 0 || fc > 300 || self.context_fact.chars().any(|c| c.is_control()) {
            return Err("context_fact must be 1..=300 printable chars".into());
        }
        if self.expires_at_ms <= self.due_at_ms {
            return Err("expires_at_ms must be greater than due_at_ms".into());
        }
        Ok(())
    }
}
