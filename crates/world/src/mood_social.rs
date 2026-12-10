//! Persistent global mood with physiological linkage & 4h half-life decay,
//! 6-level ordered social tone ranges (`[floor, ceiling]`, group hard-capped at `Warm`),
//! independent self-protection gate (treating Owner identically), 48h `tension` natural decay,
//! `caution_habit` recovery, and `PolicyDecision` behavioral gating (`v20` · Milestone 2 Pillar 1).

use crate::{
    MoodState, PersonaProfile, Presence, RelationshipTier, SleepPhase, SocialBaseline,
    SocialObservation, SocialState, WorldLifeState,
};
use serde::{Deserialize, Serialize};

pub const MOOD_HALF_LIFE_HOURS: f64 = 4.0;
pub const TENSION_HALF_LIFE_HOURS: f64 = 48.0;
pub const PROTECTION_STRIKE_HALF_LIFE_HOURS: f64 = 24.0;

pub const BASE_VALENCE_BP: i32 = 1500;
pub const BASE_AROUSAL_BP: i32 = 4500;
pub const BASE_STRESS_CARRY_BP: i32 = 1000;

const HOUR_MS_F64: f64 = 3_600_000.0;
const SEVEN_DAYS_MS: i64 = 7 * 24 * 3_600_000;
const FOURTEEN_DAYS_MS: i64 = 14 * 24 * 3_600_000;

pub const PRIORITY_BOUNDARY_DIRECTIVE: &str = "<priority>自我保护边界高于一切亲和或讨好设定：保持冷峻、简短、克制，明确拒绝越界要求，绝不道歉示弱。</priority>";

// ---------- Persistent Global Mood ----------

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PersistentMoodState {
    pub valence_bp: i32,
    pub arousal_bp: i32,
    pub stress_carry_bp: i32,
    pub last_event_tag: String,
    pub updated_at_ms: i64,
}

