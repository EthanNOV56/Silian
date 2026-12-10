//! Persona-neutral protocol types and validation for group chat keyword direct pass-through
//! and deterministic probability light gating (`life-parity-and-group-gate` · v18).

use serde::{Deserialize, Serialize};

fn default_true() -> bool {
    true
}
fn default_min_message_chars() -> usize {
    4
}
fn default_prob_max_fatigue_milli() -> u32 {
    1_500
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct GroupGateConfig {
    pub enabled: bool,
    #[serde(default)]
    pub keywords: Vec<String>,
    #[serde(default = "default_true")]
    pub keyword_bypass_require_mention: bool,
    #[serde(default = "default_true")]
    pub keyword_respect_cooldown: bool,
    #[serde(default)]
    pub random_reply_prob_bp: u16,
    #[serde(default)]
    pub random_bypass_require_mention: bool,
    #[serde(default = "default_min_message_chars")]
    pub min_message_chars: usize,
    #[serde(default = "default_prob_max_fatigue_milli")]
    pub prob_max_fatigue_milli: u32,
}

impl Default for GroupGateConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            keywords: Vec::new(),
            keyword_bypass_require_mention: true,
            keyword_respect_cooldown: true,
            random_reply_prob_bp: 0,
            random_bypass_require_mention: false,
            min_message_chars: default_min_message_chars(),
            prob_max_fatigue_milli: default_prob_max_fatigue_milli(),
        }
    }
}

fn validate_keywords(keywords: &[String]) -> Result<(), String> {
    if keywords.len() > 64 {
        return Err("group_gate.keywords exceeds 64 entries".into());
    }
    for kw in keywords {
        let trimmed = kw.trim();
        let chars = trimmed.chars().count();
        if chars == 0 || chars > 32 || trimmed.chars().any(|c| c.is_control()) {
            return Err(format!(
                "group_gate.keywords entry must be 1..=32 printable chars: {kw:?}"
            ));
        }
    }
    Ok(())
}

impl GroupGateConfig {
    pub fn validate(&self) -> Result<(), String> {
        validate_keywords(&self.keywords)?;
        if self.random_reply_prob_bp > 10_000 {
            return Err("group_gate.random_reply_prob_bp must be in 0..=10000".into());
        }
        if !(1..=64).contains(&self.min_message_chars) {
            return Err("group_gate.min_message_chars must be in 1..=64".into());
        }
        if self.prob_max_fatigue_milli > 10_000 {
            return Err("group_gate.prob_max_fatigue_milli must be in 0..=10000".into());
        }
        Ok(())
    }

    pub fn effective_for(&self, ov: Option<&GroupGateOverride>) -> Self {
        let mut eff = self.clone();
        if let Some(o) = ov {
            if let Some(v) = o.enabled {
                eff.enabled = v;
            }
            if let Some(v) = &o.keywords {
                eff.keywords = v.clone();
            }
            if let Some(v) = o.keyword_bypass_require_mention {
                eff.keyword_bypass_require_mention = v;
            }
            if let Some(v) = o.keyword_respect_cooldown {
                eff.keyword_respect_cooldown = v;
            }
            if let Some(v) = o.random_reply_prob_bp {
                eff.random_reply_prob_bp = v;
            }
            if let Some(v) = o.random_bypass_require_mention {
                eff.random_bypass_require_mention = v;
            }
            if let Some(v) = o.min_message_chars {
                eff.min_message_chars = v;
            }
            if let Some(v) = o.prob_max_fatigue_milli {
                eff.prob_max_fatigue_milli = v;
            }
        }
        eff
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct GroupGateOverride {
    pub enabled: Option<bool>,
    pub keywords: Option<Vec<String>>,
    pub keyword_bypass_require_mention: Option<bool>,
    pub keyword_respect_cooldown: Option<bool>,
    pub random_reply_prob_bp: Option<u16>,
    pub random_bypass_require_mention: Option<bool>,
    pub min_message_chars: Option<usize>,
    pub prob_max_fatigue_milli: Option<u32>,
}

impl GroupGateOverride {
    pub fn validate(&self) -> Result<(), String> {
        if let Some(kws) = &self.keywords {
            validate_keywords(kws)?;
        }
        if let Some(p) = self.random_reply_prob_bp
            && p > 10_000
        {
            return Err("group_gate override random_reply_prob_bp must be in 0..=10000".into());
        }
        if let Some(m) = self.min_message_chars
            && !(1..=64).contains(&m)
        {
            return Err("group_gate override min_message_chars must be in 1..=64".into());
        }
        if let Some(f) = self.prob_max_fatigue_milli
            && f > 10_000
        {
            return Err("group_gate override prob_max_fatigue_milli must be in 0..=10000".into());
        }
        Ok(())
    }
}
