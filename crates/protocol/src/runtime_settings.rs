use crate::ChatBatchingConfig;
use serde::{Deserialize, Serialize};

/// Hot-updatable `[onebot]` behavioral tuning parameters (excludes startup-locked
/// transport/auth fields such as `listen`, `path`, `token_env`, `self_id`, `owner_ids`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct OneBotBehaviorConfig {
    pub private_chat_enabled: bool,
    pub group_require_mention: bool,
    pub group_cooldown_ms: i64,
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

impl Default for OneBotBehaviorConfig {
    fn default() -> Self {
        let b = ChatBatchingConfig::default();
        Self {
            private_chat_enabled: true,
            group_require_mention: false,
            group_cooldown_ms: 0,
            private_debounce_ms: b.private_debounce_ms,
            private_typing_extend_ms: b.private_typing_extend_ms,
            private_max_wait_ms: b.private_max_wait_ms,
            group_batch_window_ms: b.group_batch_window_ms,
            group_batch_max_messages: b.group_batch_max_messages,
            group_natural_join: b.group_natural_join,
            group_followup_window_ms: b.group_followup_window_ms,
            group_density_window_ms: b.group_density_window_ms,
            group_density_max_replies: b.group_density_max_replies,
            group_fatigue_halflife_ms: b.group_fatigue_halflife_ms,
        }
    }
}

impl OneBotBehaviorConfig {
    pub fn from_parts(
        private_chat_enabled: bool,
        group_require_mention: bool,
        group_cooldown_ms: i64,
        batching: ChatBatchingConfig,
    ) -> Self {
        Self {
            private_chat_enabled,
            group_require_mention,
            group_cooldown_ms,
            private_debounce_ms: batching.private_debounce_ms,
            private_typing_extend_ms: batching.private_typing_extend_ms,
            private_max_wait_ms: batching.private_max_wait_ms,
            group_batch_window_ms: batching.group_batch_window_ms,
            group_batch_max_messages: batching.group_batch_max_messages,
            group_natural_join: batching.group_natural_join,
            group_followup_window_ms: batching.group_followup_window_ms,
            group_density_window_ms: batching.group_density_window_ms,
            group_density_max_replies: batching.group_density_max_replies,
            group_fatigue_halflife_ms: batching.group_fatigue_halflife_ms,
        }
    }

    pub fn to_batching_config(&self) -> ChatBatchingConfig {
        ChatBatchingConfig {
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
        }
    }

    pub fn validate(&self) -> Result<(), String> {
        if !(0..=3_600_000).contains(&self.group_cooldown_ms) {
            return Err("onebot.group_cooldown_ms must be in 0..=3600000".into());
        }
        if self.group_density_max_replies > 64 {
            return Err("onebot.group_density_max_replies must be in 0..=64".into());
        }
        self.to_batching_config().validate()
    }
}

/// Hot-updatable `[logging]` runtime controls (excludes startup-locked `dir`,
/// `max_file_bytes`, and `max_files`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct LoggingRuntimeConfig {
    pub level: String,
    pub wire_debug: bool,
}

impl Default for LoggingRuntimeConfig {
    fn default() -> Self {
        Self {
            level: "info".into(),
            wire_debug: false,
        }
    }
}

impl LoggingRuntimeConfig {
    pub fn normalized(&self) -> Self {
        Self {
            level: self.level.trim().to_ascii_lowercase(),
            wire_debug: self.wire_debug,
        }
    }

    pub fn validate(&self) -> Result<(), String> {
        match self.level.trim().to_ascii_lowercase().as_str() {
            "trace" | "debug" | "info" | "warn" | "error" => Ok(()),
            _ => Err("logging.level must be one of trace, debug, info, warn, error".into()),
        }
    }
}

pub use silian_channel_api::OutboundMediaHotConfig;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn runtime_setting_configs_validate_defaults_and_reject_invalid() {
        assert!(OneBotBehaviorConfig::default().validate().is_ok());
        assert!(LoggingRuntimeConfig::default().validate().is_ok());
        assert!(OutboundMediaHotConfig::default().validate().is_ok());

        let bad_onebot = OneBotBehaviorConfig {
            private_debounce_ms: 9_999,
            ..OneBotBehaviorConfig::default()
        };
        assert!(bad_onebot.validate().is_err());

        let bad_cooldown = OneBotBehaviorConfig {
            group_cooldown_ms: -1,
            ..OneBotBehaviorConfig::default()
        };
        assert!(bad_cooldown.validate().is_err());

        let bad_log = LoggingRuntimeConfig {
            level: "verbose".into(),
            wire_debug: false,
        };
        assert!(bad_log.validate().is_err());

        let bad_media = OutboundMediaHotConfig {
            max_image_bytes: 100,
            ..OutboundMediaHotConfig::default()
        };
        assert!(bad_media.validate().is_err());

        let bad_host = OutboundMediaHotConfig {
            allowed_remote_hosts: vec!["https://evil.com/path".into()],
            ..OutboundMediaHotConfig::default()
        };
        assert!(bad_host.validate().is_err());
    }
}