impl Default for PersistentMoodState {
    fn default() -> Self {
        Self {
            valence_bp: BASE_VALENCE_BP,
            arousal_bp: BASE_AROUSAL_BP,
            stress_carry_bp: BASE_STRESS_CARRY_BP,
            last_event_tag: "init".to_owned(),
            updated_at_ms: 0,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MoodImpulse {
    Conflict,
    BoundaryStrike,
    WarmRepair,
    PositiveChat,
    MealSatisfied,
    SleepRefreshed,
}

impl MoodImpulse {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Conflict => "conflict",
            Self::BoundaryStrike => "boundary_strike",
            Self::WarmRepair => "warm_repair",
            Self::PositiveChat => "positive_chat",
            Self::MealSatisfied => "meal_satisfied",
            Self::SleepRefreshed => "sleep_refreshed",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MoodPhysiologyInput {
    pub presence: Presence,
    pub sleep_phase: SleepPhase,
    pub energy_bp: u16,
    pub social_battery_bp: u16,
    pub stress_bp: u16,
    pub hunger_bp: u16,
    pub recent_interrupted: bool,
    pub recent_completed: bool,
}

impl MoodPhysiologyInput {
    pub fn from_world_life(
        wl: &WorldLifeState,
        recent_interrupted: bool,
        recent_completed: bool,
    ) -> Self {
        Self {
            presence: wl.presence,
            sleep_phase: wl.sleep.phase,
            energy_bp: wl.energy_bp,
            social_battery_bp: wl.social_battery_bp,
            stress_bp: wl.stress_bp,
            hunger_bp: wl.hunger_bp,
            recent_interrupted,
            recent_completed,
        }
    }

    pub fn neutral(presence: Presence, recent_interrupted: bool, recent_completed: bool) -> Self {
        Self {
            presence,
            sleep_phase: if presence == Presence::Sleeping {
                SleepPhase::Sleeping
            } else {
                SleepPhase::Awake
            },
            energy_bp: 7500,
            social_battery_bp: 7000,
            stress_bp: 2000,
            hunger_bp: 2000,
            recent_interrupted,
            recent_completed,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MoodEquilibrium {
    pub valence_bp: i32,
    pub arousal_bp: i32,
    pub stress_carry_bp: i32,
}

impl Default for MoodEquilibrium {
    fn default() -> Self {
        Self {
            valence_bp: BASE_VALENCE_BP,
            arousal_bp: BASE_AROUSAL_BP,
            stress_carry_bp: BASE_STRESS_CARRY_BP,
        }
    }
}

/// Compute the deterministic mood equilibrium target from current physiological signals.
pub fn physiology_equilibrium(phys: &MoodPhysiologyInput) -> MoodEquilibrium {
    let mut target_valence = BASE_VALENCE_BP;
    let mut target_arousal = BASE_AROUSAL_BP;
    let mut target_stress = BASE_STRESS_CARRY_BP;

    let energy = i32::from(phys.energy_bp);
    if energy < 4000 {
        let deficit = 4000 - energy;
        target_arousal -= (deficit * 7) / 10;
        target_valence -= deficit / 2;
    }

    if phys.sleep_phase.is_sleeping_like()
        || matches!(
            phys.sleep_phase,
            SleepPhase::Drowsy | SleepPhase::Insomnia | SleepPhase::MidnightWake
        )
        || phys.presence == Presence::Sleeping
    {
        target_arousal = target_arousal.min(1800);
    }

    let hunger = i32::from(phys.hunger_bp);
    if hunger >= 6500 {
        let excess = hunger - 6500;
        target_valence -= (excess * 6) / 10;
        target_stress += excess / 2;
    }

    let social_bat = i32::from(phys.social_battery_bp);
    if social_bat < 3500 {
        let deficit = 3500 - social_bat;
        target_arousal -= deficit / 2;
        target_stress += (deficit * 6) / 10;
    }

    let stress = i32::from(phys.stress_bp);
    if stress > 4000 {
        target_stress = target_stress.max(stress);
        target_valence -= (stress - 4000) / 2;
    }

    MoodEquilibrium {
        valence_bp: target_valence.clamp(-10_000, 10_000),
        arousal_bp: target_arousal.clamp(0, 10_000),
        stress_carry_bp: target_stress.clamp(0, 10_000),
    }
}

fn decay_toward(current: i32, target: i32, factor: f64) -> i32 {
    (f64::from(target) + f64::from(current - target) * factor).round() as i32
}

/// Smoothly decay persistent mood toward the current physiological equilibrium with a 4h half-life.
pub fn decay_mood(
    state: &PersistentMoodState,
    eq: &MoodEquilibrium,
    now_ms: i64,
) -> PersistentMoodState {
    if now_ms <= state.updated_at_ms {
        return PersistentMoodState {
            valence_bp: state.valence_bp.clamp(-10_000, 10_000),
            arousal_bp: state.arousal_bp.clamp(0, 10_000),
            stress_carry_bp: state.stress_carry_bp.clamp(0, 10_000),
            last_event_tag: state.last_event_tag.clone(),
            updated_at_ms: state.updated_at_ms,
        };
    }
    let delta_hours = (now_ms.saturating_sub(state.updated_at_ms)) as f64 / HOUR_MS_F64;
    let k = 0.5_f64.powf(delta_hours / MOOD_HALF_LIFE_HOURS);
    PersistentMoodState {
        valence_bp: decay_toward(state.valence_bp, eq.valence_bp, k).clamp(-10_000, 10_000),
        arousal_bp: decay_toward(state.arousal_bp, eq.arousal_bp, k).clamp(0, 10_000),
        stress_carry_bp: decay_toward(state.stress_carry_bp, eq.stress_carry_bp, k)
            .clamp(0, 10_000),
        last_event_tag: state.last_event_tag.clone(),
        updated_at_ms: now_ms,
    }
}

/// Decay persistent mood up to `now_ms`, then apply an event impulse and clamp to valid ranges.
pub fn apply_mood_impulse(
    state: &PersistentMoodState,
    eq: &MoodEquilibrium,
    impulse: MoodImpulse,
    now_ms: i64,
) -> PersistentMoodState {
    let mut next = decay_mood(state, eq, now_ms);
    match impulse {
        MoodImpulse::Conflict | MoodImpulse::BoundaryStrike => {
            next.valence_bp = next.valence_bp.saturating_sub(2600).clamp(-10_000, 10_000);
            next.stress_carry_bp = next.stress_carry_bp.saturating_add(2800).clamp(0, 10_000);
            next.arousal_bp = next.arousal_bp.saturating_add(1200).clamp(0, 10_000);
        }
        MoodImpulse::WarmRepair | MoodImpulse::PositiveChat => {
            next.valence_bp = next.valence_bp.saturating_add(1200).clamp(-10_000, 10_000);
            next.stress_carry_bp = next.stress_carry_bp.saturating_sub(1000).clamp(0, 10_000);
        }
        MoodImpulse::MealSatisfied => {
            next.valence_bp = next.valence_bp.saturating_add(900).clamp(-10_000, 10_000);
            next.stress_carry_bp = next.stress_carry_bp.saturating_sub(700).clamp(0, 10_000);
        }
        MoodImpulse::SleepRefreshed => {
            next.valence_bp = next.valence_bp.saturating_add(800).clamp(-10_000, 10_000);
            next.stress_carry_bp = next.stress_carry_bp.saturating_sub(1500).clamp(0, 10_000);
            next.arousal_bp = next.arousal_bp.saturating_add(1000).clamp(0, 10_000);
        }
    }
    next.last_event_tag = impulse.as_str().to_owned();
    next.updated_at_ms = now_ms;
    next
}

// ---------- Ordered Social Tone, Protection Gate & PolicyDecision ----------

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToneLevel {
    Cold = 0,
    Careful = 1,
    Calm = 2,
    Friendly = 3,
    Warm = 4,
    Intimate = 5,
}

impl ToneLevel {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Cold => "cold",
            Self::Careful => "careful",
            Self::Calm => "calm",
            Self::Friendly => "friendly",
            Self::Warm => "warm",
            Self::Intimate => "intimate",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "cold" => Some(Self::Cold),
            "careful" => Some(Self::Careful),
            "calm" => Some(Self::Calm),
            "friendly" => Some(Self::Friendly),
            "warm" => Some(Self::Warm),
            "intimate" => Some(Self::Intimate),
            _ => None,
        }
    }

    fn rank(self) -> i8 {
        match self {
            Self::Cold => 0,
            Self::Careful => 1,
            Self::Calm => 2,
            Self::Friendly => 3,
            Self::Warm => 4,
            Self::Intimate => 5,
        }
    }

    fn from_rank(r: i8) -> Self {
        match r.clamp(0, 5) {
            0 => Self::Cold,
            1 => Self::Careful,
            2 => Self::Calm,
            3 => Self::Friendly,
            4 => Self::Warm,
            _ => Self::Intimate,
        }
    }

    pub fn nudge(self, delta: i8) -> Self {
        Self::from_rank(self.rank().saturating_add(delta))
    }

    pub fn clamp_range(self, range: ToneRange) -> Self {
        if self < range.floor {
            range.floor
        } else if self > range.ceiling {
            range.ceiling
        } else {
            self
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToneRange {
    pub floor: ToneLevel,
    pub ceiling: ToneLevel,
}

/// Lookup `[floor, ceiling]` tone bounds for a relationship tier and audience kind.
/// Group chat is hard-capped at `ToneLevel::Warm`.
pub fn tone_range_for(tier: RelationshipTier, audience_kind: &str) -> ToneRange {
    let (floor, mut ceiling) = match tier {
        RelationshipTier::Guarded => (ToneLevel::Cold, ToneLevel::Careful),
        RelationshipTier::Stranger => (ToneLevel::Careful, ToneLevel::Calm),
        RelationshipTier::Acquaintance => (ToneLevel::Careful, ToneLevel::Friendly),
        RelationshipTier::Close => (ToneLevel::Calm, ToneLevel::Intimate),
    };
    if audience_kind == "group" {
        ceiling = ceiling.min(ToneLevel::Warm);
    }
    ToneRange { floor, ceiling }
}

#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum ProtectionGateLevel {
    #[default]
    None = 0,
    Warning = 1,
    Firm = 2,
    Disengage = 3,
    Block = 4,
}

impl ProtectionGateLevel {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Warning => "warning",
            Self::Firm => "firm",
            Self::Disengage => "disengage",
            Self::Block => "block",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "none" => Some(Self::None),
            "warning" => Some(Self::Warning),
            "firm" => Some(Self::Firm),
            "disengage" => Some(Self::Disengage),
            "block" => Some(Self::Block),
            _ => None,
        }
    }

    pub fn from_strike_points(points: i32) -> Self {
        match points {
            ..=0 => Self::None,
            1 => Self::Warning,
            2 => Self::Firm,
            3 => Self::Disengage,
            _ => Self::Block,
        }
    }

    pub fn is_active(self) -> bool {
        self >= Self::Warning
    }

    pub fn blocks_inbound(self) -> bool {
        matches!(self, Self::Block)
    }
}

/// Decay automatic protection strike points with a 24h half-life (`admin` locked gates do not decay).
pub fn decay_strike_points(strike_points: i32, escalated_at_ms: i64, now_ms: i64) -> i32 {
    if strike_points <= 0 || now_ms <= escalated_at_ms || escalated_at_ms <= 0 {
        return strike_points.max(0);
    }
    let delta_hours = (now_ms.saturating_sub(escalated_at_ms)) as f64 / HOUR_MS_F64;
    let factor = 0.5_f64.powf(delta_hours / PROTECTION_STRIKE_HALF_LIFE_HOURS);
    (f64::from(strike_points) * factor).round().max(0.0) as i32
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PolicyDecision {
    pub effective_tone: ToneLevel,
    pub tone_floor: ToneLevel,
    pub tone_ceiling: ToneLevel,
    pub protection_gate: ProtectionGateLevel,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub priority_boundary_directive: Option<String>,
    pub voluntary_reply: bool,
    pub followup_limit: u8,
    pub proactive_limit: u8,
}

/// Compute unified `PolicyDecision` from relationship tier, audience kind, decayed global mood,
/// and independent self-protection gate.
pub fn evaluate_policy_decision(
    tier: RelationshipTier,
    audience_kind: &str,
    decayed_mood: &PersistentMoodState,
    protection_gate: ProtectionGateLevel,
) -> PolicyDecision {
    let range = tone_range_for(tier, audience_kind);
    if protection_gate >= ProtectionGateLevel::Warning {
        return PolicyDecision {
            effective_tone: ToneLevel::Cold,
            tone_floor: range.floor,
            tone_ceiling: range.ceiling,
            protection_gate,
            priority_boundary_directive: Some(PRIORITY_BOUNDARY_DIRECTIVE.to_owned()),
            voluntary_reply: false,
            followup_limit: 0,
            proactive_limit: 0,
        };
    }

    let base_tone = match (tier, audience_kind == "group") {
        (RelationshipTier::Guarded, _) => ToneLevel::Careful,
        (RelationshipTier::Stranger, _) => ToneLevel::Calm,
        (RelationshipTier::Acquaintance, _) => ToneLevel::Calm,
        (RelationshipTier::Close, true) => ToneLevel::Friendly,
        (RelationshipTier::Close, false) => ToneLevel::Warm,
    };

    let mood_nudge: i8 = if decayed_mood.valence_bp >= 3500 && decayed_mood.stress_carry_bp < 3500 {
        1
    } else if decayed_mood.valence_bp <= -2000 || decayed_mood.stress_carry_bp >= 6500 {
        -1
    } else {
        0
    };
    let effective_tone = base_tone.nudge(mood_nudge).clamp_range(range);

    let (voluntary_reply, followup_limit, proactive_limit) = match tier {
        RelationshipTier::Close => (true, 3, 3),
        RelationshipTier::Acquaintance => (true, 1, 1),
        RelationshipTier::Stranger | RelationshipTier::Guarded => (false, 0, 0),
    };

    PolicyDecision {
        effective_tone,
        tone_floor: range.floor,
        tone_ceiling: range.ceiling,
        protection_gate,
        priority_boundary_directive: None,
        voluntary_reply,
        followup_limit,
        proactive_limit,
    }
}

fn non_empty_trimmed(opt: &Option<String>) -> Option<String> {
    opt.as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

/// Project discrete `MoodState` and natural Chinese `mood_guidance` AFTER `WorldLifeState` enrichment,
/// combining decayed persistent mood, real physiological state, social state, and policy decision.
pub fn project_mood_and_guidance(
    decayed_mood: &PersistentMoodState,
    physiology: Option<&MoodPhysiologyInput>,
    social_state: &SocialState,
    policy: &PolicyDecision,
    profile: &PersonaProfile,
) -> (MoodState, String) {
    let sleep_or_tired = physiology.is_some_and(|p| {
        p.presence == Presence::Sleeping
            || p.sleep_phase.is_sleeping_like()
            || matches!(
                p.sleep_phase,
                SleepPhase::Drowsy | SleepPhase::Insomnia | SleepPhase::MidnightWake
            )
            || p.energy_bp <= 3000
            || p.recent_interrupted
    });
    let low_social_battery = physiology.is_some_and(|p| p.social_battery_bp <= 2500);
    let high_hunger = physiology.is_some_and(|p| p.hunger_bp >= 7000);
    let high_phys_stress = physiology.is_some_and(|p| p.stress_bp >= 6500);

    let mood = if policy.protection_gate >= ProtectionGateLevel::Warning
        || social_state.tension >= 3000
        || social_state.caution_habit
        || decayed_mood.stress_carry_bp >= 6000
        || decayed_mood.valence_bp <= -2500
    {
        MoodState::CautiousCare
    } else if sleep_or_tired || decayed_mood.arousal_bp <= 2200 {
        MoodState::FocusedInterrupted
    } else if physiology.is_some_and(|p| p.recent_completed)
        || (decayed_mood.valence_bp >= 1900
            && decayed_mood.arousal_bp >= 4500
            && decayed_mood.stress_carry_bp <= 3000
            && !high_hunger
            && !low_social_battery
            && !high_phys_stress)
    {
        MoodState::Energetic
    } else {
        MoodState::CalmSteady
    };

    let mut guidance = match mood {
        MoodState::FocusedInterrupted => {
            non_empty_trimmed(&profile.mood_styles.focused_interrupted)
                .unwrap_or_else(|| "当前处于专注被打断或低精力困倦状态，回答保持简短清晰。".into())
        }
        MoodState::Energetic => non_empty_trimmed(&profile.mood_styles.energetic)
            .unwrap_or_else(|| "当前状态活跃清晰，可自然流畅回应。".into()),
        MoodState::CalmSteady => non_empty_trimmed(&profile.mood_styles.calm_steady)
            .unwrap_or_else(|| "当前处于平稳空闲状态，保持自然平和的交流节奏。".into()),
        MoodState::CautiousCare => non_empty_trimmed(&profile.mood_styles.cautious_care)
            .unwrap_or_else(|| "当前关系偏紧张、刚经历冲突或触发边界，措辞保持审慎克制。".into()),
    };

    let mut cues: Vec<&'static str> = Vec::new();
    if sleep_or_tired {
        cues.push("眼下精力偏低或有些困倦，语气简短省力");
    }
    if high_hunger {
        cues.push("现在有点饿，注意力略微分散");
    }
    if low_social_battery {
        cues.push("社交电量偏低，说话更精炼克制");
    }
    if decayed_mood.stress_carry_bp >= 5000 || decayed_mood.valence_bp <= -2000 {
        cues.push("心里还留着些紧绷或余怒，措辞偏冷淡收着点");
    } else if decayed_mood.valence_bp >= 3500
        && decayed_mood.stress_carry_bp <= 2500
        && !sleep_or_tired
    {
        cues.push("整体心情轻快放松，语气自然舒展");
    }
    if !cues.is_empty() {
        guidance.push(' ');
        guidance.push_str(&cues.join("；"));
        guidance.push('。');
    }

    (mood, guidance)
}

// ---------- 48h Tension Natural Decay & Caution Habit Recovery ----------

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TimedSocialObservation {
    pub obs: SocialObservation,
    pub occurred_at: i64,
}

/// Decay `tension` over `[from_ms, to_ms]` with a deterministic 48-hour half-life.
pub fn decay_tension(tension: i32, from_ms: i64, to_ms: i64) -> i32 {
    let clamped = tension.clamp(0, 10_000);
    if clamped == 0 || to_ms <= from_ms || from_ms <= 0 {
        return clamped;
    }
    let delta_hours = (to_ms.saturating_sub(from_ms)) as f64 / HOUR_MS_F64;
    let factor = 0.5_f64.powf(delta_hours / TENSION_HALF_LIFE_HOURS);
    (f64::from(clamped) * factor).round().clamp(0.0, 10_000.0) as i32
}

/// Decay stored `SocialState.tension` from `last_observation_at` to `now_ms`.
pub fn decay_social_state(
    state: &SocialState,
    last_observation_at: Option<i64>,
    now_ms: i64,
) -> SocialState {
    let mut out = *state;
    if let Some(last_at) = last_observation_at {
        out.tension = decay_tension(out.tension, last_at, now_ms);
    }
    out
}

/// Deterministically project a relationship state from a baseline + ordered timed observations
/// up to `now_ms`, applying 48h half-life `tension` decay and `caution_habit` recovery.
pub fn project_social_at(
    baseline: &SocialBaseline,
    observations: &[TimedSocialObservation],
    now_ms: i64,
) -> SocialState {
    let mut fam = baseline.familiarity.clamp(0, 10_000);
    let mut trust = baseline.trust.clamp(0, 10_000);
    let mut warmth = baseline.warmth.clamp(0, 10_000);
    let mut tension = baseline.tension.clamp(0, 10_000);

    let mut prev_ts: Option<i64> = None;
    let mut recent_14d_conflicts = 0u32;
    let mut total_conflicts = 0u32;
    let mut last_conflict_at: Option<i64> = None;
    let mut positives_since_last_conflict = 0u32;
    let mut caution_habit = false;

    for item in observations {
        let obs = &item.obs;
        if obs.retracted {
            continue;
        }
        if let Some(prev) = prev_ts
            && item.occurred_at > prev
        {
            tension = decay_tension(tension, prev, item.occurred_at);
        }

        let intensity = obs.intensity.clamp(0, 10_000);
        let valence = obs.valence.clamp(-10_000, 10_000);
        let scale = (intensity / 10).max(50);

        match obs.kind.as_str() {
            "interaction" | "disclosure" | "anniversary" => {
                fam = (fam + scale / 2).clamp(0, 10_000);
                if valence >= 0 {
                    warmth = (warmth + scale / 2).clamp(0, 10_000);
                    trust = (trust + scale / 3).clamp(0, 10_000);
                    if last_conflict_at.is_some() {
                        positives_since_last_conflict =
                            positives_since_last_conflict.saturating_add(1);
                    }
                } else {
                    tension = (tension + scale / 2).clamp(0, 10_000);
                }
            }
            "promise" => {
                fam = (fam + scale / 3).clamp(0, 10_000);
                trust = (trust + (valence * scale) / 10_000).clamp(0, 10_000);
                if valence > 0 && last_conflict_at.is_some() {
                    positives_since_last_conflict = positives_since_last_conflict.saturating_add(1);
                }
            }
            "conflict" | "boundary" => {
                total_conflicts = total_conflicts.saturating_add(1);
                if now_ms <= 0 || item.occurred_at >= now_ms.saturating_sub(FOURTEEN_DAYS_MS) {
                    recent_14d_conflicts = recent_14d_conflicts.saturating_add(1);
                }
                last_conflict_at = Some(item.occurred_at);
                positives_since_last_conflict = 0;
                fam = (fam + scale / 4).clamp(0, 10_000);
                trust = (trust - scale).clamp(0, 10_000);
                tension = (tension + scale).clamp(0, 10_000);
            }
            "repair" | "correction" => {
                trust = (trust + scale).clamp(0, 10_000);
                tension = (tension - scale).clamp(0, 10_000);
                warmth = (warmth + scale / 3).clamp(0, 10_000);
                if last_conflict_at.is_some() {
                    positives_since_last_conflict = positives_since_last_conflict.saturating_add(1);
                }
            }
            _ => {
                fam = (fam + scale / 4).clamp(0, 10_000);
            }
        }

        if total_conflicts >= 2 || tension >= 4500 {
            caution_habit = true;
        }
        if item.occurred_at > 0 {
            prev_ts = Some(prev_ts.map_or(item.occurred_at, |p| p.max(item.occurred_at)));
        }
    }

    if let Some(prev) = prev_ts
        && now_ms > prev
    {
        tension = decay_tension(tension, prev, now_ms);
    }

    if recent_14d_conflicts >= 2 || tension >= 4500 {
        caution_habit = true;
    }

    if caution_habit {
        let no_recent_7d_conflict = match last_conflict_at {
            None => true,
            Some(ts) => ts > 0 && now_ms > ts && now_ms.saturating_sub(ts) >= SEVEN_DAYS_MS,
        };
        if tension < 1500 && no_recent_7d_conflict && positives_since_last_conflict >= 2 {
            caution_habit = false;
        }
    }

    SocialState {
        familiarity: fam,
        trust,
        warmth,
        tension,
        caution_habit,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{BoundaryStyleMap, MoodStyleMap, RelationshipStyleMap};

    const HOUR: i64 = 3_600_000;
    const DAY: i64 = 24 * HOUR;
    const T0: i64 = 1_795_000_000_000;

    fn sample_profile() -> PersonaProfile {
        PersonaProfile {
            persona_id: "test".into(),
            display_name: "Tester".into(),
            aliases: vec!["Tester".into()],
            origin_version: 2,
            world_kind: "silicon_if".into(),
            worldline: String::new(),
            continuity: String::new(),
            silicon_nature: String::new(),
            core_traits: Vec::new(),
            speech_rules: Vec::new(),
            expression: None,
            mood_styles: MoodStyleMap::default(),
            relationship_styles: RelationshipStyleMap::default(),
            boundary_styles: BoundaryStyleMap::default(),
            origin_memories: Vec::new(),
            negative_canon: Vec::new(),
            daily_texture: Vec::new(),
            voice_cues: Vec::new(),
        }
    }

    #[test]
    fn mood_4h_half_life_decay_and_impulses() {
        let phys = MoodPhysiologyInput::neutral(Presence::Idle, false, false);
        let eq = physiology_equilibrium(&phys);
        assert_eq!(eq.valence_bp, 1500);
        assert_eq!(eq.arousal_bp, 4500);
        assert_eq!(eq.stress_carry_bp, 1000);

        let init = PersistentMoodState {
            updated_at_ms: T0,
            ..Default::default()
        };
        let after_conflict = apply_mood_impulse(&init, &eq, MoodImpulse::Conflict, T0);
        assert_eq!(after_conflict.valence_bp, 1500 - 2600);
        assert_eq!(after_conflict.stress_carry_bp, 1000 + 2800);
        assert_eq!(after_conflict.arousal_bp, 4500 + 1200);

        // After exactly 4 hours of silence, each dimension moves halfway back to equilibrium.
        let after_4h = decay_mood(&after_conflict, &eq, T0 + 4 * HOUR);
        assert_eq!(after_4h.valence_bp, 1500 - 1300);
        assert_eq!(after_4h.stress_carry_bp, 1000 + 1400);
        assert_eq!(after_4h.arousal_bp, 4500 + 600);

        // MealSatisfied and SleepRefreshed lift valence & drop stress.
        let after_meal =
            apply_mood_impulse(&after_4h, &eq, MoodImpulse::MealSatisfied, T0 + 4 * HOUR);
        assert!(after_meal.valence_bp > after_4h.valence_bp);
        assert!(after_meal.stress_carry_bp < after_4h.stress_carry_bp);
    }

    #[test]
    fn physiology_fatigue_hunger_and_low_social_battery_drive_equilibrium_and_guidance() {
        let tired = MoodPhysiologyInput {
            presence: Presence::Idle,
            sleep_phase: SleepPhase::Drowsy,
            energy_bp: 2000,
            social_battery_bp: 2000,
            stress_bp: 7000,
            hunger_bp: 8000,
            recent_interrupted: false,
            recent_completed: false,
        };
        let eq = physiology_equilibrium(&tired);
        assert!(eq.arousal_bp <= 1800);
        assert!(eq.valence_bp < 0);
        assert!(eq.stress_carry_bp >= 7000);

        let decayed = PersistentMoodState {
            valence_bp: eq.valence_bp,
            arousal_bp: eq.arousal_bp,
            stress_carry_bp: eq.stress_carry_bp,
            last_event_tag: "init".into(),
            updated_at_ms: T0,
        };
        let social = SocialState {
            familiarity: 5000,
            trust: 6000,
            warmth: 5000,
            tension: 0,
            caution_habit: false,
        };
        let policy = evaluate_policy_decision(
            RelationshipTier::Close,
            "private",
            &decayed,
            ProtectionGateLevel::None,
        );
        let (mood, guidance) =
            project_mood_and_guidance(&decayed, Some(&tired), &social, &policy, &sample_profile());
        assert_eq!(mood, MoodState::CautiousCare);
        assert!(guidance.contains("困倦"));
        assert!(guidance.contains("饿"));
        assert!(guidance.contains("社交电量偏低"));
    }

    #[test]
    fn tone_ranges_group_hard_cap_and_protection_gate_override() {
        let happy_mood = PersistentMoodState {
            valence_bp: 6000,
            arousal_bp: 6000,
            stress_carry_bp: 500,
            last_event_tag: "warm_repair".into(),
            updated_at_ms: T0,
        };
        // Close in private reaches Intimate; in group is hard-capped at Warm!
        let close_priv = evaluate_policy_decision(
            RelationshipTier::Close,
            "private",
            &happy_mood,
            ProtectionGateLevel::None,
        );
        assert_eq!(close_priv.effective_tone, ToneLevel::Intimate);
        assert_eq!(close_priv.tone_floor, ToneLevel::Calm);
        assert_eq!(close_priv.tone_ceiling, ToneLevel::Intimate);
        assert!(close_priv.voluntary_reply);
        assert_eq!(close_priv.followup_limit, 3);
        assert_eq!(close_priv.proactive_limit, 3);

        let close_grp = evaluate_policy_decision(
            RelationshipTier::Close,
            "group",
            &happy_mood,
            ProtectionGateLevel::None,
        );
        assert_eq!(close_grp.effective_tone, ToneLevel::Warm);
        assert_eq!(close_grp.tone_ceiling, ToneLevel::Warm);

        // Stranger stays inside [Careful, Calm], voluntary/proactive disabled.
        let stranger = evaluate_policy_decision(
            RelationshipTier::Stranger,
            "private",
            &happy_mood,
            ProtectionGateLevel::None,
        );
        assert_eq!(stranger.effective_tone, ToneLevel::Calm);
        assert!(!stranger.voluntary_reply);
        assert_eq!(stranger.followup_limit, 0);
        assert_eq!(stranger.proactive_limit, 0);

        // Protection gate >= Warning forces Cold + <priority> directive + zero voluntary/proactive even for Close!
        let protected = evaluate_policy_decision(
            RelationshipTier::Close,
            "private",
            &happy_mood,
            ProtectionGateLevel::Warning,
        );
        assert_eq!(protected.effective_tone, ToneLevel::Cold);
        assert!(
            protected
                .priority_boundary_directive
                .as_deref()
                .is_some_and(|d| d.contains("<priority>"))
        );
        assert!(!protected.voluntary_reply);
        assert_eq!(protected.followup_limit, 0);
        assert_eq!(protected.proactive_limit, 0);
    }

    #[test]
    fn tension_48h_decay_and_caution_habit_recovery() {
        let base = SocialBaseline {
            familiarity: 3000,
            trust: 5000,
            warmth: 4000,
            tension: 0,
        };
        let obs = vec![
            TimedSocialObservation {
                obs: SocialObservation {
                    kind: "conflict".into(),
                    valence: -600,
                    intensity: 8000,
                    retracted: false,
                },
                occurred_at: T0,
            },
            TimedSocialObservation {
                obs: SocialObservation {
                    kind: "conflict".into(),
                    valence: -600,
                    intensity: 8000,
                    retracted: false,
                },
                occurred_at: T0 + HOUR,
            },
            TimedSocialObservation {
                obs: SocialObservation {
                    kind: "repair".into(),
                    valence: 450,
                    intensity: 4500,
                    retracted: false,
                },
                occurred_at: T0 + 2 * DAY,
            },
            TimedSocialObservation {
                obs: SocialObservation {
                    kind: "interaction".into(),
                    valence: 450,
                    intensity: 4500,
                    retracted: false,
                },
                occurred_at: T0 + 8 * DAY,
            },
        ];

        // At T0 + 2h: high tension & caution_habit active.
        let early = project_social_at(&base, &obs[..2], T0 + 2 * HOUR);
        assert!(early.caution_habit);
        assert!(early.tension > 1000);

        // At T0 + 48h after last conflict (no repairs yet): tension halved vs T0 + 1h.
        let at_1h = project_social_at(&base, &obs[..2], T0 + HOUR);
        let at_49h = project_social_at(&base, &obs[..2], T0 + HOUR + 48 * HOUR);
        assert!((at_49h.tension - at_1h.tension / 2).abs() <= 2);
        assert!(at_49h.caution_habit);

        // At T0 + 9d (>7d since last conflict, tension < 1500, >=2 positive/repair since conflict):
        // caution_habit automatically recovers to false!
        let recovered = project_social_at(&base, &obs, T0 + 9 * DAY);
        assert!(recovered.tension < 1500);
        assert!(!recovered.caution_habit);
    }
}
