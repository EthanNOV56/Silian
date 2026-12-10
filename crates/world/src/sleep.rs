//! Deterministic two-process physiological sleep model (sleep pressure + circadian rhythm)
//! supporting staying up late (`StayingUp`), insomnia (`Insomnia`), deep sleep (`Sleeping`),
//! midnight brief wakes (`MidnightWake`), waking buffer (`WakingUp`), and afternoon naps (`Nap`).

use crate::{local_day, local_hour};
use serde::{Deserialize, Serialize};

const HOUR_MS: i64 = 3_600_000;
const MIN_MS: i64 = 60_000;
const DAY_MS: i64 = 24 * HOUR_MS;
const MAX_SLEEP_DEBT_MS: i64 = 8 * HOUR_MS;

/// Stable deterministic hash (FNV-1a + SplitMix64 finalizer). Zero randomness.
pub fn deterministic_u64(seed: &str, domain: &str, bucket: i64) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in seed
        .as_bytes()
        .iter()
        .chain(b"|")
        .chain(domain.as_bytes())
        .chain(b"|")
        .chain(bucket.to_le_bytes().iter())
    {
        h ^= u64::from(*b);
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h ^= h >> 30;
    h = h.wrapping_mul(0xbf58_476d_1ce4_e5b9);
    h ^= h >> 27;
    h = h.wrapping_mul(0x94d0_49bb_1331_11eb);
    h ^ (h >> 31)
}

pub fn deterministic_bp(seed: &str, domain: &str, bucket: i64) -> u16 {
    (deterministic_u64(seed, domain, bucket) % 10_000) as u16
}

pub fn deterministic_range_i64(seed: &str, domain: &str, bucket: i64, min: i64, max: i64) -> i64 {
    if max <= min {
        return min;
    }
    let span = (max - min) as u64 + 1;
    min + (deterministic_u64(seed, domain, bucket) % span) as i64
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SleepPhase {
    #[default]
    Awake,
    Drowsy,
    StayingUp,
    TryingToSleep,
    Insomnia,
    Sleeping,
    MidnightWake,
    WakingUp,
    Nap,
}

impl SleepPhase {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Awake => "awake",
            Self::Drowsy => "drowsy",
            Self::StayingUp => "staying_up",
            Self::TryingToSleep => "trying_to_sleep",
            Self::Insomnia => "insomnia",
            Self::Sleeping => "sleeping",
            Self::MidnightWake => "midnight_wake",
            Self::WakingUp => "waking_up",
            Self::Nap => "nap",
        }
    }

    pub fn is_sleeping_like(&self) -> bool {
        matches!(self, Self::Sleeping | Self::TryingToSleep | Self::Nap)
    }
}

