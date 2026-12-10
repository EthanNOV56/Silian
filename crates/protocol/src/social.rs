use serde::{Deserialize, Serialize};

/// Cross-chat disclosure classification for memory sources (also the domain baseline for Phase 4 media memory).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DisclosureLevel {
    /// Strictly private: never enters group Express or public output. May enter group Deliberate only as
    /// non-disclosable `private_context` under dual `allow_private` interlock and Review + code leak guard.
    #[default]
    PrivateStrict,
    /// Explicitly classified, sensitive-filtered non-private personal preference/nickname/public trait.
    /// Disclosable in group chats ONLY when this `person_id` is speaking.
    ShareableProfile,
    /// Group-native public content (existing `scope = 'group'` same-room semantics).
    PublicRoom,
}

impl DisclosureLevel {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::PrivateStrict => "private_strict",
            Self::ShareableProfile => "shareable_profile",
            Self::PublicRoom => "public_room",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "private_strict" => Some(Self::PrivateStrict),
            "shareable_profile" => Some(Self::ShareableProfile),
            "public_room" => Some(Self::PublicRoom),
            _ => None,
        }
    }
}

/// Sub-category for shareable speaker profile attributes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProfileCategory {
    Nickname,
    Preference,
    Hobby,
    PublicTrait,
    #[default]
    General,
}

impl ProfileCategory {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Nickname => "nickname",
            Self::Preference => "preference",
            Self::Hobby => "hobby",
            Self::PublicTrait => "public_trait",
            Self::General => "general",
        }
    }

    pub fn label_zh(&self) -> &'static str {
        match self {
            Self::Nickname => "称呼",
            Self::Preference => "偏好",
            Self::Hobby => "爱好",
            Self::PublicTrait => "公开特质",
            Self::General => "公开画像",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "nickname" => Some(Self::Nickname),
            "preference" => Some(Self::Preference),
            "hobby" => Some(Self::Hobby),
            "public_trait" => Some(Self::PublicTrait),
            "general" => Some(Self::General),
            _ => None,
        }
    }
}

/// Authorized recent group-to-private conversational snippet.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CrossChatSnippet {
    pub room_label: String,
    pub speaker_role: String,
    pub text: String,
    pub occurred_at: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub age_hint: Option<String>,
}

/// Runtime policy controlling cross-chat context continuity and graded disclosure (Decision D1 Option B).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct GlobalSocialConfig {
    pub group_to_private_enabled: bool,
    pub group_to_private_window_ms: i64,
    pub max_group_to_private_items: usize,
    pub private_to_group_deliberate_enabled: bool,
    pub shareable_profile_in_group_enabled: bool,
    pub max_private_context_items: usize,
    pub max_shareable_profile_items: usize,
}

impl Default for GlobalSocialConfig {
    fn default() -> Self {
        Self {
            group_to_private_enabled: true,
            group_to_private_window_ms: 1_800_000, // 30min
            max_group_to_private_items: 6,
            private_to_group_deliberate_enabled: true,
            shareable_profile_in_group_enabled: true,
            max_private_context_items: 6,
            max_shareable_profile_items: 4,
        }
    }
}

impl GlobalSocialConfig {
    pub fn validate(&self) -> Result<(), String> {
        if !(60_000..=604_800_000).contains(&self.group_to_private_window_ms) {
            return Err(
                "global_social.group_to_private_window_ms must be within 60000..=604800000".into(),
            );
        }
        if self.max_group_to_private_items > 16 {
            return Err("global_social.max_group_to_private_items must be within 0..=16".into());
        }
        if self.max_private_context_items > 16 {
            return Err("global_social.max_private_context_items must be within 0..=16".into());
        }
        if self.max_shareable_profile_items > 12 {
            return Err("global_social.max_shareable_profile_items must be within 0..=12".into());
        }
        Ok(())
    }
}

/// Query filter for Admin WebUI disclosure inspection.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct AdminDisclosureQuery {
    pub person_id: Option<String>,
    pub disclosure_level: Option<String>,
    pub limit: Option<usize>,
}

/// Request payload for promoting or downgrading a memory source's disclosure level.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct MemoryDisclosureUpsert {
    pub instance: String,
    pub kind: String,
    pub id: String,
    pub disclosure_level: DisclosureLevel,
    #[serde(default)]
    pub category: ProfileCategory,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn global_social_config_validation_bounds() {
        assert!(GlobalSocialConfig::default().validate().is_ok());

        for bad in [
            GlobalSocialConfig {
                group_to_private_window_ms: 59_999,
                ..Default::default()
            },
            GlobalSocialConfig {
                group_to_private_window_ms: 604_800_001,
                ..Default::default()
            },
            GlobalSocialConfig {
                max_group_to_private_items: 17,
                ..Default::default()
            },
            GlobalSocialConfig {
                max_private_context_items: 17,
                ..Default::default()
            },
            GlobalSocialConfig {
                max_shareable_profile_items: 13,
                ..Default::default()
            },
        ] {
            assert!(bad.validate().is_err());
        }
    }

    #[test]
    fn disclosure_and_category_roundtrip() {
        for lvl in [
            DisclosureLevel::PrivateStrict,
            DisclosureLevel::ShareableProfile,
            DisclosureLevel::PublicRoom,
        ] {
            assert_eq!(DisclosureLevel::parse(lvl.as_str()), Some(lvl));
        }
        for cat in [
            ProfileCategory::Nickname,
            ProfileCategory::Preference,
            ProfileCategory::Hobby,
            ProfileCategory::PublicTrait,
            ProfileCategory::General,
        ] {
            assert_eq!(ProfileCategory::parse(cat.as_str()), Some(cat));
        }
    }
}
