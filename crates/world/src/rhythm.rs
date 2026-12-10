//! Persona-neutral autonomous daily rhythm, map movement, deterministic fallback weather,
//! calendar classification, presence-driven delayed reply, limited close-urgent interruption,
//! and natural closing silence heuristics (`world-life-rhythm`).

use crate::{
    Presence, RelationshipTier,
    life_parity::{compute_hunger_bp, is_meal_affordance},
    local_day, local_hour,
    map::{
        LocationNode, ReplyFriction, WorldMapPack, find_location, is_location_open, shortest_path,
    },
    sleep::{
        SleepPhase, SleepProfile, SleepState, SleepStepContext, deterministic_bp,
        deterministic_range_i64, deterministic_u64, step_sleep_model,
    },
};
use serde::{Deserialize, Serialize};
use silian_protocol::{Error, WorldLifeConfig};

const MIN_MS: i64 = 60_000;
const HOUR_MS: i64 = 3_600_000;
const MAX_STEP_MS: i64 = 5 * MIN_MS;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Interruptibility {
    #[default]
    Free,
    SoftBusy,
    HardBusy,
    Asleep,
}

impl Interruptibility {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Free => "free",
            Self::SoftBusy => "soft_busy",
            Self::HardBusy => "hard_busy",
            Self::Asleep => "asleep",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "free" => Some(Self::Free),
            "soft_busy" => Some(Self::SoftBusy),
            "hard_busy" => Some(Self::HardBusy),
            "asleep" => Some(Self::Asleep),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ActivityTemplate {
    pub id: String,
    pub title: String,
    pub affordance: String,
    pub interruptibility: Interruptibility,
    pub min_duration_ms: i64,
    pub max_duration_ms: i64,
    #[serde(default)]
    pub checkpoint_ms: Option<i64>,
    #[serde(default)]
    pub preferred_hours: Vec<u8>,
    #[serde(default)]
    pub weekend_only: bool,
    #[serde(default)]
    pub indoor_only: bool,
    #[serde(default)]
    pub avoid_rain: bool,
    #[serde(default)]
    pub energy_delta_per_hour: i32,
    #[serde(default)]
    pub social_delta_per_hour: i32,
    #[serde(default)]
    pub stimulation_bp: u16,
    #[serde(default)]
    pub engrossing_bp: u16,
    pub weight: u16,
    #[serde(default)]
    pub share_summary: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LifeProfile {
    pub schema_version: u32,
    pub persona_id: String,
    pub world_id: String,
    pub home_location_id: String,
    pub sleep_location_id: String,
    pub sleep: SleepProfile,
    pub activities: Vec<ActivityTemplate>,
}

pub fn validate_life_profile(profile: &LifeProfile, map: &WorldMapPack) -> Result<(), Error> {
    if profile.schema_version != 1 {
        return Err(Error::Invalid);
    }
    if profile.persona_id.trim().is_empty() || profile.persona_id.len() > 64 {
        return Err(Error::Invalid);
    }
    if profile.world_id != map.world_id {
        return Err(Error::Invalid);
    }
    if find_location(map, &profile.home_location_id).is_none() {
        return Err(Error::Invalid);
    }
    let Some(sleep_loc) = find_location(map, &profile.sleep_location_id) else {
        return Err(Error::Invalid);
    };
    if !sleep_loc.affordances.iter().any(|a| a == "sleep") {
        return Err(Error::Invalid);
    }
    profile.sleep.validate().map_err(|_| Error::Invalid)?;
    if profile.activities.is_empty() || profile.activities.len() > 64 {
        return Err(Error::Invalid);
    }
    let mut ids = std::collections::BTreeSet::new();
    for act in &profile.activities {
        if act.id.trim().is_empty() || act.id.len() > 64 || !ids.insert(act.id.as_str()) {
            return Err(Error::Invalid);
        }
        let tc = act.title.trim().chars().count();
        if tc == 0 || tc > 48 || act.title.chars().any(|c| c.is_control()) {
            return Err(Error::Invalid);
        }
        if act.affordance.trim().is_empty() || act.affordance.len() > 32 {
            return Err(Error::Invalid);
        }
        if act.min_duration_ms < 5 * MIN_MS
            || act.max_duration_ms < act.min_duration_ms
            || act.max_duration_ms > 4 * HOUR_MS
        {
            return Err(Error::Invalid);
        }
        if act
            .checkpoint_ms
            .is_some_and(|c| c < 3 * MIN_MS || c > act.max_duration_ms)
        {
            return Err(Error::Invalid);
        }
        if act.preferred_hours.iter().any(|&h| h > 23) {
            return Err(Error::Invalid);
        }
        if !(-2500..=2500).contains(&act.energy_delta_per_hour)
            || !(-2500..=2500).contains(&act.social_delta_per_hour)
            || act.stimulation_bp > 10_000
            || act.engrossing_bp > 10_000
            || !(1..=1000).contains(&act.weight)
        {
            return Err(Error::Invalid);
        }
    }
    Ok(())
}

pub fn parse_life_profile_toml(raw: &str, map: &WorldMapPack) -> Result<LifeProfile, String> {
    let profile: LifeProfile =
        toml::from_str(raw).map_err(|e| format!("invalid life_profile TOML: {e}"))?;
    validate_life_profile(&profile, map).map_err(|_| {
        format!(
            "life_profile validation failed for persona='{}' world='{}'",
            profile.persona_id, profile.world_id
        )
    })?;
    Ok(profile)
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActiveLifeBlock {
    pub block_id: String,
    pub template_id: Option<String>,
    pub title: String,
    pub location_id: String,
    pub target_location_id: Option<String>,
    pub interruptibility: Interruptibility,
    pub started_at_ms: i64,
    pub expected_end_ms: i64,
    pub next_checkpoint_ms: Option<i64>,
    pub is_external_lock: bool,
    pub share_summary: String,
    #[serde(default)]
    pub engrossing_bp: u16,
    #[serde(default)]
    pub stimulation_bp: u16,
    #[serde(default)]
    pub energy_delta_per_hour: i32,
    #[serde(default)]
    pub social_delta_per_hour: i32,
    #[serde(default)]
    pub queued_template_id: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorldLifeState {
    pub world_id: String,
    pub current_location_id: String,
    pub presence: Presence,
    pub sleep: SleepState,
    pub energy_bp: u16,
    pub social_battery_bp: u16,
    pub stress_bp: u16,
    #[serde(default)]
    pub hunger_bp: u16,
    #[serde(default)]
    pub last_meal_at_ms: Option<i64>,
    #[serde(default)]
    pub last_meal_dish: Option<String>,
    #[serde(default)]
    pub last_meal_summary: Option<String>,
    pub active_block: Option<ActiveLifeBlock>,
    pub last_block_summary: Option<String>,
    pub last_block_ended_ms: Option<i64>,
    #[serde(default)]
    pub last_template_id: Option<String>,
    pub last_chat_at_ms: Option<i64>,
    #[serde(default)]
    pub idle_until_ms: Option<i64>,
    #[serde(default)]
    pub chat_engaged_until_ms: Option<i64>,
    #[serde(default)]
    pub chat_hold_hard_busy_paused: bool,
    #[serde(default)]
    pub recent_template_ids: Vec<String>,
    #[serde(default)]
    pub last_completed_interruptibility: Option<Interruptibility>,
    #[serde(default)]
    pub group_engaged_until: std::collections::BTreeMap<String, i64>,
    pub last_settled_ms: i64,
    pub state_rev: u64,
}

impl WorldLifeState {
    pub fn initial(now_ms: i64, map: &WorldMapPack, profile: &LifeProfile) -> Self {
        let sleep = SleepState::initial(now_ms, map.tz_offset_ms, &profile.sleep);
        let hunger_bp = compute_hunger_bp(
            now_ms,
            None,
            sleep.last_wake_ms,
            map.tz_offset_ms,
            sleep.phase.is_sleeping_like(),
        );
        Self {
            world_id: map.world_id.clone(),
            current_location_id: profile.home_location_id.clone(),
            presence: Presence::Idle,
            sleep,
            energy_bp: 7500,
            social_battery_bp: 7000,
            stress_bp: 2000,
            hunger_bp,
            last_meal_at_ms: None,
            last_meal_dish: None,
            last_meal_summary: None,
            active_block: None,
            last_block_summary: None,
            last_block_ended_ms: None,
            last_template_id: None,
            last_chat_at_ms: None,
            idle_until_ms: None,
            chat_engaged_until_ms: None,
            chat_hold_hard_busy_paused: false,
            recent_template_ids: Vec::new(),
            last_completed_interruptibility: None,
            group_engaged_until: std::collections::BTreeMap::new(),
            last_settled_ms: now_ms,
            state_rev: 1,
        }
    }

    pub fn is_private_chat_engaged(&self, now_ms: i64) -> bool {
        self.chat_engaged_until_ms.is_some_and(|u| now_ms < u)
    }

    pub fn is_group_chat_engaged(&self, conv: &str, now_ms: i64) -> bool {
        !conv.is_empty()
            && self
                .group_engaged_until
                .get(conv)
                .is_some_and(|&u| now_ms < u)
    }

    pub fn prune_group_engaged(&mut self, now_ms: i64) {
        self.group_engaged_until.retain(|_, &mut u| u > now_ms);
        while self.group_engaged_until.len() > 32 {
            if let Some(oldest_key) = self
                .group_engaged_until
                .iter()
                .min_by_key(|(_, u)| *u)
                .map(|(k, _)| k.clone())
            {
                self.group_engaged_until.remove(&oldest_key);
            } else {
                break;
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CalendarKind {
    Workday,
    Weekend,
    Holiday,
}

impl CalendarKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Workday => "workday",
            Self::Weekend => "weekend",
            Self::Holiday => "holiday",
        }
    }

    pub fn label_zh(&self) -> &'static str {
        match self {
            Self::Workday => "工作日",
            Self::Weekend => "周末",
            Self::Holiday => "节假日",
        }
    }
}

/// Return the UTC epoch milliseconds corresponding to local 00:00:00 of the calendar day
/// containing `now_ms` under fixed timezone offset `tz_offset_ms`.
pub fn local_day_start_ms(now_ms: i64, tz_offset_ms: i64) -> i64 {
    local_day(now_ms, tz_offset_ms)
        .saturating_mul(86_400_000)
        .saturating_sub(tz_offset_ms)
}

/// Format cross-chat recency hint aligned to local calendar day boundaries:
/// - same local day & < 60s -> "刚刚"
/// - same local day & < 60m -> "{m}分钟前"
/// - same local day & >= 60m -> "今天 {HH:MM}（{h}小时前）"
/// - day_diff == 1 -> "昨天 {HH:MM}"
/// - day_diff == 2 -> "前天 {HH:MM}"
/// - day_diff >= 3 -> "{d}天前"
pub fn format_cross_chat_age_hint(now_ms: i64, occurred_at_ms: i64, tz_offset_ms: i64) -> String {
    if occurred_at_ms > now_ms {
        return "刚刚".to_owned();
    }
    let now_day = local_day(now_ms, tz_offset_ms);
    let occ_day = local_day(occurred_at_ms, tz_offset_ms);
    let day_diff = now_day.saturating_sub(occ_day);
    if day_diff < 0 {
        return "刚刚".to_owned();
    }
    let hhmm = crate::life_parity::format_local_hhmm(occurred_at_ms, tz_offset_ms);
    match day_diff {
        0 => {
            let elapsed_ms = now_ms.saturating_sub(occurred_at_ms);
            if elapsed_ms < 60_000 {
                "刚刚".to_owned()
            } else if elapsed_ms < 3_600_000 {
                format!("{}分钟前", elapsed_ms / 60_000)
            } else {
                format!("今天 {hhmm}（{}小时前）", elapsed_ms / 3_600_000)
            }
        }
        1 => format!("昨天 {hhmm}"),
        2 => format!("前天 {hhmm}"),
        d => format!("{d}天前"),
    }
}

/// Howard Hinnant's civil-from-days algorithm (UTC days since 1970-01-01 -> YYYY-MM-DD).
pub fn civil_date_from_days(days_since_epoch: i64) -> (i32, u8, u8) {
    let z = days_since_epoch + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = (y + if m <= 2 { 1 } else { 0 }) as i32;
    (year, m as u8, d as u8)
}

pub fn format_local_iso_date(now_ms: i64, tz_offset_ms: i64) -> String {
    let day = local_day(now_ms, tz_offset_ms);
    let (y, m, d) = civil_date_from_days(day);
    format!("{y:04}-{m:02}-{d:02}")
}

/// Howard Hinnant's days-from-civil algorithm (`YYYY-MM-DD` -> days since 1970-01-01).
/// Strictly validates calendar year/month/day including leap years without panicking.
pub fn parse_local_iso_date_to_day(raw: &str) -> Option<i64> {
    let s = raw.trim();
    if s.len() != 10 {
        return None;
    }
    let mut parts = s.split('-');
    let y_str = parts.next()?;
    let m_str = parts.next()?;
    let d_str = parts.next()?;
    if parts.next().is_some()
        || y_str.len() != 4
        || m_str.len() != 2
        || d_str.len() != 2
        || !y_str.bytes().all(|b| b.is_ascii_digit())
        || !m_str.bytes().all(|b| b.is_ascii_digit())
        || !d_str.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    let year: i32 = y_str.parse().ok()?;
    let month: u8 = m_str.parse().ok()?;
    let day: u8 = d_str.parse().ok()?;
    if !(1970..=2199).contains(&year) || !(1..=12).contains(&month) || day == 0 {
        return None;
    }
    let is_leap = (year % 4 == 0 && year % 100 != 0) || (year % 400 == 0);
    let max_day = match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if is_leap => 29,
        2 => 28,
        _ => return None,
    };
    if day > max_day {
        return None;
    }
    let y = i64::from(year) - i64::from(month <= 2);
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = (y - era * 400) as u64;
    let m_adj = if month > 2 {
        u64::from(month) - 3
    } else {
        u64::from(month) + 9
    };
    let doy = (153 * m_adj + 2) / 5 + u64::from(day) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    Some(era * 146_097 + (doe as i64) - 719_468)
}

/// 0=Mon .. 6=Sun (1970-01-01 was Thursday = 3).
pub fn local_weekday_mon0(now_ms: i64, tz_offset_ms: i64) -> u8 {
    let day = local_day(now_ms, tz_offset_ms);
    (day + 3).rem_euclid(7) as u8
}

pub fn classify_calendar_day(
    now_ms: i64,
    tz_offset_ms: i64,
    holiday_dates: &[String],
    workday_override_dates: &[String],
) -> CalendarKind {
    let iso = format_local_iso_date(now_ms, tz_offset_ms);
    if holiday_dates.iter().any(|d| d.trim() == iso) {
        return CalendarKind::Holiday;
    }
    if workday_override_dates.iter().any(|d| d.trim() == iso) {
        return CalendarKind::Workday;
    }
    let wd = local_weekday_mon0(now_ms, tz_offset_ms);
    if wd >= 5 {
        CalendarKind::Weekend
    } else {
        CalendarKind::Workday
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExternalWeatherSnapshot {
    pub anchor_label: String,
    pub source: String,
    pub weather_code: u16,
    pub condition_label: String,
    pub is_rain_or_snow: bool,
    pub temp_c_tenths: i16,
    pub sunrise_hour: u8,
    pub sunset_hour: u8,
    pub fetched_at_ms: i64,
    pub valid_until_ms: i64,
}

impl ExternalWeatherSnapshot {
    pub fn format_label(&self) -> String {
        let temp = (self.temp_c_tenths as f32) / 10.0;
        let prefix = self.anchor_label.trim();
        if prefix.is_empty() {
            format!("{} {:.0}°C", self.condition_label, temp.round())
        } else {
            format!("{prefix} · {} {:.0}°C", self.condition_label, temp.round())
        }
    }
}

pub fn wmo_weather_info(code: u16) -> (&'static str, bool) {
    match code {
        0 => ("晴", false),
        1 | 2 => ("少云", false),
        3 => ("阴", false),
        45 | 48 => ("有雾", false),
        51 | 53 | 55 | 56 | 57 => ("毛毛雨", true),
        61 | 63 | 66 => ("小雨", true),
        65 | 67 => ("大雨", true),
        71 | 73 | 75 | 77 | 85 | 86 => ("降雪", true),
        80..=82 => ("阵雨", true),
        95 | 96 | 99 => ("雷阵雨", true),
        _ => ("多云", false),
    }
}

/// Deterministic offline fallback weather derived from local day, month, and latitude.
pub fn deterministic_fallback_weather(
    now_ms: i64,
    tz_offset_ms: i64,
    anchor_label: &str,
    lat: f64,
    seed: &str,
) -> ExternalWeatherSnapshot {
    let day = local_day(now_ms, tz_offset_ms);
    let (_, month, _) = civil_date_from_days(day);
    let northern = lat >= 0.0;
    let seasonal_month = if northern {
        month
    } else {
        ((month + 5) % 12) + 1
    };
    let base_temp_c: i16 = match seasonal_month {
        12 | 1 | 2 => 70, // ~7.0 C
        3..=5 => 170,     // ~17.0 C
        6..=8 => 290,     // ~29.0 C
        _ => 185,         // ~18.5 C
    };
    let delta = deterministic_range_i64(seed, "fallback_temp", day, -45, 45) as i16;
    let roll = deterministic_bp(seed, "fallback_wmo", day);
    let code = if roll < 3800 {
        0
    } else if roll < 6800 {
        2
    } else if roll < 8200 {
        3
    } else if roll < 9400 {
        61
    } else {
        80
    };
    let (label, rain) = wmo_weather_info(code);
    ExternalWeatherSnapshot {
        anchor_label: anchor_label.trim().to_owned(),
        source: "deterministic_fallback".into(),
        weather_code: code,
        condition_label: label.into(),
        is_rain_or_snow: rain,
        temp_c_tenths: base_temp_c + delta,
        sunrise_hour: if (4..=9).contains(&seasonal_month) {
            6
        } else {
            7
        },
        sunset_hour: if (4..=9).contains(&seasonal_month) {
            19
        } else {
            17
        },
        fetched_at_ms: now_ms,
        valid_until_ms: now_ms.saturating_add(30 * MIN_MS),
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorldLifeTransition {
    pub kind: String,
    pub occurred_at_ms: i64,
    pub detail: String,
    pub location_id: String,
    pub release_deferred_sleep: bool,
    pub release_deferred_busy: bool,
    pub is_meal: bool,
    pub block_id: Option<String>,
    pub hunger_before_bp: Option<u16>,
}

pub fn active_block_is_meal(block: &ActiveLifeBlock, profile: &LifeProfile) -> bool {
    if let Some(tid) = block.template_id.as_deref()
        && let Some(tpl) = profile.activities.iter().find(|a| a.id == tid)
    {
        return is_meal_affordance(&tpl.affordance, Some(&tpl.id));
    }
    is_meal_affordance("", block.template_id.as_deref())
}

fn sync_presence(state: &mut WorldLifeState) {
    state.presence = if state.sleep.phase.is_sleeping_like() {
        Presence::Sleeping
    } else if let Some(b) = &state.active_block {
        match b.interruptibility {
            Interruptibility::Asleep => Presence::Sleeping,
            Interruptibility::HardBusy => {
                if !b.is_external_lock
                    && state.chat_hold_hard_busy_paused
                    && state.is_private_chat_engaged(state.last_settled_ms)
                {
                    Presence::Idle
                } else {
                    Presence::Focused
                }
            }
            Interruptibility::SoftBusy => Presence::Interruptible,
            Interruptibility::Free => {
                if matches!(
                    state.sleep.phase,
                    SleepPhase::Drowsy
                        | SleepPhase::Insomnia
                        | SleepPhase::WakingUp
                        | SleepPhase::MidnightWake
                ) {
                    Presence::Interruptible
                } else {
                    Presence::Idle
                }
            }
        }
    } else if matches!(
        state.sleep.phase,
        SleepPhase::Drowsy | SleepPhase::Insomnia | SleepPhase::WakingUp | SleepPhase::MidnightWake
    ) {
        Presence::Interruptible
    } else {
        Presence::Idle
    };
}

/// Advance the world life state deterministically up to `now_ms`.
pub fn step_world_life(
    prev: &WorldLifeState,
    map: &WorldMapPack,
    profile: &LifeProfile,
    weather: Option<&ExternalWeatherSnapshot>,
    calendar: CalendarKind,
    now_ms: i64,
    seed: &str,
) -> (WorldLifeState, Vec<WorldLifeTransition>) {
    let mut state = prev.clone();
    let mut transitions = Vec::new();
    if now_ms <= state.last_settled_ms {
        sync_presence(&mut state);
        return (state, transitions);
    }

    let mut cursor = state.last_settled_ms;
    let is_weekend_or_holiday = calendar != CalendarKind::Workday;

    // Limit total iterations in case of extreme virtual clock jumps (up to ~30 days).
    let mut guard = 0usize;
    while cursor < now_ms && guard < 10_000 {
        guard += 1;
        let next_tick = (cursor + MAX_STEP_MS).min(now_ms);
        let dt_ms = next_tick - cursor;
        let dt_hours = (dt_ms as f64) / (HOUR_MS as f64);

        // 0. Expire finished chat engagement / idle gap windows.
        if state.chat_engaged_until_ms.is_some_and(|u| next_tick >= u) {
            state.chat_engaged_until_ms = None;
            state.chat_hold_hard_busy_paused = false;
        }
        if state.idle_until_ms.is_some_and(|u| next_tick >= u) {
            state.idle_until_ms = None;
        }
        state.prune_group_engaged(next_tick);

        // 1. Settle current activity energy/social delta & finish if reached expected_end_ms.
        let mut finished_block: Option<ActiveLifeBlock> = None;
        let mut checkpoint_hit: Option<(String, String, bool)> = None;
        let paused_for_chat = state.chat_hold_hard_busy_paused
            && state.is_private_chat_engaged(next_tick)
            && state.active_block.as_ref().is_some_and(|b| {
                !b.is_external_lock && b.interruptibility == Interruptibility::HardBusy
            });
        if let Some(block) = &mut state.active_block {
            if paused_for_chat {
                // Smoothly pause internal HardBusy while private chat is actively engaged.
                block.expected_end_ms = block.expected_end_ms.saturating_add(dt_ms);
                if let Some(cp) = block.next_checkpoint_ms {
                    block.next_checkpoint_ms = Some(cp.saturating_add(dt_ms));
                }
            } else {
                if !block.is_external_lock {
                    let e_delta = (block.energy_delta_per_hour as f64 * dt_hours).round() as i32;
                    let s_delta = (block.social_delta_per_hour as f64 * dt_hours).round() as i32;
                    state.energy_bp =
                        (i32::from(state.energy_bp) + e_delta).clamp(0, 10_000) as u16;
                    state.social_battery_bp =
                        (i32::from(state.social_battery_bp) + s_delta).clamp(0, 10_000) as u16;
                }
                if let Some(cp) = block.next_checkpoint_ms
                    && next_tick >= cp
                {
                    let interval = block
                        .template_id
                        .as_deref()
                        .and_then(|tid| profile.activities.iter().find(|a| a.id == tid))
                        .and_then(|t| t.checkpoint_ms);
                    block.next_checkpoint_ms = interval
                        .map(|iv| cp.saturating_add(iv))
                        .filter(|&nxt| nxt < block.expected_end_ms);
                    if block.interruptibility == Interruptibility::HardBusy {
                        checkpoint_hit = Some((block.block_id.clone(), block.title.clone(), true));
                    }
                }
                if !block.is_external_lock && next_tick >= block.expected_end_ms {
                    finished_block = state.active_block.take();
                }
            }
        }
        if let Some((bid, title, release_busy)) = checkpoint_hit {
            transitions.push(WorldLifeTransition {
                kind: "life_block_checkpoint".into(),
                occurred_at_ms: next_tick,
                detail: format!("「{title}」中场抬头看了一眼手机"),
                location_id: state.current_location_id.clone(),
                release_deferred_sleep: false,
                release_deferred_busy: release_busy,
                is_meal: false,
                block_id: Some(bid),
                hunger_before_bp: None,
            });
        }

        if let Some(done) = finished_block {
            if let Some(target_loc) = done.target_location_id.clone() {
                // Completed a Moving block: arrive at target_location_id.
                state.current_location_id = target_loc.clone();
                let loc_name = find_location(map, &target_loc)
                    .map(|l| l.name.as_str())
                    .unwrap_or(&target_loc);
                transitions.push(WorldLifeTransition {
                    kind: "location_arrived".into(),
                    occurred_at_ms: next_tick,
                    detail: format!("到达 {loc_name}"),
                    location_id: target_loc.clone(),
                    release_deferred_sleep: false,
                    release_deferred_busy: done.interruptibility == Interruptibility::HardBusy,
                    is_meal: false,
                    block_id: None,
                    hunger_before_bp: None,
                });
                // Start the queued activity template immediately upon arrival if awake.
                if let Some(qtid) = done.queued_template_id
                    && !state.sleep.phase.is_sleeping_like()
                    && let Some(tpl) = profile.activities.iter().find(|a| a.id == qtid)
                {
                    let block = build_activity_block(tpl, &target_loc, next_tick, seed);
                    let is_meal = is_meal_affordance(&tpl.affordance, Some(&tpl.id));
                    let hunger_before = if is_meal {
                        let hb = state.hunger_bp;
                        state.hunger_bp = 0;
                        state.last_meal_at_ms = Some(next_tick);
                        Some(hb)
                    } else {
                        None
                    };
                    transitions.push(WorldLifeTransition {
                        kind: "life_block_started".into(),
                        occurred_at_ms: next_tick,
                        detail: format!("在{loc_name}开始「{}」", block.title),
                        location_id: target_loc.clone(),
                        release_deferred_sleep: false,
                        release_deferred_busy: false,
                        is_meal,
                        block_id: Some(block.block_id.clone()),
                        hunger_before_bp: hunger_before,
                    });
                    state.active_block = Some(block);
                }
            } else {
                let loc_name = find_location(map, &done.location_id)
                    .map(|l| l.name.as_str())
                    .unwrap_or(&done.location_id);
                let is_meal = active_block_is_meal(&done, profile);
                if is_meal {
                    state.last_meal_at_ms = Some(next_tick);
                    state.hunger_bp = 0;
                }
                let sum = if done.share_summary.trim().is_empty() {
                    format!("在{loc_name}结束了「{}」", done.title)
                } else {
                    done.share_summary.clone()
                };
                state.last_block_summary = Some(sum.clone());
                state.last_block_ended_ms = Some(next_tick);
                state.last_completed_interruptibility = Some(done.interruptibility);
                state.chat_hold_hard_busy_paused = false;
                if let Some(tid) = done.template_id.clone() {
                    state.last_template_id = Some(tid.clone());
                    state.recent_template_ids.retain(|x| x != &tid);
                    state.recent_template_ids.push(tid);
                    if state.recent_template_ids.len() > 3 {
                        let excess = state.recent_template_ids.len() - 3;
                        state.recent_template_ids.drain(0..excess);
                    }
                }
                if !state.sleep.phase.is_sleeping_like() {
                    let gap_bounds = match done.interruptibility {
                        Interruptibility::HardBusy => Some((15 * MIN_MS, 30 * MIN_MS)),
                        Interruptibility::SoftBusy => Some((10 * MIN_MS, 20 * MIN_MS)),
                        Interruptibility::Free => Some((5 * MIN_MS, 10 * MIN_MS)),
                        Interruptibility::Asleep => None,
                    };
                    if let Some((gmin, gmax)) = gap_bounds {
                        let bucket = next_tick / (5 * MIN_MS);
                        let gap_ms = deterministic_range_i64(seed, "idle_gap", bucket, gmin, gmax);
                        state.idle_until_ms = Some(next_tick.saturating_add(gap_ms));
                    }
                }
                transitions.push(WorldLifeTransition {
                    kind: "life_block_completed".into(),
                    occurred_at_ms: next_tick,
                    detail: sum,
                    location_id: state.current_location_id.clone(),
                    release_deferred_sleep: false,
                    release_deferred_busy: done.interruptibility == Interruptibility::HardBusy,
                    is_meal,
                    block_id: Some(done.block_id.clone()),
                    hunger_before_bp: None,
                });
            }
        }

        // 1b. Update physiological hunger curve.
        let eating_now = state
            .active_block
            .as_ref()
            .is_some_and(|b| active_block_is_meal(b, profile));
        if eating_now {
            state.hunger_bp = 0;
            state.last_meal_at_ms = Some(next_tick);
        } else {
            state.hunger_bp = compute_hunger_bp(
                next_tick,
                state.last_meal_at_ms,
                state.sleep.last_wake_ms,
                map.tz_offset_ms,
                state.sleep.phase.is_sleeping_like(),
            );
        }

        // 2. Step physiological sleep model.
        let (is_hard_busy, active_engrossing_bp, active_stimulation_bp, is_external_lock) =
            match &state.active_block {
                Some(b) => (
                    b.interruptibility == Interruptibility::HardBusy,
                    b.engrossing_bp,
                    b.stimulation_bp,
                    b.is_external_lock,
                ),
                None => (false, 0, 1200, false),
            };
        let recent_chat_active = state
            .last_chat_at_ms
            .is_some_and(|t| next_tick.saturating_sub(t) <= 15 * MIN_MS);
        let at_home = state.current_location_id == profile.home_location_id
            || state.current_location_id == profile.sleep_location_id
            || find_location(map, &state.current_location_id).is_some_and(|l| l.zone == "home");
        let sleep_ctx = SleepStepContext {
            now_ms: next_tick,
            dt_ms,
            tz_offset_ms: map.tz_offset_ms,
            is_weekend_or_holiday,
            is_hard_busy,
            active_engrossing_bp,
            active_stimulation_bp,
            is_external_lock,
            at_sleep_location: state.current_location_id == profile.sleep_location_id,
            at_home,
            stress_bp: state.stress_bp,
            recent_chat_active,
        };
        let mut stress_val = state.stress_bp;
        let mut energy_val = state.energy_bp;
        let sleep_events = step_sleep_model(
            &mut state.sleep,
            &mut energy_val,
            &mut stress_val,
            &profile.sleep,
            &sleep_ctx,
            seed,
        );
        state.energy_bp = energy_val;
        state.stress_bp = stress_val;
        for se in sleep_events {
            transitions.push(WorldLifeTransition {
                kind: se.kind,
                occurred_at_ms: se.occurred_at_ms,
                detail: se.detail,
                location_id: state.current_location_id.clone(),
                release_deferred_sleep: se.woke_from_sleep,
                release_deferred_busy: false,
                is_meal: false,
                block_id: None,
                hunger_before_bp: None,
            });
        }

        // 3. If drowsy/staying_up needs to go to bed and isn't at sleep_location_id, head home.
        if matches!(
            state.sleep.phase,
            SleepPhase::Drowsy | SleepPhase::StayingUp
        ) && state.active_block.is_none()
            && state.current_location_id != profile.sleep_location_id
        {
            if let Some((_, travel_ms, fric)) =
                shortest_path(map, &state.current_location_id, &profile.sleep_location_id)
            {
                let move_block = build_moving_block(
                    map,
                    &state.current_location_id,
                    &profile.sleep_location_id,
                    travel_ms.max(MIN_MS),
                    fric,
                    None,
                    next_tick,
                );
                state.active_block = Some(move_block);
            } else {
                state.current_location_id = profile.sleep_location_id.clone();
            }
        } else if state.sleep.phase.is_sleeping_like()
            && state
                .active_block
                .as_ref()
                .is_none_or(|b| !b.is_external_lock)
        {
            // Clear internal daytime activity once asleep.
            state.active_block = None;
        } else if matches!(state.sleep.phase, SleepPhase::Awake | SleepPhase::Drowsy)
            && state.active_block.is_none()
            && !state.idle_until_ms.is_some_and(|u| next_tick < u)
            && !state.is_private_chat_engaged(next_tick)
        {
            // 4. Autonomously select the next realistic activity & destination.
            if let Some((tpl, dest_loc)) =
                pick_next_activity(&state, map, profile, weather, calendar, next_tick, seed)
            {
                if dest_loc.id != state.current_location_id {
                    if let Some((_, travel_ms, fric)) =
                        shortest_path(map, &state.current_location_id, &dest_loc.id)
                    {
                        let move_block = build_moving_block(
                            map,
                            &state.current_location_id,
                            &dest_loc.id,
                            travel_ms.max(MIN_MS),
                            fric,
                            Some(tpl.id.clone()),
                            next_tick,
                        );
                        transitions.push(WorldLifeTransition {
                            kind: "location_moving".into(),
                            occurred_at_ms: next_tick,
                            detail: format!("动身前往{}", dest_loc.name),
                            location_id: state.current_location_id.clone(),
                            release_deferred_sleep: false,
                            release_deferred_busy: false,
                            is_meal: false,
                            block_id: None,
                            hunger_before_bp: None,
                        });
                        state.active_block = Some(move_block);
                    }
                } else {
                    let block = build_activity_block(tpl, &dest_loc.id, next_tick, seed);
                    let is_meal = is_meal_affordance(&tpl.affordance, Some(&tpl.id));
                    let hunger_before = if is_meal {
                        let hb = state.hunger_bp;
                        state.hunger_bp = 0;
                        state.last_meal_at_ms = Some(next_tick);
                        Some(hb)
                    } else {
                        None
                    };
                    transitions.push(WorldLifeTransition {
                        kind: "life_block_started".into(),
                        occurred_at_ms: next_tick,
                        detail: format!("在{}开始「{}」", dest_loc.name, block.title),
                        location_id: dest_loc.id.clone(),
                        release_deferred_sleep: false,
                        release_deferred_busy: false,
                        is_meal,
                        block_id: Some(block.block_id.clone()),
                        hunger_before_bp: hunger_before,
                    });
                    state.active_block = Some(block);
                }
            }
        }

        cursor = next_tick;
    }

    state.last_settled_ms = now_ms;
    state.state_rev = state.state_rev.saturating_add(1);
    sync_presence(&mut state);
    (state, transitions)
}

fn build_moving_block(
    map: &WorldMapPack,
    from: &str,
    to: &str,
    travel_ms: i64,
    friction: ReplyFriction,
    queued_template_id: Option<String>,
    now_ms: i64,
) -> ActiveLifeBlock {
    let to_name = find_location(map, to)
        .map(|l| l.name.as_str())
        .unwrap_or(to);
    let interruptibility = match friction {
        ReplyFriction::High | ReplyFriction::Medium => Interruptibility::SoftBusy,
        ReplyFriction::Low => Interruptibility::Free,
    };
    ActiveLifeBlock {
        block_id: format!("move:{from}:{to}:{now_ms}"),
        template_id: None,
        title: format!("去{to_name}的路上"),
        location_id: from.to_owned(),
        target_location_id: Some(to.to_owned()),
        interruptibility,
        started_at_ms: now_ms,
        expected_end_ms: now_ms.saturating_add(travel_ms),
        next_checkpoint_ms: None,
        is_external_lock: false,
        share_summary: format!("在去{to_name}的路上"),
        engrossing_bp: 1500,
        stimulation_bp: 2000,
        energy_delta_per_hour: -400,
        social_delta_per_hour: 0,
        queued_template_id,
    }
}

fn build_activity_block(
    tpl: &ActivityTemplate,
    location_id: &str,
    now_ms: i64,
    seed: &str,
) -> ActiveLifeBlock {
    let bucket = now_ms / (15 * MIN_MS);
    let dur = deterministic_range_i64(
        seed,
        &format!("act_dur:{}", tpl.id),
        bucket,
        tpl.min_duration_ms,
        tpl.max_duration_ms,
    );
    let next_cp = tpl
        .checkpoint_ms
        .map(|iv| now_ms.saturating_add(iv))
        .filter(|&cp| cp < now_ms.saturating_add(dur));
    ActiveLifeBlock {
        block_id: format!("act:{}:{now_ms}", tpl.id),
        template_id: Some(tpl.id.clone()),
        title: tpl.title.clone(),
        location_id: location_id.to_owned(),
        target_location_id: None,
        interruptibility: tpl.interruptibility,
        started_at_ms: now_ms,
        expected_end_ms: now_ms.saturating_add(dur),
        next_checkpoint_ms: next_cp,
        is_external_lock: false,
        share_summary: if tpl.share_summary.trim().is_empty() {
            tpl.title.clone()
        } else {
            tpl.share_summary.clone()
        },
        engrossing_bp: tpl.engrossing_bp,
        stimulation_bp: tpl.stimulation_bp,
        energy_delta_per_hour: tpl.energy_delta_per_hour,
        social_delta_per_hour: tpl.social_delta_per_hour,
        queued_template_id: None,
    }
}

fn pick_next_activity<'a>(
    state: &WorldLifeState,
    map: &'a WorldMapPack,
    profile: &'a LifeProfile,
    weather: Option<&ExternalWeatherSnapshot>,
    calendar: CalendarKind,
    now_ms: i64,
    seed: &str,
) -> Option<(&'a ActivityTemplate, &'a LocationNode)> {
    let hour = local_hour(now_ms, map.tz_offset_ms);
    let rain = weather.is_some_and(|w| w.is_rain_or_snow);
    let mut tpl_candidates: Vec<(&'a ActivityTemplate, Vec<&'a LocationNode>, u64)> = Vec::new();

    // Stage 1: Gather valid locations per template so each template competes ONCE regardless of
    // how many map locations support its affordance (prevents multi-location weight amplification).
    for tpl in &profile.activities {
        if tpl.weekend_only && calendar == CalendarKind::Workday {
            continue;
        }
        // Drowsy state prefers staying at home / low-energy activities.
        if state.sleep.phase == SleepPhase::Drowsy && tpl.energy_delta_per_hour < -800 {
            continue;
        }
        let mut valid_locs: Vec<&'a LocationNode> = Vec::new();
        for loc in &map.locations {
            if !loc.affordances.iter().any(|a| a == &tpl.affordance) {
                continue;
            }
            if !is_location_open(loc, hour) {
                continue;
            }
            if tpl.indoor_only && !loc.indoor {
                continue;
            }
            if state.sleep.phase == SleepPhase::Drowsy && loc.zone != "home" {
                continue;
            }
            if shortest_path(map, &state.current_location_id, &loc.id).is_none() {
                continue;
            }
            valid_locs.push(loc);
        }
        if valid_locs.is_empty() {
            continue;
        }

        let mut w = u64::from(tpl.weight).max(1) * 10;
        let is_meal = is_meal_affordance(&tpl.affordance, Some(&tpl.id));
        if is_meal && state.hunger_bp < 2500 {
            // When already full, suppress meal strongly and do not apply meal-hour boost.
            w = (w / 20).max(1);
        } else if tpl.preferred_hours.is_empty() {
            w *= 2;
        } else if tpl.preferred_hours.contains(&hour) {
            w *= 3;
        } else {
            // Off-hour suppression (9x contrast vs preferred hour) prevents daytime showers.
            w = (w / 3).max(1);
        }
        if rain {
            if tpl.avoid_rain || valid_locs.iter().all(|l| !l.indoor) {
                w = (w / 5).max(1);
            } else if tpl.indoor_only {
                w = (w * 3) / 2;
            }
        }
        if state.last_template_id.as_deref() == Some(tpl.id.as_str()) {
            w = (w / 6).max(1);
        } else if state.recent_template_ids.iter().any(|id| id == &tpl.id) {
            w = (w / 3).max(1);
        }
        if state.energy_bp < 3500 && tpl.energy_delta_per_hour > 0 {
            w *= 2;
        }
        if is_meal {
            if state.hunger_bp >= 8000 {
                w *= 6;
            } else if state.hunger_bp >= 6000 {
                w *= 4;
            }
        }
        tpl_candidates.push((tpl, valid_locs, w));
    }

    if tpl_candidates.is_empty() {
        return None;
    }

    // Prevent back-to-back HardBusy blocks whenever at least one non-HardBusy candidate exists.
    if state.last_completed_interruptibility == Some(Interruptibility::HardBusy)
        && tpl_candidates
            .iter()
            .any(|(tpl, _, _)| tpl.interruptibility != Interruptibility::HardBusy)
    {
        tpl_candidates.retain(|(tpl, _, _)| tpl.interruptibility != Interruptibility::HardBusy);
    }

    let total: u64 = tpl_candidates.iter().map(|(_, _, w)| *w).sum();
    if total == 0 {
        return None;
    }
    let bucket = now_ms / (15 * MIN_MS);
    let mut pick = deterministic_u64(seed, "pick_activity", bucket) % total;
    let mut chosen: Option<(&'a ActivityTemplate, Vec<&'a LocationNode>)> = None;
    for (tpl, locs, w) in tpl_candidates {
        if pick < w {
            chosen = Some((tpl, locs));
            break;
        }
        pick -= w;
    }
    let (tpl, locs) = chosen?;

    // Stage 2: Choose the most natural location among the chosen template's valid locations.
    let mut loc_weighted: Vec<(&'a LocationNode, u64)> = Vec::with_capacity(locs.len());
    for loc in locs {
        let mut lw: u64 = 10;
        if loc.id == state.current_location_id {
            lw *= 3;
        } else if let Some((_, travel_ms, _)) =
            shortest_path(map, &state.current_location_id, &loc.id)
            && travel_ms <= 5 * MIN_MS
        {
            lw *= 2;
        }
        if rain && loc.indoor {
            lw *= 3;
        }
        loc_weighted.push((loc, lw));
    }
    let loc_total: u64 = loc_weighted.iter().map(|(_, w)| *w).sum();
    if loc_total == 0 {
        return None;
    }
    let mut lpick = deterministic_u64(seed, "pick_activity_loc", bucket) % loc_total;
    for (loc, lw) in loc_weighted {
        if lpick < lw {
            return Some((tpl, loc));
        }
        lpick -= lw;
    }
    None
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InterruptionKind {
    WokenFromSleep,
    PulledFromHardBusy,
    PulledFromSoftBusy,
}

impl InterruptionKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::WokenFromSleep => "woken_from_sleep",
            Self::PulledFromHardBusy => "pulled_from_hard_busy",
            Self::PulledFromSoftBusy => "pulled_from_soft_busy",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum PresenceDelayVerdict {
    Immediate,
    DeferUntil {
        until_ms: i64,
        reason_code: String,
        activity_summary: String,
    },
    InterruptNow {
        kind: InterruptionKind,
        reason_code: String,
        interruption_note: String,
    },
}

#[derive(Clone, Debug)]
pub struct PresenceDelayInput<'a> {
    pub now_ms: i64,
    pub conversation: &'a str,
    pub audience_kind: &'a str, // "private" | "group"
    pub relationship_tier: RelationshipTier,
    pub is_owner: bool,
    pub is_command: bool,
    pub text: &'a str,
    pub recent_pending_count: usize,
    pub recent_has_urgent_signal: bool,
    pub last_interrupt_at_ms: Option<i64>,
    pub seed: &'a str,
}

pub fn has_urgent_signal(text: &str) -> bool {
    let t = text.trim();
    if t.is_empty() {
        return false;
    }
    const MARKERS: &[&str] = &[
        "急",
        "紧急",
        "急事",
        "快看",
        "出事",
        "救命",
        "帮个忙",
        "在吗",
        "醒醒",
        "快回",
        "赶紧",
        "马上",
        "??",
        "？？",
        "!!",
        "！！",
    ];
    MARKERS.iter().any(|m| t.contains(m))
}

/// Evaluate whether an inbound message should be processed immediately, deferred until the
/// current sleep/activity boundary, or allowed to interrupt due to repeated urgent signals
/// from a close/owner contact.
pub fn evaluate_presence_delay(
    cfg: &WorldLifeConfig,
    state: &WorldLifeState,
    map: &WorldMapPack,
    input: &PresenceDelayInput<'_>,
) -> PresenceDelayVerdict {
    if !cfg.enabled || !cfg.presence_delay_enabled || input.is_command {
        return PresenceDelayVerdict::Immediate;
    }

    let now = input.now_ms;
    let is_sleeping = state.sleep.phase.is_sleeping_like();
    let private_engaged = input.audience_kind == "private" && state.is_private_chat_engaged(now);
    let group_engaged =
        input.audience_kind == "group" && state.is_group_chat_engaged(input.conversation, now);
    let is_hard_busy_effective = state.active_block.as_ref().is_some_and(|b| {
        b.interruptibility == Interruptibility::HardBusy
            && !(private_engaged && !b.is_external_lock && state.chat_hold_hard_busy_paused)
    });

    // 1. Check W3: limited urgent interruption from close/owner contact during Sleeping or HardBusy.
    if (is_sleeping || is_hard_busy_effective)
        && cfg.allow_close_urgent_interrupt
        && input.audience_kind == "private"
        && (input.relationship_tier == RelationshipTier::Close || input.is_owner)
    {
        let cooldown_ok = input
            .last_interrupt_at_ms
            .is_none_or(|last| now.saturating_sub(last) >= cfg.urgent_interrupt_cooldown_ms);
        let urgent_now = input.recent_has_urgent_signal || has_urgent_signal(input.text);
        let hit_threshold = input.recent_pending_count >= cfg.urgent_interrupt_min_messages
            && (urgent_now || input.recent_pending_count > cfg.urgent_interrupt_min_messages);
        if cooldown_ok && hit_threshold {
            if is_sleeping {
                return PresenceDelayVerdict::InterruptNow {
                    kind: InterruptionKind::WokenFromSleep,
                    reason_code: "urgent_close_interrupt".into(),
                    interruption_note: "你本来已经睡着了，被对方连续急切发来的消息吵醒迷迷糊糊看了一眼手机，可以自然带一点刚被吵醒或还没完全清醒的真实反应".into(),
                };
            }
            let act_title = state
                .active_block
                .as_ref()
                .map(|b| b.title.as_str())
                .unwrap_or("手头的事");
            return PresenceDelayVerdict::InterruptNow {
                kind: InterruptionKind::PulledFromHardBusy,
                reason_code: "urgent_close_interrupt".into(),
                interruption_note: format!(
                    "你本来正全神贯注在「{act_title}」，因为对方连发急切消息特意切出来回一句，可以自然带一点刚被打断的感觉"
                ),
            };
        }
    }

    // 2. Sleeping / Nap / TryingToSleep: defer until planned wake + wake buffer.
    if is_sleeping {
        let wake = state
            .sleep
            .planned_wake_ms
            .unwrap_or_else(|| now.saturating_add(30 * MIN_MS))
            .saturating_add(5 * MIN_MS);
        let until = wake
            .min(now.saturating_add(cfg.sleep_max_defer_ms))
            .max(now + MIN_MS);
        let summary = if state.sleep.phase == SleepPhase::Nap {
            "正在午睡小憩".into()
        } else {
            "正在睡觉".into()
        };
        return PresenceDelayVerdict::DeferUntil {
            until_ms: until,
            reason_code: "asleep".into(),
            activity_summary: summary,
        };
    }

    // 3. WakingUp buffer: hold briefly until buffer clears so replies don't fire on exact alarm ms.
    if state.sleep.phase == SleepPhase::WakingUp
        && let Some(buf_until) = state.sleep.wake_buffer_until_ms
        && buf_until > now
    {
        return PresenceDelayVerdict::DeferUntil {
            until_ms: buf_until,
            reason_code: "waking_buffer".into(),
            activity_summary: "刚睡醒还在迷糊缓冲".into(),
        };
    }

    // 4. Insomnia / MidnightWake: brief peek delay (20..=90s) with natural context.
    if matches!(
        state.sleep.phase,
        SleepPhase::Insomnia | SleepPhase::MidnightWake
    ) {
        let note = if state.sleep.phase == SleepPhase::Insomnia {
            "你夜里躺下有点失眠睡不着，顺手拿手机看到了这条消息".into()
        } else {
            "你半夜刚醒了一下，顺手瞄到手机消息".into()
        };
        return PresenceDelayVerdict::InterruptNow {
            kind: InterruptionKind::WokenFromSleep,
            reason_code: "insomnia_peek".into(),
            interruption_note: note,
        };
    }

    // 4b. Active chat ("phone-in-hand") pass-through:
    // - Private engaged: bypass SoftBusy / Moving / Drowsy / high-friction location and
    //   paused internal HardBusy (external locks and un-paused HardBusy still defer).
    // - Group engaged: bypass SoftBusy / Moving / Drowsy within this group only (never HardBusy).
    let block_is_asleep = state
        .active_block
        .as_ref()
        .is_some_and(|b| b.interruptibility == Interruptibility::Asleep);
    if !block_is_asleep {
        if private_engaged && !is_hard_busy_effective {
            return PresenceDelayVerdict::Immediate;
        }
        if group_engaged
            && state
                .active_block
                .as_ref()
                .is_none_or(|b| b.interruptibility != Interruptibility::HardBusy)
        {
            return PresenceDelayVerdict::Immediate;
        }
    }

    // 5. Active block (HardBusy / Moving / SoftBusy).
    if let Some(block) = &state.active_block {
        match block.interruptibility {
            Interruptibility::HardBusy => {
                let target = block.next_checkpoint_ms.unwrap_or(block.expected_end_ms);
                let until = target
                    .min(now.saturating_add(cfg.hard_busy_max_defer_ms))
                    .max(now + MIN_MS);
                let reason_code = if block.target_location_id.is_some() {
                    "moving"
                } else {
                    "hard_busy"
                };
                return PresenceDelayVerdict::DeferUntil {
                    until_ms: until,
                    reason_code: reason_code.into(),
                    activity_summary: block.share_summary.clone(),
                };
            }
            Interruptibility::SoftBusy => {
                let bucket = now / (2 * MIN_MS);
                let delay = deterministic_range_i64(
                    input.seed,
                    "soft_busy_delay",
                    bucket,
                    cfg.soft_busy_delay_min_ms,
                    cfg.soft_busy_delay_max_ms,
                );
                let until = now
                    .saturating_add(delay)
                    .min(block.expected_end_ms.max(now + 10_000));
                if until > now {
                    let reason_code = if block.target_location_id.is_some() {
                        "moving"
                    } else {
                        "soft_busy"
                    };
                    return PresenceDelayVerdict::DeferUntil {
                        until_ms: until,
                        reason_code: reason_code.into(),
                        activity_summary: block.share_summary.clone(),
                    };
                }
            }
            Interruptibility::Asleep => {
                return PresenceDelayVerdict::DeferUntil {
                    until_ms: now.saturating_add(30 * MIN_MS),
                    reason_code: "asleep".into(),
                    activity_summary: "正在睡觉".into(),
                };
            }
            Interruptibility::Free => {}
        }
    }

    // 6. Location friction or Drowsy slight delay.
    let loc_friction = find_location(map, &state.current_location_id)
        .map(|l| l.reply_friction)
        .unwrap_or(ReplyFriction::Low);
    if state.sleep.phase == SleepPhase::Drowsy && cfg.drowsy_delay_ms > 0 {
        return PresenceDelayVerdict::DeferUntil {
            until_ms: now.saturating_add(cfg.drowsy_delay_ms),
            reason_code: "drowsy".into(),
            activity_summary: "有点犯困反应慢了些".into(),
        };
    }
    if loc_friction == ReplyFriction::High && cfg.soft_busy_delay_min_ms > 0 {
        return PresenceDelayVerdict::DeferUntil {
            until_ms: now.saturating_add(cfg.soft_busy_delay_min_ms),
            reason_code: "soft_busy".into(),
            activity_summary: "当下所在地方不太方便立刻回消息".into(),
        };
    }

    PresenceDelayVerdict::Immediate
}

/// Suppress open-floor group natural join when sleeping, hard busy, or socially drained.
pub fn should_suppress_group_natural_join_by_life(state: &WorldLifeState) -> bool {
    if state.sleep.phase.is_sleeping_like() || state.sleep.phase == SleepPhase::WakingUp {
        return true;
    }
    if state
        .active_block
        .as_ref()
        .is_some_and(|b| b.interruptibility == Interruptibility::HardBusy)
    {
        return true;
    }
    state.social_battery_bp < 2000
}

/// Deterministic detector for short natural conversation-closing acknowledgements in private chat
/// (e.g. "晚安", "好嘞", "行那我先忙了", "👌", "哈哈"). Never matches questions or slash commands.
pub fn is_natural_closing_message(text: &str) -> bool {
    let t = text.trim();
    if t.is_empty() || t.starts_with('/') || t.contains('?') || t.contains('？') {
        return false;
    }
    if t.chars().count() > 16 {
        return false;
    }
    let lower = t.to_ascii_lowercase();
    let cleaned = lower.trim_end_matches(['。', '!', '！', '~', '～', '.', '…', ' ']);
    const EXACT_OR_CONTAINS: &[&str] = &[
        "晚安",
        "安安",
        "拜拜",
        "再见",
        "先睡了",
        "去睡了",
        "先忙了",
        "去忙了",
        "回头聊",
        "下次聊",
        "明天聊",
        "好嘞",
        "好的",
        "好滴",
        "好哒",
        "行吧",
        "行嘞",
        "收到",
        "了解",
        "知道了",
        "明白了",
        "ok",
        "okay",
        "okk",
        "good night",
        "gn",
        "bye",
        "👌",
        "👍",
    ];
    if EXACT_OR_CONTAINS.contains(&cleaned) {
        return true;
    }
    const CLOSING_PHRASES: &[&str] = &[
        "晚安",
        "先睡了",
        "去睡了",
        "先忙了",
        "去忙了",
        "回头再聊",
        "明天再聊",
        "拜拜",
        "早点睡",
    ];
    CLOSING_PHRASES.iter().any(|k| cleaned.contains(k))
}

/// Format a natural Chinese L4 sleep phase label only when non-trivial.
pub fn format_sleep_phase_label(state: &WorldLifeState, now_ms: i64) -> Option<String> {
    match state.sleep.phase {
        SleepPhase::Drowsy => Some("有点犯困，准备快去睡了".into()),
        SleepPhase::StayingUp => {
            if let Some(reason) = &state.sleep.staying_up_reason {
                Some(format!("正在熬夜（{reason}）"))
            } else {
                Some("正在熬夜".into())
            }
        }
        SleepPhase::Insomnia => Some("躺下有点失眠睡不着".into()),
        SleepPhase::MidnightWake => Some("半夜刚短醒了一下".into()),
        SleepPhase::WakingUp => {
            if let Some(sum) = &state.sleep.last_sleep_summary {
                Some(format!("刚睡醒（{sum}）"))
            } else {
                Some("刚睡醒还有点迷糊".into())
            }
        }
        SleepPhase::Sleeping | SleepPhase::TryingToSleep => Some("本来已经睡着了".into()),
        SleepPhase::Nap => Some("本来正在午睡小憩".into()),
        SleepPhase::Awake => {
            // Within 3 hours of waking up, include last night's sleep summary if notable.
            if let (Some(wake_ms), Some(sum)) =
                (state.sleep.last_wake_ms, &state.sleep.last_sleep_summary)
                && now_ms.saturating_sub(wake_ms) <= 3 * HOUR_MS
            {
                Some(format!("清醒（{sum}）"))
            } else {
                None
            }
        }
    }
}

/// Format a natural Chinese L4 current location label.
pub fn format_location_label(state: &WorldLifeState, map: &WorldMapPack) -> Option<String> {
    if let Some(block) = &state.active_block
        && let Some(target_id) = &block.target_location_id
    {
        let to_name = find_location(map, target_id)
            .map(|l| l.name.as_str())
            .unwrap_or(target_id);
        return Some(format!("前往{to_name}的路上"));
    }
    find_location(map, &state.current_location_id).map(|loc| {
        let place = if loc.indoor { "室内" } else { "室外" };
        format!("{}（{}）", loc.name, place)
    })
}

#[cfg(test)]
mod example_asset_tests {
    use super::*;
    use crate::{parse_persona_origin_toml, parse_world_map_toml, parse_worldbook_toml};
    use std::path::PathBuf;

    #[test]
    fn mig_01_example_persona_worldbook_world_map_and_life_profile_parse_cleanly() {
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("..");
        let origin_raw =
            std::fs::read_to_string(root.join("personas/example/persona_origin.toml")).unwrap();
        let origin = parse_persona_origin_toml(&origin_raw).expect("parse persona_origin.toml");
        assert_eq!(origin.persona_id, "example");
        assert_eq!(origin.display_name, "林微");
        assert!(origin.core_traits.len() >= 3);
        assert!(origin.speech_rules.len() >= 3);

        let wb_raw = std::fs::read_to_string(root.join("personas/example/worldbook.toml")).unwrap();
        let wb = parse_worldbook_toml(&wb_raw).expect("parse example worldbook.toml");
        assert!(wb.len() >= 3);

        let map_raw = std::fs::read_to_string(root.join("worlds/example/world_map.toml")).unwrap();
        let map = parse_world_map_toml(&map_raw).expect("parse worlds/example/world_map.toml");
        assert_eq!(map.world_id, "example");
        assert_eq!(map.display_name, "示例日常街区");
        assert!(map.locations.len() >= 9);

        let life_raw =
            std::fs::read_to_string(root.join("personas/example/life_profile.toml")).unwrap();
        let profile =
            parse_life_profile_toml(&life_raw, &map).expect("parse example life_profile.toml");
        assert_eq!(profile.persona_id, "example");
        assert_eq!(profile.world_id, "example");
        assert!(profile.activities.len() >= 10);
    }

    #[test]
    fn m3_p1_local_day_start_and_cross_chat_age_hint_align_to_local_midnight() {
        let tz_sh = crate::SHANGHAI_OFFSET_MS;
        // 2026-11-25 23:30:00+08:00 == 2026-11-25T15:30:00Z
        let t_prev: i64 = 1_795_620_600_000;
        // 2026-11-26 00:00:00+08:00 == 2026-11-25T16:00:00Z
        let t_midnight: i64 = 1_795_622_400_000;
        // 2026-11-26 00:30:00+08:00 == 2026-11-25T16:30:00Z
        let t_next: i64 = 1_795_624_200_000;

        assert_eq!(local_day_start_ms(t_next, tz_sh), t_midnight);
        assert!(t_prev < local_day_start_ms(t_next, tz_sh));
        assert!(t_midnight + 10 * 60_000 >= local_day_start_ms(t_next, tz_sh));

        // Cross-midnight 23:00 -> next day 01:00 (2h elapsed) MUST be "昨天 23:00", NOT "2小时前".
        let t_2300 = t_midnight - 3_600_000;
        let t_0100 = t_midnight + 3_600_000;
        assert_eq!(
            format_cross_chat_age_hint(t_0100, t_2300, tz_sh),
            "昨天 23:00"
        );
        // Same day cases
        assert_eq!(
            format_cross_chat_age_hint(t_0100, t_0100 - 30_000, tz_sh),
            "刚刚"
        );
        assert_eq!(
            format_cross_chat_age_hint(t_0100, t_0100 - 15 * 60_000, tz_sh),
            "15分钟前"
        );
        assert_eq!(
            format_cross_chat_age_hint(t_midnight + 4 * 3_600_000, t_midnight + 3_600_000, tz_sh),
            "今天 01:00（3小时前）"
        );
        // 2 days ago & >= 3 days ago
        assert_eq!(
            format_cross_chat_age_hint(t_0100, t_2300 - 86_400_000, tz_sh),
            "前天 23:00"
        );
        assert_eq!(
            format_cross_chat_age_hint(t_0100, t_2300 - 2 * 86_400_000, tz_sh),
            "3天前"
        );
        // UTC+0 timezone shift: t_2300 is 15:00Z, t_0100 is 17:00Z (same UTC day!)
        assert_eq!(
            format_cross_chat_age_hint(t_0100, t_2300, 0),
            "今天 15:00（2小时前）"
        );

        assert_eq!(CalendarKind::Workday.label_zh(), "工作日");
        assert_eq!(CalendarKind::Weekend.label_zh(), "周末");
        assert_eq!(CalendarKind::Holiday.label_zh(), "节假日");
    }

    #[test]
    fn lpf_01_02_two_stage_sampling_no_consecutive_hard_busy_idle_gap_and_soft_moving() {
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("..");
        let map_raw = std::fs::read_to_string(root.join("worlds/example/world_map.toml")).unwrap();
        let map = parse_world_map_toml(&map_raw).unwrap();
        let life_raw =
            std::fs::read_to_string(root.join("personas/example/life_profile.toml")).unwrap();
        let profile = parse_life_profile_toml(&life_raw, &map).unwrap();

        // LPF-08: example assets have >= 3 Free templates and cafe_reading only matches street:cafe.
        let free_count = profile
            .activities
            .iter()
            .filter(|a| a.interruptibility == Interruptibility::Free)
            .count();
        assert!(
            free_count >= 3,
            "expected >=3 free templates, got {free_count}"
        );
        let cafe_tpl = profile
            .activities
            .iter()
            .find(|a| a.id == "cafe_reading")
            .unwrap();
        let cafe_locs: Vec<&str> = map
            .locations
            .iter()
            .filter(|l| l.affordances.iter().any(|a| a == &cafe_tpl.affordance))
            .map(|l| l.id.as_str())
            .collect();
        assert_eq!(cafe_locs, vec!["street:cafe"]);

        // LPF-02: High-friction transit maps to SoftBusy (not HardBusy), and default soft_busy delay is 30s..150s.
        let mv = build_moving_block(
            &map,
            "home:study",
            "downtown:bookstore",
            20 * MIN_MS,
            ReplyFriction::High,
            None,
            1_795_560_000_000,
        );
        assert_eq!(mv.interruptibility, Interruptibility::SoftBusy);
        let cfg = WorldLifeConfig::default();
        assert_eq!(cfg.soft_busy_delay_min_ms, 30_000);
        assert_eq!(cfg.soft_busy_delay_max_ms, 150_000);

        // LPF-01a: Two-stage sampling ensures a template with 3 matching locations does NOT get 3x weight.
        let mut two_tpl_profile = profile.clone();
        two_tpl_profile.activities = vec![
            ActivityTemplate {
                id: "multi_loc".into(),
                title: "多地点活动".into(),
                affordance: "read".into(), // matches home:bedroom, home:study, street:cafe, downtown:bookstore (4 locs!)
                interruptibility: Interruptibility::Free,
                min_duration_ms: 20 * MIN_MS,
                max_duration_ms: 30 * MIN_MS,
                checkpoint_ms: None,
                preferred_hours: vec![14],
                weekend_only: false,
                indoor_only: true,
                avoid_rain: false,
                energy_delta_per_hour: 0,
                social_delta_per_hour: 0,
                stimulation_bp: 1000,
                engrossing_bp: 1000,
                weight: 100,
                share_summary: "看书".into(),
            },
            ActivityTemplate {
                id: "single_loc".into(),
                title: "单地点活动".into(),
                affordance: "work".into(), // matches home:study only (1 loc!)
                interruptibility: Interruptibility::Free,
                min_duration_ms: 20 * MIN_MS,
                max_duration_ms: 30 * MIN_MS,
                checkpoint_ms: None,
                preferred_hours: vec![14],
                weekend_only: false,
                indoor_only: true,
                avoid_rain: false,
                energy_delta_per_hour: 0,
                social_delta_per_hour: 0,
                stimulation_bp: 1000,
                engrossing_bp: 1000,
                weight: 100,
                share_summary: "处理杂事".into(),
            },
        ];
        let t_1400 = 1_795_586_400_000_i64; // 2026-11-25 14:00+08
        let mut multi_picks = 0usize;
        let mut single_picks = 0usize;
        for i in 0..80 {
            let st = WorldLifeState::initial(t_1400, &map, &two_tpl_profile);
            let (tpl, _) = pick_next_activity(
                &st,
                &map,
                &two_tpl_profile,
                None,
                CalendarKind::Workday,
                t_1400,
                &format!("fair-seed-{i}"),
            )
            .unwrap();
            if tpl.id == "multi_loc" {
                multi_picks += 1;
            } else {
                single_picks += 1;
            }
        }
        assert!(
            single_picks >= 25 && multi_picks >= 25,
            "two-stage sampling must keep equal-weight templates balanced regardless of location count: multi={multi_picks}, single={single_picks}"
        );

        // LPF-01b: Completing a HardBusy block inserts a 15..=30m idle gap and never picks another HardBusy next.
        let mut st_hb = WorldLifeState::initial(t_1400, &map, &profile);
        st_hb.active_block = Some(ActiveLifeBlock {
            block_id: "act:deep_work:1".into(),
            template_id: Some("deep_work".into()),
            title: "专注处理手头项目".into(),
            location_id: "home:study".into(),
            target_location_id: None,
            interruptibility: Interruptibility::HardBusy,
            started_at_ms: t_1400 - 30 * MIN_MS,
            expected_end_ms: t_1400 + 2 * MIN_MS,
            next_checkpoint_ms: None,
            is_external_lock: false,
            share_summary: "正在书房专心处理手头的一点事情".into(),
            engrossing_bp: 8200,
            stimulation_bp: 6800,
            energy_delta_per_hour: -700,
            social_delta_per_hour: -200,
            queued_template_id: None,
        });
        let (after_done, _) = step_world_life(
            &st_hb,
            &map,
            &profile,
            None,
            CalendarKind::Workday,
            t_1400 + 5 * MIN_MS,
            "gap-seed",
        );
        assert!(
            after_done.active_block.is_none(),
            "must remain in Idle gap right after completing HardBusy"
        );
        let idle_until = after_done
            .idle_until_ms
            .expect("idle_until_ms must be set after HardBusy completion");
        let gap_ms = idle_until - (t_1400 + 5 * MIN_MS);
        assert!(
            (15 * MIN_MS..=30 * MIN_MS).contains(&gap_ms),
            "expected 15..=30m idle gap after HardBusy, got {}m",
            gap_ms / MIN_MS
        );
        assert_eq!(
            after_done.last_completed_interruptibility,
            Some(Interruptibility::HardBusy)
        );
        // Once idle gap ends, next picked activity must NOT be HardBusy.
        let (after_gap, _) = step_world_life(
            &after_done,
            &map,
            &profile,
            None,
            CalendarKind::Workday,
            idle_until + MIN_MS,
            "gap-seed",
        );
        if let Some(next_b) = &after_gap.active_block {
            assert_ne!(
                next_b.interruptibility,
                Interruptibility::HardBusy,
                "must not pick consecutive HardBusy block"
            );
        }
    }
}