fn default_wake_buffer_min_ms() -> i64 {
    5 * MIN_MS
}
fn default_wake_buffer_max_ms() -> i64 {
    20 * MIN_MS
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SleepProfile {
    pub preferred_bed_hour: u8,
    pub preferred_wake_hour: u8,
    pub target_sleep_ms: i64,
    pub night_owl_bp: u16,
    pub insomnia_sensitivity_bp: u16,
    pub weekend_late_bonus_ms: i64,
    pub nap_enabled: bool,
    #[serde(default = "default_wake_buffer_min_ms")]
    pub wake_buffer_min_ms: i64,
    #[serde(default = "default_wake_buffer_max_ms")]
    pub wake_buffer_max_ms: i64,
}

impl Default for SleepProfile {
    fn default() -> Self {
        Self {
            preferred_bed_hour: 23,
            preferred_wake_hour: 7,
            target_sleep_ms: 7 * HOUR_MS + 30 * MIN_MS,
            night_owl_bp: 4500,
            insomnia_sensitivity_bp: 3500,
            weekend_late_bonus_ms: 90 * MIN_MS,
            nap_enabled: true,
            wake_buffer_min_ms: default_wake_buffer_min_ms(),
            wake_buffer_max_ms: default_wake_buffer_max_ms(),
        }
    }
}

impl SleepProfile {
    pub fn validate(&self) -> Result<(), String> {
        if self.preferred_bed_hour > 23 || self.preferred_wake_hour > 23 {
            return Err("sleep preferred hours must be in 0..=23".into());
        }
        if !(4 * HOUR_MS..=11 * HOUR_MS).contains(&self.target_sleep_ms) {
            return Err("sleep target_sleep_ms must be in 4h..=11h".into());
        }
        if self.night_owl_bp > 10_000 || self.insomnia_sensitivity_bp > 10_000 {
            return Err("sleep bp values must be in 0..=10000".into());
        }
        if !(0..=2 * HOUR_MS).contains(&self.weekend_late_bonus_ms) {
            return Err("sleep weekend_late_bonus_ms must be in 0..=2h".into());
        }
        if !(0..=3_600_000).contains(&self.wake_buffer_min_ms)
            || self.wake_buffer_max_ms < self.wake_buffer_min_ms
            || self.wake_buffer_max_ms > 3_600_000
        {
            return Err("sleep wake_buffer bounds invalid".into());
        }
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SleepState {
    pub phase: SleepPhase,
    pub phase_since_ms: i64,
    pub sleep_pressure_bp: u16,
    pub sleep_debt_ms: i64,
    pub recent_stimulation_bp: u16,
    pub last_bed_ms: Option<i64>,
    pub last_wake_ms: Option<i64>,
    pub planned_wake_ms: Option<i64>,
    pub wake_buffer_until_ms: Option<i64>,
    pub insomnia_count_night: u8,
    #[serde(default)]
    pub insomnia_total_ms_night: i64,
    #[serde(default)]
    pub midnight_wake_count_night: u8,
    #[serde(default)]
    pub stayed_up_ms_night: i64,
    #[serde(default)]
    pub last_nap_day: Option<i64>,
    #[serde(default)]
    pub staying_up_reason: Option<String>,
    #[serde(default)]
    pub last_sleep_summary: Option<String>,
}

impl SleepState {
    pub fn initial(now_ms: i64, tz_offset_ms: i64, profile: &SleepProfile) -> Self {
        let h = i32::from(local_hour(now_ms, tz_offset_ms));
        let wake_h = i32::from(profile.preferred_wake_hour);
        let hours_awake = (h - wake_h).rem_euclid(24);
        let init_pressure = ((hours_awake * 520).clamp(800, 8600)) as u16;
        Self {
            phase: SleepPhase::Awake,
            phase_since_ms: now_ms,
            sleep_pressure_bp: init_pressure,
            sleep_debt_ms: 0,
            recent_stimulation_bp: 1500,
            last_bed_ms: None,
            last_wake_ms: Some(now_ms.saturating_sub(i64::from(hours_awake) * HOUR_MS)),
            planned_wake_ms: None,
            wake_buffer_until_ms: None,
            insomnia_count_night: 0,
            insomnia_total_ms_night: 0,
            midnight_wake_count_night: 0,
            stayed_up_ms_night: 0,
            last_nap_day: None,
            staying_up_reason: None,
            last_sleep_summary: None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SleepStepContext {
    pub now_ms: i64,
    pub dt_ms: i64,
    pub tz_offset_ms: i64,
    pub is_weekend_or_holiday: bool,
    pub is_hard_busy: bool,
    pub active_engrossing_bp: u16,
    pub active_stimulation_bp: u16,
    pub is_external_lock: bool,
    pub at_sleep_location: bool,
    pub at_home: bool,
    pub stress_bp: u16,
    pub recent_chat_active: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SleepTransition {
    pub kind: String,
    pub occurred_at_ms: i64,
    pub detail: String,
    pub woke_from_sleep: bool,
}

fn format_hhmm(now_ms: i64, tz_offset_ms: i64) -> String {
    let ms_in_day = now_ms.saturating_add(tz_offset_ms).rem_euclid(DAY_MS);
    let h = (ms_in_day / HOUR_MS) as u8;
    let m = ((ms_in_day % HOUR_MS) / MIN_MS) as u8;
    format!("{h:02}:{m:02}")
}

/// Minutes relative to preferred bedtime in the cyclic `[-12h, +12h)` window.
/// Negative means before bedtime; positive means past bedtime.
pub fn relative_bedtime_ms(
    now_ms: i64,
    tz_offset_ms: i64,
    preferred_bed_hour: u8,
    weekend_bonus_ms: i64,
    debt_advance_ms: i64,
) -> i64 {
    let ms_in_day = now_ms.saturating_add(tz_offset_ms).rem_euclid(DAY_MS);
    let bed_ms = (i64::from(preferred_bed_hour) * HOUR_MS + weekend_bonus_ms - debt_advance_ms)
        .rem_euclid(DAY_MS);
    let mut diff = ms_in_day - bed_ms;
    if diff >= DAY_MS / 2 {
        diff -= DAY_MS;
    } else if diff < -DAY_MS / 2 {
        diff += DAY_MS;
    }
    diff
}

/// Advance the deterministic physiological sleep model by `ctx.dt_ms`.
pub fn step_sleep_model(
    sleep: &mut SleepState,
    energy_bp: &mut u16,
    stress_bp: &mut u16,
    profile: &SleepProfile,
    ctx: &SleepStepContext,
    seed: &str,
) -> Vec<SleepTransition> {
    let mut events = Vec::new();
    if ctx.dt_ms <= 0 {
        return events;
    }

    // Defensive clamp against any legacy persisted negative sleep_debt_ms.
    sleep.sleep_debt_ms = sleep.sleep_debt_ms.clamp(0, MAX_SLEEP_DEBT_MS);

    let dt_hours = (ctx.dt_ms as f64) / (HOUR_MS as f64);

    // 1. Update sleep pressure, stimulation decay, energy, and stress.
    if matches!(sleep.phase, SleepPhase::Sleeping | SleepPhase::Nap) {
        let drop = (1250.0 * dt_hours).round() as i32;
        sleep.sleep_pressure_bp =
            (i32::from(sleep.sleep_pressure_bp) - drop).clamp(0, 10_000) as u16;
        let e_gain = (1100.0 * dt_hours).round() as i32;
        *energy_bp = (i32::from(*energy_bp) + e_gain).clamp(0, 10_000) as u16;
        let s_drop = (400.0 * dt_hours).round() as i32;
        *stress_bp = (i32::from(*stress_bp) - s_drop).clamp(0, 10_000) as u16;
        // Exponential decay of stimulation during sleep.
        let stim_decay = 0.5_f64.powf(ctx.dt_ms as f64 / (30.0 * MIN_MS as f64));
        sleep.recent_stimulation_bp =
            ((sleep.recent_stimulation_bp as f64) * stim_decay).round() as u16;
    } else {
        let busy_mult = if ctx.is_hard_busy { 1.10 } else { 1.0 };
        let gain = (490.0 * busy_mult * dt_hours).round() as i32;
        sleep.sleep_pressure_bp =
            (i32::from(sleep.sleep_pressure_bp) + gain).clamp(0, 10_000) as u16;
        let stim_decay = 0.5_f64.powf(ctx.dt_ms as f64 / (45.0 * MIN_MS as f64));
        let decayed = ((sleep.recent_stimulation_bp as f64) * stim_decay).round() as u16;
        sleep.recent_stimulation_bp = decayed.max(ctx.active_stimulation_bp);
    }

    let weekend_bonus = if ctx.is_weekend_or_holiday {
        profile.weekend_late_bonus_ms
    } else {
        0
    };
    let debt_advance = if sleep.sleep_debt_ms >= 2 * HOUR_MS {
        (sleep.sleep_debt_ms / 4).min(HOUR_MS)
    } else {
        0
    };
    let rel_bed = relative_bedtime_ms(
        ctx.now_ms,
        ctx.tz_offset_ms,
        profile.preferred_bed_hour,
        weekend_bonus,
        debt_advance,
    );
    let rel_bed_base = relative_bedtime_ms(
        ctx.now_ms,
        ctx.tz_offset_ms,
        profile.preferred_bed_hour,
        0,
        debt_advance,
    );
    let day = local_day(ctx.now_ms, ctx.tz_offset_ms);
    let hour = local_hour(ctx.now_ms, ctx.tz_offset_ms);
    let phase_elapsed = ctx.now_ms.saturating_sub(sleep.phase_since_ms);

    match sleep.phase {
        SleepPhase::Awake => {
            // Check afternoon nap if high sleep debt.
            if profile.nap_enabled
                && (13..=15).contains(&hour)
                && sleep.sleep_debt_ms >= 90 * MIN_MS
                && sleep.last_nap_day != Some(day)
                && ctx.at_home
                && !ctx.is_hard_busy
                && !ctx.is_external_lock
            {
                let nap_ms =
                    deterministic_range_i64(seed, "nap_dur", day, 20 * MIN_MS, 45 * MIN_MS);
                sleep.phase = SleepPhase::Nap;
                sleep.phase_since_ms = ctx.now_ms;
                sleep.planned_wake_ms = Some(ctx.now_ms.saturating_add(nap_ms));
                sleep.last_nap_day = Some(day);
                events.push(SleepTransition {
                    kind: "sleep_nap_started".into(),
                    occurred_at_ms: ctx.now_ms,
                    detail: format!("午后困意较重，小憩约 {} 分钟", nap_ms / MIN_MS),
                    woke_from_sleep: false,
                });
                return events;
            }

            // Transition to Drowsy only inside the genuine circadian bedtime window [-45m, +4h],
            // or under genuinely high sleep pressure within the tight night circadian gate [-1h, +6h]
            // (daytime fatigue is handled by the afternoon Nap branch above, never by night sleep).
            let just_woke = sleep
                .last_wake_ms
                .is_some_and(|w| ctx.now_ms.saturating_sub(w) < 3 * HOUR_MS);
            let in_bedtime_window = (-45 * MIN_MS..=4 * HOUR_MS).contains(&rel_bed);
            let in_circadian_sleep_zone = (-60 * MIN_MS..=6 * HOUR_MS).contains(&rel_bed);
            if !just_woke
                && (in_bedtime_window
                    || (in_circadian_sleep_zone && sleep.sleep_pressure_bp >= 9000))
            {
                sleep.phase = SleepPhase::Drowsy;
                sleep.phase_since_ms = ctx.now_ms;
                events.push(SleepTransition {
                    kind: "sleep_drowsy".into(),
                    occurred_at_ms: ctx.now_ms,
                    detail: format!("{} 开始犯困", format_hhmm(ctx.now_ms, ctx.tz_offset_ms)),
                    woke_from_sleep: false,
                });
            }
        }
        SleepPhase::Drowsy => {
            let in_circadian_sleep_zone = (-60 * MIN_MS..=6 * HOUR_MS).contains(&rel_bed)
                || (ctx.is_weekend_or_holiday
                    && (-60 * MIN_MS..=6 * HOUR_MS).contains(&rel_bed_base));
            let past_staying_up_gate = rel_bed >= 0
                || (ctx.is_weekend_or_holiday
                    && rel_bed_base >= 0
                    && sleep.sleep_pressure_bp >= 8200);
            if !in_circadian_sleep_zone {
                // Never escalate daytime Drowsy into StayingUp or night Sleeping;
                // recover stale legacy Drowsy states once outside the night window for >= 2h.
                if phase_elapsed >= 2 * HOUR_MS {
                    sleep.phase = SleepPhase::Awake;
                    sleep.phase_since_ms = ctx.now_ms;
                }
            } else if past_staying_up_gate {
                // Past ideal bedtime: check whether staying up or going to sleep.
                let engrossing = ctx.active_engrossing_bp >= 7000 || ctx.is_external_lock;
                let chat_stay = ctx.recent_chat_active && profile.night_owl_bp >= 3500;
                let weekend_roll = deterministic_bp(seed, "weekend_stay_up", day);
                let weekend_stay =
                    ctx.is_weekend_or_holiday && weekend_roll < (profile.night_owl_bp / 2);

                if (engrossing || chat_stay || weekend_stay) && sleep.sleep_pressure_bp < 9500 {
                    let reason = if ctx.is_external_lock || engrossing {
                        "手头的事正上头还没收尾"
                    } else if chat_stay {
                        "刚聊在兴头上没顾上睡"
                    } else {
                        "周末夜里没急着睡"
                    };
                    sleep.phase = SleepPhase::StayingUp;
                    sleep.phase_since_ms = ctx.now_ms;
                    sleep.staying_up_reason = Some(reason.into());
                    events.push(SleepTransition {
                        kind: "sleep_staying_up".into(),
                        occurred_at_ms: ctx.now_ms,
                        detail: format!(
                            "{} 熬夜中（{}）",
                            format_hhmm(ctx.now_ms, ctx.tz_offset_ms),
                            reason
                        ),
                        woke_from_sleep: false,
                    });
                } else if ctx.at_sleep_location {
                    enter_trying_to_sleep(sleep, ctx, &mut events);
                }
            } else if rel_bed >= -45 * MIN_MS
                && sleep.sleep_pressure_bp >= 9200
                && ctx.at_sleep_location
            {
                // Before preferred bedtime, never enter StayingUp; only go to bed slightly early
                // under genuine extreme sleep pressure.
                enter_trying_to_sleep(sleep, ctx, &mut events);
            }
        }
        SleepPhase::StayingUp => {
            sleep.stayed_up_ms_night = sleep.stayed_up_ms_night.saturating_add(ctx.dt_ms);
            sleep.sleep_debt_ms = (sleep.sleep_debt_ms + ctx.dt_ms / 2).min(MAX_SLEEP_DEBT_MS);
            let max_stay_ms = 3 * HOUR_MS + 30 * MIN_MS;
            let still_hooked =
                ctx.active_engrossing_bp >= 7000 || ctx.is_external_lock || ctx.recent_chat_active;
            let hit_limit =
                phase_elapsed >= max_stay_ms || sleep.sleep_pressure_bp >= 9500 || !still_hooked;
            if hit_limit && ctx.at_sleep_location {
                enter_trying_to_sleep(sleep, ctx, &mut events);
            }
        }
        SleepPhase::TryingToSleep => {
            let latency_ms =
                deterministic_range_i64(seed, "sleep_latency", day, 10 * MIN_MS, 25 * MIN_MS);
            if phase_elapsed >= latency_ms {
                let insomnia_score = (u32::from(sleep.recent_stimulation_bp) * 45
                    + u32::from(ctx.stress_bp) * 35
                    + u32::from(profile.insomnia_sensitivity_bp) * 20)
                    / 100;
                let roll = u32::from(deterministic_bp(seed, "insomnia_roll", day));
                let trigger_insomnia = sleep.insomnia_count_night == 0
                    && insomnia_score >= 5500
                    && (insomnia_score >= 7000 || roll < insomnia_score);
                if trigger_insomnia {
                    let dur_ms = deterministic_range_i64(
                        seed,
                        "insomnia_dur",
                        day,
                        30 * MIN_MS,
                        90 * MIN_MS,
                    );
                    sleep.phase = SleepPhase::Insomnia;
                    sleep.phase_since_ms = ctx.now_ms;
                    sleep.insomnia_count_night = sleep.insomnia_count_night.saturating_add(1);
                    sleep.planned_wake_ms = Some(ctx.now_ms.saturating_add(dur_ms));
                    events.push(SleepTransition {
                        kind: "sleep_insomnia".into(),
                        occurred_at_ms: ctx.now_ms,
                        detail: format!(
                            "{} 躺下后有点失眠睡不着（预计翻腾约 {} 分钟）",
                            format_hhmm(ctx.now_ms, ctx.tz_offset_ms),
                            dur_ms / MIN_MS
                        ),
                        woke_from_sleep: false,
                    });
                } else {
                    enter_sleeping(sleep, profile, ctx, seed, day, &mut events);
                }
            }
        }
        SleepPhase::Insomnia => {
            sleep.insomnia_total_ms_night = sleep.insomnia_total_ms_night.saturating_add(ctx.dt_ms);
            sleep.sleep_debt_ms = (sleep.sleep_debt_ms + ctx.dt_ms / 2).min(MAX_SLEEP_DEBT_MS);
            let end_ms = sleep
                .planned_wake_ms
                .unwrap_or_else(|| sleep.phase_since_ms.saturating_add(45 * MIN_MS));
            if ctx.now_ms >= end_ms {
                enter_sleeping(sleep, profile, ctx, seed, day, &mut events);
            }
        }
        SleepPhase::Sleeping => {
            let planned = sleep
                .planned_wake_ms
                .unwrap_or_else(|| sleep.phase_since_ms.saturating_add(profile.target_sleep_ms));
            if ctx.now_ms >= planned {
                let actual_sleep = sleep
                    .last_bed_ms
                    .map(|b| ctx.now_ms.saturating_sub(b))
                    .unwrap_or(profile.target_sleep_ms);
                if actual_sleep < profile.target_sleep_ms {
                    let deficit = profile.target_sleep_ms - actual_sleep;
                    sleep.sleep_debt_ms =
                        (sleep.sleep_debt_ms + deficit).clamp(0, MAX_SLEEP_DEBT_MS);
                } else {
                    let recovery = actual_sleep - profile.target_sleep_ms;
                    sleep.sleep_debt_ms = sleep
                        .sleep_debt_ms
                        .saturating_sub(recovery + HOUR_MS)
                        .max(0);
                }
                if sleep.insomnia_total_ms_night > 0 {
                    *energy_bp = energy_bp.saturating_sub(800);
                }
                let buf_ms = deterministic_range_i64(
                    seed,
                    "wake_buffer",
                    day,
                    profile.wake_buffer_min_ms,
                    profile.wake_buffer_max_ms,
                );
                sleep.last_wake_ms = Some(ctx.now_ms);
                sleep.sleep_pressure_bp = sleep.sleep_pressure_bp.min(1200);
                sleep.last_sleep_summary = Some(build_sleep_summary(sleep, ctx));
                sleep.phase = SleepPhase::WakingUp;
                sleep.phase_since_ms = ctx.now_ms;
                sleep.planned_wake_ms = None;
                sleep.wake_buffer_until_ms = Some(ctx.now_ms.saturating_add(buf_ms));
                // Reset nightly counters for the new day.
                sleep.insomnia_count_night = 0;
                sleep.insomnia_total_ms_night = 0;
                sleep.midnight_wake_count_night = 0;
                sleep.stayed_up_ms_night = 0;
                sleep.staying_up_reason = None;
                events.push(SleepTransition {
                    kind: "sleep_woke_up".into(),
                    occurred_at_ms: ctx.now_ms,
                    detail: sleep.last_sleep_summary.clone().unwrap_or_else(|| {
                        format!("{} 醒来", format_hhmm(ctx.now_ms, ctx.tz_offset_ms))
                    }),
                    woke_from_sleep: false,
                });
            } else if sleep.midnight_wake_count_night == 0
                && ctx.stress_bp >= 5000
                && (2 * HOUR_MS..=5 * HOUR_MS).contains(&phase_elapsed)
                && deterministic_bp(seed, "midnight_wake", day) < 3000
            {
                let wake_dur =
                    deterministic_range_i64(seed, "midnight_dur", day, 5 * MIN_MS, 15 * MIN_MS);
                sleep.midnight_wake_count_night = 1;
                sleep.phase = SleepPhase::MidnightWake;
                sleep.phase_since_ms = ctx.now_ms;
                // Keep original planned_wake_ms extended slightly by brief wake.
                sleep.planned_wake_ms = Some(planned.saturating_add(wake_dur));
                events.push(SleepTransition {
                    kind: "sleep_midnight_wake".into(),
                    occurred_at_ms: ctx.now_ms,
                    detail: format!(
                        "{} 半夜短醒了一下",
                        format_hhmm(ctx.now_ms, ctx.tz_offset_ms)
                    ),
                    woke_from_sleep: false,
                });
            }
        }
        SleepPhase::MidnightWake => {
            let wake_dur =
                deterministic_range_i64(seed, "midnight_dur", day, 5 * MIN_MS, 15 * MIN_MS);
            if phase_elapsed >= wake_dur {
                sleep.phase = SleepPhase::Sleeping;
                sleep.phase_since_ms = ctx.now_ms;
                events.push(SleepTransition {
                    kind: "sleep_resumed".into(),
                    occurred_at_ms: ctx.now_ms,
                    detail: format!("{} 重新睡着", format_hhmm(ctx.now_ms, ctx.tz_offset_ms)),
                    woke_from_sleep: false,
                });
            }
        }
        SleepPhase::Nap => {
            let end_ms = sleep
                .planned_wake_ms
                .unwrap_or_else(|| sleep.phase_since_ms.saturating_add(30 * MIN_MS));
            if ctx.now_ms >= end_ms {
                sleep.sleep_debt_ms = sleep.sleep_debt_ms.saturating_sub(45 * MIN_MS).max(0);
                let buf_ms = (profile.wake_buffer_min_ms).min(5 * MIN_MS);
                sleep.phase = SleepPhase::WakingUp;
                sleep.phase_since_ms = ctx.now_ms;
                sleep.planned_wake_ms = None;
                sleep.wake_buffer_until_ms = Some(ctx.now_ms.saturating_add(buf_ms));
                events.push(SleepTransition {
                    kind: "sleep_nap_ended".into(),
                    occurred_at_ms: ctx.now_ms,
                    detail: format!("{} 午后小憩结束", format_hhmm(ctx.now_ms, ctx.tz_offset_ms)),
                    woke_from_sleep: false,
                });
            }
        }
        SleepPhase::WakingUp => {
            let until = sleep.wake_buffer_until_ms.unwrap_or(ctx.now_ms);
            if ctx.now_ms >= until {
                sleep.phase = SleepPhase::Awake;
                sleep.phase_since_ms = ctx.now_ms;
                sleep.wake_buffer_until_ms = None;
                events.push(SleepTransition {
                    kind: "sleep_buffer_cleared".into(),
                    occurred_at_ms: ctx.now_ms,
                    detail: format!(
                        "{} 彻底清醒，开始看消息",
                        format_hhmm(ctx.now_ms, ctx.tz_offset_ms)
                    ),
                    woke_from_sleep: true,
                });
            }
        }
    }

    events
}

fn enter_trying_to_sleep(
    sleep: &mut SleepState,
    ctx: &SleepStepContext,
    events: &mut Vec<SleepTransition>,
) {
    sleep.phase = SleepPhase::TryingToSleep;
    sleep.phase_since_ms = ctx.now_ms;
    sleep.last_bed_ms = Some(ctx.now_ms);
    events.push(SleepTransition {
        kind: "sleep_trying".into(),
        occurred_at_ms: ctx.now_ms,
        detail: format!("{} 躺下准备睡觉", format_hhmm(ctx.now_ms, ctx.tz_offset_ms)),
        woke_from_sleep: false,
    });
}

fn enter_sleeping(
    sleep: &mut SleepState,
    profile: &SleepProfile,
    ctx: &SleepStepContext,
    seed: &str,
    day: i64,
    events: &mut Vec<SleepTransition>,
) {
    let debt_bonus = (sleep.sleep_debt_ms.max(0) / 2).min(90 * MIN_MS);
    let jitter = deterministic_range_i64(seed, "sleep_dur_jitter", day, -20 * MIN_MS, 25 * MIN_MS);
    let mut planned_dur = (profile.target_sleep_ms + debt_bonus + jitter)
        .clamp(4 * HOUR_MS, 10 * HOUR_MS + 30 * MIN_MS);
    if !ctx.is_weekend_or_holiday {
        // On workdays, gently pull wake time closer to preferred_wake_hour while keeping >= 5h sleep.
        let wake_target =
            next_local_hour_ms(ctx.now_ms, ctx.tz_offset_ms, profile.preferred_wake_hour);
        let to_target = wake_target.saturating_sub(ctx.now_ms);
        if (5 * HOUR_MS..=11 * HOUR_MS).contains(&to_target) {
            planned_dur = (planned_dur + to_target) / 2;
        }
    }
    sleep.phase = SleepPhase::Sleeping;
    sleep.phase_since_ms = ctx.now_ms;
    sleep.planned_wake_ms = Some(ctx.now_ms.saturating_add(planned_dur));
    events.push(SleepTransition {
        kind: "sleep_asleep".into(),
        occurred_at_ms: ctx.now_ms,
        detail: format!(
            "{} 正式入睡（预计睡约 {:.1} 小时）",
            format_hhmm(ctx.now_ms, ctx.tz_offset_ms),
            (planned_dur as f64) / (HOUR_MS as f64)
        ),
        woke_from_sleep: false,
    });
}

fn next_local_hour_ms(now_ms: i64, tz_offset_ms: i64, target_hour: u8) -> i64 {
    let day = local_day(now_ms, tz_offset_ms);
    let h = local_hour(now_ms, tz_offset_ms);
    let target_day = if h >= target_hour { day + 1 } else { day };
    let midnight_utc = target_day * DAY_MS - tz_offset_ms;
    midnight_utc + i64::from(target_hour) * HOUR_MS
}

fn time_of_day_prefix(hour: u8, is_wake: bool) -> &'static str {
    match hour {
        0..=4 => "凌晨",
        5..=10 => {
            if is_wake {
                "今早"
            } else {
                "早上"
            }
        }
        11 => "上午",
        12..=13 => "中午",
        14..=17 => "下午",
        _ => "晚上",
    }
}

fn build_sleep_summary(sleep: &SleepState, ctx: &SleepStepContext) -> String {
    let wake_str = format_hhmm(ctx.now_ms, ctx.tz_offset_ms);
    let wake_day = local_day(ctx.now_ms, ctx.tz_offset_ms);
    let wake_h = local_hour(ctx.now_ms, ctx.tz_offset_ms);
    let mut parts = Vec::new();
    if let Some(bed) = sleep.last_bed_ms {
        let bed_str = format_hhmm(bed, ctx.tz_offset_ms);
        let bed_day = local_day(bed, ctx.tz_offset_ms);
        let bed_h = local_hour(bed, ctx.tz_offset_ms);
        let is_night_bed = bed_h >= 21 || bed_h <= 4;
        if sleep.stayed_up_ms_night >= 20 * MIN_MS && is_night_bed {
            parts.push(format!("昨晚熬夜到 {bed_str} 才躺下"));
        } else {
            let bed_prefix = if bed_day < wake_day {
                if bed_h >= 18 { "昨晚" } else { "昨天" }
            } else {
                time_of_day_prefix(bed_h, false)
            };
            parts.push(format!("{bed_prefix} {bed_str} 左右睡的"));
        }
    }
    if sleep.insomnia_total_ms_night >= 15 * MIN_MS {
        parts.push(format!(
            "中途失眠翻腾了约 {} 分钟",
            sleep.insomnia_total_ms_night / MIN_MS
        ));
    }
    if sleep.midnight_wake_count_night > 0 {
        parts.push("半夜醒过一次".into());
    }
    let wake_prefix = time_of_day_prefix(wake_h, true);
    parts.push(format!("{wake_prefix} {wake_str} 醒来"));
    parts.join("，")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::SHANGHAI_OFFSET_MS;

    fn make_ctx(now_ms: i64, dt_ms: i64) -> SleepStepContext {
        SleepStepContext {
            now_ms,
            dt_ms,
            tz_offset_ms: SHANGHAI_OFFSET_MS,
            is_weekend_or_holiday: false,
            is_hard_busy: false,
            active_engrossing_bp: 0,
            active_stimulation_bp: 1200,
            is_external_lock: false,
            at_sleep_location: true,
            at_home: true,
            stress_bp: 1000,
            recent_chat_active: false,
        }
    }

    #[test]
    fn sleep_debt_never_goes_negative_and_heals_legacy_negative() {
        let profile = SleepProfile {
            preferred_bed_hour: 0,
            preferred_wake_hour: 8,
            target_sleep_ms: 7 * HOUR_MS + 30 * MIN_MS,
            ..SleepProfile::default()
        };
        // Start with a corrupted legacy negative sleep_debt_ms while Sleeping.
        let t_bed = 1_795_536_000_000; // 2026-11-25 00:00+08
        let t_wake = t_bed + 8 * HOUR_MS; // 08:00+08 (slept 8h > 7.5h target)
        let mut st = SleepState::initial(t_bed, SHANGHAI_OFFSET_MS, &profile);
        st.phase = SleepPhase::Sleeping;
        st.phase_since_ms = t_bed;
        st.last_bed_ms = Some(t_bed);
        st.planned_wake_ms = Some(t_wake);
        st.sleep_debt_ms = -4_462_809;

        let mut energy = 5000;
        let mut stress = 1000;
        let ctx = make_ctx(t_wake, 5 * MIN_MS);
        let evs = step_sleep_model(&mut st, &mut energy, &mut stress, &profile, &ctx, "seed");
        assert!(evs.iter().any(|e| e.kind == "sleep_woke_up"));
        assert_eq!(
            st.sleep_debt_ms, 0,
            "sleep_debt_ms must clamp at 0, never negative"
        );

        // Nap completion must also clamp at 0.
        let t_nap_end = t_wake + 6 * HOUR_MS;
        st.phase = SleepPhase::Nap;
        st.phase_since_ms = t_nap_end - 30 * MIN_MS;
        st.planned_wake_ms = Some(t_nap_end);
        st.sleep_debt_ms = 10 * MIN_MS;
        let ctx_nap = make_ctx(t_nap_end, 5 * MIN_MS);
        let nap_evs = step_sleep_model(
            &mut st,
            &mut energy,
            &mut stress,
            &profile,
            &ctx_nap,
            "seed",
        );
        assert!(nap_evs.iter().any(|e| e.kind == "sleep_nap_ended"));
        assert_eq!(
            st.sleep_debt_ms, 0,
            "nap recovery must not push sleep_debt_ms negative"
        );
    }

    #[test]
    fn daytime_high_pressure_cannot_trigger_night_sleep_or_staying_up() {
        let profile = SleepProfile {
            preferred_bed_hour: 0,
            preferred_wake_hour: 8,
            target_sleep_ms: 7 * HOUR_MS + 30 * MIN_MS,
            ..SleepProfile::default()
        };
        // 2026-11-25 14:00+08 = 10 hours before preferred_bed_hour 00:00.
        let t_1400 = 1_795_586_400_000;
        let mut st = SleepState::initial(t_1400, SHANGHAI_OFFSET_MS, &profile);
        st.sleep_pressure_bp = 9200;
        st.sleep_debt_ms = 0; // no nap debt
        let mut energy = 4000;
        let mut stress = 1500;
        let mut ctx = make_ctx(t_1400 + 5 * MIN_MS, 5 * MIN_MS);
        ctx.active_engrossing_bp = 8800;

        let evs = step_sleep_model(&mut st, &mut energy, &mut stress, &profile, &ctx, "seed");
        assert_eq!(
            st.phase,
            SleepPhase::Awake,
            "high daytime pressure must not trigger night Drowsy/StayingUp/Sleeping at 14:00, evs={evs:?}"
        );
    }

    #[test]
    fn sleep_summary_respects_local_time_of_day() {
        let profile = SleepProfile::default();
        // Overnight: 23:30 -> 07:30 next day.
        let t_2330 = 1_795_534_200_000; // 2026-11-24 23:30+08
        let t_0730 = t_2330 + 8 * HOUR_MS; // 2026-11-25 07:30+08
        let mut st = SleepState::initial(t_2330, SHANGHAI_OFFSET_MS, &profile);
        st.last_bed_ms = Some(t_2330);
        let s1 = build_sleep_summary(&st, &make_ctx(t_0730, MIN_MS));
        assert_eq!(s1, "昨晚 23:30 左右睡的，今早 07:30 醒来");

        // Post-midnight stay-up: 01:15 -> 08:20 same day.
        let t_0115 = 1_795_540_500_000; // 2026-11-25 01:15+08
        let t_0820 = t_0115 + 7 * HOUR_MS + 5 * MIN_MS;
        st.last_bed_ms = Some(t_0115);
        st.stayed_up_ms_night = 45 * MIN_MS;
        let s2 = build_sleep_summary(&st, &make_ctx(t_0820, MIN_MS));
        assert_eq!(s2, "昨晚熬夜到 01:15 才躺下，今早 08:20 醒来");

        // Unusual afternoon->evening sleep must NOT claim 昨晚 / 今早.
        let t_1443 = 1_795_588_980_000; // 2026-11-25 14:43+08
        let t_2204 = 1_795_615_440_000; // 2026-11-25 22:04+08
        st.last_bed_ms = Some(t_1443);
        st.stayed_up_ms_night = 0;
        let s3 = build_sleep_summary(&st, &make_ctx(t_2204, MIN_MS));
        assert_eq!(s3, "下午 14:43 左右睡的，晚上 22:04 醒来");
    }

    #[test]
    fn lpf_07_no_early_bedtime_staying_up_and_wake_pressure_reset() {
        let profile = SleepProfile {
            preferred_bed_hour: 0,
            preferred_wake_hour: 8,
            target_sleep_ms: 7 * HOUR_MS + 30 * MIN_MS,
            ..SleepProfile::default()
        };
        // Weekday 21:55+08 (2h05m before 00:00 preferred_bed_hour).
        let t_2155 = 1_795_614_900_000_i64;
        let mut st = SleepState::initial(t_2155, SHANGHAI_OFFSET_MS, &profile);
        st.sleep_pressure_bp = 8800;
        let mut energy = 5000;
        let mut stress = 1500;
        let mut ctx = make_ctx(t_2155 + 5 * MIN_MS, 5 * MIN_MS);
        ctx.active_engrossing_bp = 8800;
        let _ = step_sleep_model(&mut st, &mut energy, &mut stress, &profile, &ctx, "seed");
        assert_eq!(
            st.phase,
            SleepPhase::Awake,
            "weekday 22:00 must not prematurely trigger Drowsy/StayingUp when preferred_bed_hour=0"
        );

        // Even if Drowsy at 23:20 (-40m before preferred_bed_hour=0), never enter StayingUp before rel_bed >= 0.
        let t_2320 = t_2155 + 85 * MIN_MS;
        st.phase = SleepPhase::Drowsy;
        st.phase_since_ms = t_2320 - 5 * MIN_MS;
        st.sleep_pressure_bp = 8900;
        let mut ctx_2320 = make_ctx(t_2320, 5 * MIN_MS);
        ctx_2320.active_engrossing_bp = 8800;
        let _ = step_sleep_model(
            &mut st,
            &mut energy,
            &mut stress,
            &profile,
            &ctx_2320,
            "seed",
        );
        assert_ne!(
            st.phase,
            SleepPhase::StayingUp,
            "must never label pre-bedtime (23:20 < 00:00) as StayingUp"
        );

        // Waking from Sleeping clamps residual sleep_pressure_bp <= 1200 to prevent early-bed spiral.
        let t_wake = t_2155 + 10 * HOUR_MS;
        st.phase = SleepPhase::Sleeping;
        st.phase_since_ms = t_wake - 6 * HOUR_MS;
        st.last_bed_ms = Some(t_wake - 6 * HOUR_MS);
        st.planned_wake_ms = Some(t_wake);
        st.sleep_pressure_bp = 3500;
        let ctx_wake = make_ctx(t_wake, 5 * MIN_MS);
        let _ = step_sleep_model(
            &mut st,
            &mut energy,
            &mut stress,
            &profile,
            &ctx_wake,
            "seed",
        );
        assert_eq!(st.phase, SleepPhase::WakingUp);
        assert!(
            st.sleep_pressure_bp <= 1200,
            "waking up must reset sleep_pressure_bp <= 1200, got {}",
            st.sleep_pressure_bp
        );
    }
}
