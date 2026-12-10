//! Structured memory atom types, lifecycle states, deterministic TTL, decay, and reinforcement formulas.
use serde::{Deserialize, Serialize};

const MS_PER_DAY: f64 = 86_400_000.0;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AtomType {
    Episodic,
    Planned,
    Factual,
    Relational,
    Preference,
    Summary,
    #[default]
    Unknown,
}

impl AtomType {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Episodic => "episodic",
            Self::Planned => "planned",
            Self::Factual => "factual",
            Self::Relational => "relational",
            Self::Preference => "preference",
            Self::Summary => "summary",
            Self::Unknown => "unknown",
        }
    }

    pub fn parse(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "episodic" => Self::Episodic,
            "planned" => Self::Planned,
            "factual" => Self::Factual,
            "relational" => Self::Relational,
            "preference" => Self::Preference,
            "summary" => Self::Summary,
            _ => Self::Unknown,
        }
    }

    pub fn base_ttl_days(&self) -> u32 {
        match self {
            Self::Episodic => 7,
            Self::Planned => 2,
            Self::Factual => 180,
            Self::Relational => 90,
            Self::Preference => 60,
            Self::Summary => 120,
            Self::Unknown => 30,
        }
    }

    pub fn default_decay_type(&self) -> DecayType {
        match self {
            Self::Planned => DecayType::Step,
            Self::Relational => DecayType::Linear,
            Self::Episodic | Self::Factual | Self::Preference | Self::Summary | Self::Unknown => {
                DecayType::Exponential
            }
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DecayType {
    #[default]
    Exponential,
    Linear,
    Step,
}

impl DecayType {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Exponential => "exponential",
            Self::Linear => "linear",
            Self::Step => "step",
        }
    }

    pub fn parse(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "linear" => Self::Linear,
            "step" => Self::Step,
            _ => Self::Exponential,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MemoryStatus {
    #[default]
    Active,
    Dormant,
    Archived,
    Expired,
    Superseded,
}

impl MemoryStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Dormant => "dormant",
            Self::Archived => "archived",
            Self::Expired => "expired",
            Self::Superseded => "superseded",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "active" => Some(Self::Active),
            "dormant" => Some(Self::Dormant),
            "archived" => Some(Self::Archived),
            "expired" => Some(Self::Expired),
            "superseded" => Some(Self::Superseded),
            _ => None,
        }
    }
}

/// Deterministically compute `(ttl_days, DecayType)` from atom type, importance (`0..=10000`),
/// reinforcement count, and optional event timestamp.
pub fn compute_ttl(
    atom_type: AtomType,
    importance_bp: u16,
    reinforcement_count: u32,
    event_at_ms: Option<i64>,
    now_ms: i64,
) -> (u32, DecayType) {
    let decay_type = atom_type.default_decay_type();
    if atom_type == AtomType::Planned {
        if let Some(event_ms) = event_at_ms {
            let delta_ms = event_ms.saturating_sub(now_ms).max(0) as f64;
            let days = (delta_ms / MS_PER_DAY).ceil().clamp(1.0, 365.0) as u32;
            return (days, DecayType::Step);
        }
        return (atom_type.base_ttl_days(), DecayType::Step);
    }

    let base = atom_type.base_ttl_days() as f32;
    let imp_norm = (importance_bp.min(10_000) as f32) / 10_000.0;
    let imp_factor = 0.5 + imp_norm; // 0.5x .. 1.5x
    let reinf_factor = 1.0 + 0.25 * (reinforcement_count.min(20) as f32); // +25% per recall, max 6x
    let ttl = (base * imp_factor * reinf_factor)
        .round()
        .clamp(1.0, 3650.0) as u32;
    (ttl, decay_type)
}

/// Compute the time-decay multiplier in `0.0..=1.0`.
/// Protected memories (`pinned == true` or `importance_bp >= protect_importance_bp`) never drop below `0.85`.
pub fn compute_decay_score(
    decay_type: DecayType,
    ttl_days: u32,
    days_since_access: f32,
    pinned: bool,
    importance_bp: u16,
    protect_importance_bp: u16,
) -> f32 {
    let days = if days_since_access.is_finite() {
        days_since_access.max(0.0)
    } else {
        0.0
    };
    let ttl = ttl_days.max(1) as f32;
    let raw = match decay_type {
        DecayType::Exponential => (-std::f32::consts::LN_2 * days / ttl).exp(),
        DecayType::Linear => (1.0 - days / ttl).clamp(0.0, 1.0),
        DecayType::Step => {
            if days <= ttl {
                1.0
            } else {
                0.0
            }
        }
    };
    let clamped = if raw.is_finite() {
        raw.clamp(0.0, 1.0)
    } else {
        0.0
    };
    if pinned || importance_bp >= protect_importance_bp {
        clamped.max(0.85)
    } else {
        clamped
    }
}

/// Compute updated `importance_bp` after `days_elapsed` days of daily importance decay.
/// Protected memories (`pinned` or `>= protect_importance_bp`) are exempt from decay,
/// and higher `reinforcement_count` slows down decay.
pub fn decay_importance_bp(
    importance_bp: u16,
    days_elapsed: f32,
    daily_decay_rate: f32,
    reinforcement_count: u32,
    pinned: bool,
    protect_importance_bp: u16,
) -> u16 {
    let cur = importance_bp.min(10_000);
    if pinned
        || cur >= protect_importance_bp
        || !days_elapsed.is_finite()
        || days_elapsed <= 0.0
        || !daily_decay_rate.is_finite()
        || daily_decay_rate <= 0.0
    {
        return cur;
    }
    let eff_rate =
        (daily_decay_rate / (1.0 + 0.35 * reinforcement_count.min(30) as f32)).clamp(0.0, 0.5);
    let factor = (1.0 - eff_rate).powf(days_elapsed);
    if !factor.is_finite() {
        return cur;
    }
    ((cur as f32) * factor).round().clamp(0.0, 10_000.0) as u16
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ttl_decay_and_protection_curves() {
        assert_eq!(
            compute_ttl(AtomType::Planned, 5000, 0, None, 0),
            (2, DecayType::Step)
        );
        assert_eq!(
            compute_ttl(AtomType::Episodic, 5000, 0, None, 0),
            (7, DecayType::Exponential)
        );
        let (reinf_ttl, _) = compute_ttl(AtomType::Episodic, 5000, 4, None, 0);
        assert!(reinf_ttl > 7);

        // Step drops to 0.0 after ttl_days.
        assert_eq!(
            compute_decay_score(DecayType::Step, 2, 1.5, false, 5000, 8000),
            1.0
        );
        assert_eq!(
            compute_decay_score(DecayType::Step, 2, 2.5, false, 5000, 8000),
            0.0
        );

        // Pinned / high importance floors at 0.85.
        assert!(compute_decay_score(DecayType::Exponential, 7, 365.0, true, 5000, 8000) >= 0.85);
        assert!(compute_decay_score(DecayType::Step, 2, 30.0, false, 8500, 8000) >= 0.85);

        // Daily importance decay slows with reinforcement and exempts pinned.
        let d_unreinf = decay_importance_bp(5000, 30.0, 0.02, 0, false, 8000);
        let d_reinf = decay_importance_bp(5000, 30.0, 0.02, 5, false, 8000);
        assert!(d_reinf > d_unreinf);
        assert_eq!(decay_importance_bp(5000, 30.0, 0.02, 0, true, 8000), 5000);
        assert_eq!(decay_importance_bp(8000, 30.0, 0.02, 0, false, 8000), 8000);
    }
}
