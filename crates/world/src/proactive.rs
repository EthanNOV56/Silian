//! Persona-neutral, deterministic gating and follow-up extraction for the
//! multi-source restrained proactive companion engine (`proactive-companion`, v15).

use crate::{
    Interruptibility, PolicyDecision, ProtectionGateLevel, SleepPhase, WorldLifeState,
    in_quiet_hours, local_day, next_quiet_end,
};
use serde::{Deserialize, Serialize};
use silian_protocol::ProactiveCompanionConfig;

const MIN_MS: i64 = 60_000;
const HOUR_MS: i64 = 3_600_000;
const DAY_MS: i64 = 24 * HOUR_MS;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProactiveTriggerKind {
    FollowUp,
    LifeSpillover,
    CommitmentReminder,
    IdleCheckin,
}

impl ProactiveTriggerKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::FollowUp => "follow_up",
            Self::LifeSpillover => "life_spillover",
            Self::CommitmentReminder => "commitment_reminder",
            Self::IdleCheckin => "idle_checkin",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "follow_up" => Some(Self::FollowUp),
            "life_spillover" => Some(Self::LifeSpillover),
            "commitment_reminder" => Some(Self::CommitmentReminder),
            "idle_checkin" => Some(Self::IdleCheckin),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProactiveCompanionEvalInput<'a> {
    pub now_ms: i64,
    pub tz_offset_ms: i64,
    pub peer_id: &'a str,
    pub trigger_kind: ProactiveTriggerKind,
    pub expires_at_ms: i64,
    pub target_authorized: bool,
    pub evidence_valid: bool,
    pub has_concurrent_inbound: bool,
    pub is_peer_typing: bool,
    pub last_inbound_at_ms: Option<i64>,
    pub last_proactive_at_ms: Option<i64>,
    pub unreplied_streak: u32,
    pub sent_today: i64,
    pub world_life_state: Option<&'a WorldLifeState>,
    pub is_at_home: bool,
    pub policy_decision: Option<&'a PolicyDecision>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProactiveCompanionVerdict {
    Fire,
    ShadowOnly,
    DeferUntil { until_ms: i64, reason: &'static str },
    SuppressConcurrent,
    Expire(&'static str),
}

pub fn evaluate_proactive_companion(
    cfg: &ProactiveCompanionConfig,
    input: &ProactiveCompanionEvalInput<'_>,
) -> ProactiveCompanionVerdict {
    if !cfg.enabled || cfg.mode == "off" {
        return ProactiveCompanionVerdict::Expire("mode_off");
    }
    if !cfg
        .allowed_private_peers
        .iter()
        .any(|p| p.trim() == input.peer_id.trim())
    {
        return ProactiveCompanionVerdict::Expire("peer_not_whitelisted");
    }
    let trigger_enabled = match input.trigger_kind {
        ProactiveTriggerKind::FollowUp => cfg.enable_follow_up,
        ProactiveTriggerKind::LifeSpillover => cfg.enable_life_spillover,
        ProactiveTriggerKind::CommitmentReminder => cfg.enable_commitment_reminder,
        ProactiveTriggerKind::IdleCheckin => cfg.enable_idle_checkin,
    };
    if !trigger_enabled {
        return ProactiveCompanionVerdict::Expire("trigger_disabled");
    }
    if !input.target_authorized {
        return ProactiveCompanionVerdict::Expire("target_unauthorized");
    }
    if let Some(pd) = input.policy_decision {
        if pd.protection_gate >= ProtectionGateLevel::Warning {
            return ProactiveCompanionVerdict::Expire("protection_gate_active");
        }
        if pd.proactive_limit == 0 {
            return ProactiveCompanionVerdict::Expire("relationship_proactive_disabled");
        }
    }
    if !input.evidence_valid {
        return ProactiveCompanionVerdict::Expire("evidence_invalid");
    }
    if input.now_ms >= input.expires_at_ms {
        return ProactiveCompanionVerdict::Expire("expired");
    }
    if input.has_concurrent_inbound {
        return ProactiveCompanionVerdict::SuppressConcurrent;
    }
    if input.is_peer_typing {
        let next_check = input.now_ms.saturating_add(30_000);
        if next_check >= input.expires_at_ms {
            return ProactiveCompanionVerdict::Expire("expired_peer_typing");
        }
        return ProactiveCompanionVerdict::DeferUntil {
            until_ms: next_check,
            reason: "peer_typing",
        };
    }

    // Recent chat cooldown (avoid jarring proactive chime right after active chatting).
    if input.trigger_kind != ProactiveTriggerKind::CommitmentReminder
        && cfg.recent_chat_cooldown_ms > 0
        && let Some(last_in) = input.last_inbound_at_ms
        && last_in.saturating_add(cfg.recent_chat_cooldown_ms) > input.now_ms
    {
        let next_ok = last_in.saturating_add(cfg.recent_chat_cooldown_ms);
        if next_ok >= input.expires_at_ms {
            return ProactiveCompanionVerdict::Expire("expired_recent_chat");
        }
        return ProactiveCompanionVerdict::DeferUntil {
            until_ms: next_ok,
            reason: "recent_chat",
        };
    }

    // Phase 1 World-Life presence gate: NEVER send proactive messages while Sleeping, WakingUp, or HardBusy.
    if let Some(st) = input.world_life_state {
        if st.sleep.phase.is_sleeping_like() {
            let wake = st
                .sleep
                .planned_wake_ms
                .unwrap_or_else(|| input.now_ms.saturating_add(30 * MIN_MS))
                .saturating_add(10 * MIN_MS)
                .max(input.now_ms + MIN_MS);
            if wake >= input.expires_at_ms {
                return ProactiveCompanionVerdict::Expire("expired_while_asleep");
            }
            return ProactiveCompanionVerdict::DeferUntil {
                until_ms: wake,
                reason: "asleep",
            };
        }
        if st.sleep.phase == SleepPhase::WakingUp
            && let Some(buf) = st.sleep.wake_buffer_until_ms
            && buf > input.now_ms
        {
            if buf >= input.expires_at_ms {
                return ProactiveCompanionVerdict::Expire("expired_while_waking");
            }
            return ProactiveCompanionVerdict::DeferUntil {
                until_ms: buf,
                reason: "waking_buffer",
            };
        }
        if let Some(block) = &st.active_block {
            if block.interruptibility == Interruptibility::HardBusy {
                let until = block
                    .next_checkpoint_ms
                    .unwrap_or(block.expected_end_ms)
                    .max(input.now_ms + MIN_MS);
                if until >= input.expires_at_ms {
                    return ProactiveCompanionVerdict::Expire("expired_while_hard_busy");
                }
                return ProactiveCompanionVerdict::DeferUntil {
                    until_ms: until,
                    reason: "hard_busy",
                };
            }
            if block.target_location_id.is_some() {
                let until = block.expected_end_ms.max(input.now_ms + MIN_MS);
                if until >= input.expires_at_ms {
                    return ProactiveCompanionVerdict::Expire("expired_while_moving");
                }
                return ProactiveCompanionVerdict::DeferUntil {
                    until_ms: until,
                    reason: "moving",
                };
            }
            if matches!(
                input.trigger_kind,
                ProactiveTriggerKind::LifeSpillover | ProactiveTriggerKind::IdleCheckin
            ) {
                if block.interruptibility == Interruptibility::SoftBusy && !input.is_at_home {
                    let until = block.expected_end_ms.max(input.now_ms + MIN_MS);
                    if until >= input.expires_at_ms {
                        return ProactiveCompanionVerdict::Expire("expired_while_soft_busy_away");
                    }
                    return ProactiveCompanionVerdict::DeferUntil {
                        until_ms: until,
                        reason: "soft_busy_away",
                    };
                }
                if block.expected_end_ms.saturating_sub(input.now_ms) < 10 * MIN_MS {
                    let until = block
                        .expected_end_ms
                        .saturating_add(MIN_MS)
                        .max(input.now_ms + MIN_MS);
                    if until >= input.expires_at_ms {
                        return ProactiveCompanionVerdict::Expire("expired_block_ending_soon");
                    }
                    return ProactiveCompanionVerdict::DeferUntil {
                        until_ms: until,
                        reason: "block_ending_soon",
                    };
                }
            }
        }
    }

    // Quiet hours gate (except urgent commitment reminder).
    if input.trigger_kind != ProactiveTriggerKind::CommitmentReminder
        && in_quiet_hours(
            input.now_ms,
            input.tz_offset_ms,
            cfg.quiet_start_hour,
            cfg.quiet_end_hour,
        )
    {
        let wake = next_quiet_end(
            input.now_ms,
            input.tz_offset_ms,
            cfg.quiet_start_hour,
            cfg.quiet_end_hour,
        );
        if wake >= input.expires_at_ms {
            return ProactiveCompanionVerdict::Expire("expired_during_quiet");
        }
        return ProactiveCompanionVerdict::DeferUntil {
            until_ms: wake,
            reason: "quiet_hours",
        };
    }

    // Unreplied streak pause & exponential backoff.
    if input.unreplied_streak >= cfg.max_unreplied_streak
        && input.trigger_kind != ProactiveTriggerKind::CommitmentReminder
    {
        return ProactiveCompanionVerdict::Expire("unreplied_backoff_paused");
    }
    if let Some(last_sent) = input.last_proactive_at_ms {
        let effective_interval = if input.unreplied_streak == 0 {
            cfg.min_interval_ms
        } else {
            let shift = (input.unreplied_streak - 1).min(4);
            let exp_backoff = cfg.backoff_base_ms.saturating_mul(1_i64 << shift);
            cfg.min_interval_ms.max(exp_backoff)
        };
        let next_ok = last_sent.saturating_add(effective_interval);
        if next_ok > input.now_ms {
            if next_ok >= input.expires_at_ms {
                return ProactiveCompanionVerdict::Expire("expired_during_backoff");
            }
            return ProactiveCompanionVerdict::DeferUntil {
                until_ms: next_ok,
                reason: if input.unreplied_streak > 0 {
                    "unreplied_backoff"
                } else {
                    "min_interval"
                },
            };
        }
    }

    let effective_daily_budget = input.policy_decision.map_or(cfg.daily_budget, |pd| {
        cfg.daily_budget.min(i64::from(pd.proactive_limit))
    });
    if input.sent_today >= effective_daily_budget {
        return ProactiveCompanionVerdict::Expire("budget_exhausted");
    }

    match cfg.mode.as_str() {
        "shadow" => ProactiveCompanionVerdict::ShadowOnly,
        "send" => ProactiveCompanionVerdict::Fire,
        _ => ProactiveCompanionVerdict::Expire("mode_off"),
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExtractedFollowUp {
    pub topic: String,
    pub context_fact: String,
    pub due_at_ms: i64,
    pub expires_at_ms: i64,
}

/// Deterministic extraction of natural time-anchored follow-up cues from private chat text.
pub fn extract_followup_candidate(
    text: &str,
    now_ms: i64,
    tz_offset_ms: i64,
) -> Option<ExtractedFollowUp> {
    let trimmed = text.trim();
    if trimmed.is_empty() || trimmed.starts_with('/') || trimmed.chars().count() < 4 {
        return None;
    }

    let day = local_day(now_ms, tz_offset_ms);
    let tomorrow_midnight = (day + 1) * DAY_MS - tz_offset_ms;

    // 1. Tomorrow event cues ("明天" + concrete milestone).
    const TOMORROW_EVENTS: &[(&str, &str, i64)] = &[
        ("面试", "面试", 18 * HOUR_MS),
        ("考试", "考试", 18 * HOUR_MS),
        ("答辩", "答辩", 18 * HOUR_MS),
        ("汇报", "汇报", 19 * HOUR_MS),
        ("体检", "体检", 15 * HOUR_MS),
        ("复查", "复查", 16 * HOUR_MS),
        ("搬家", "搬家", 19 * HOUR_MS),
        ("出差", "出差", 19 * HOUR_MS),
        ("出发", "出发", 17 * HOUR_MS),
        ("上线", "上线", 20 * HOUR_MS),
    ];
    if trimmed.contains("明天") || trimmed.contains("明儿") {
        for &(kw, label, offset_in_day) in TOMORROW_EVENTS {
            if trimmed.contains(kw) {
                let due = tomorrow_midnight.saturating_add(offset_in_day);
                let snippet: String = trimmed.chars().take(80).collect();
                return Some(ExtractedFollowUp {
                    topic: format!("明天{label}"),
                    context_fact: format!(
                        "对方之前提到「{snippet}」，现在差不多结束了，可以顺口问一句进展或怎么样"
                    ),
                    due_at_ms: due,
                    expires_at_ms: due.saturating_add(5 * HOUR_MS),
                });
            }
        }
    }

    // 2. Health / feeling unwell follow-up (check in next morning or 12h later).
    const HEALTH_CUES: &[(&str, &str)] = &[
        ("发烧", "发烧"),
        ("感冒", "感冒"),
        ("生病", "生病"),
        ("胃疼", "胃疼"),
        ("头疼", "头疼"),
        ("不舒服", "身体不舒服"),
    ];
    for &(kw, label) in HEALTH_CUES {
        if trimmed.contains(kw) {
            let due = now_ms
                .saturating_add(12 * HOUR_MS)
                .max(tomorrow_midnight.saturating_add(10 * HOUR_MS));
            let snippet: String = trimmed.chars().take(80).collect();
            return Some(ExtractedFollowUp {
                topic: format!("关心{label}"),
                context_fact: format!("对方之前说「{snippet}」，过了一阵可以自然问一句好点没"),
                due_at_ms: due,
                expires_at_ms: due.saturating_add(10 * HOUR_MS),
            });
        }
    }

    None
}

/// Compute physiological proactive urgency score in basis points (`0..=10000`)
/// from `WorldLifeState` (primarily `hunger_bp >= 5500` linearly mapped over `5500..=10000`).
/// Returns `0` when state is absent, sleeping/waking, `HardBusy`, or `hunger_bp < 5500`.
pub fn compute_physiological_urgency_bp(state: Option<&WorldLifeState>) -> u16 {
    let Some(st) = state else {
        return 0;
    };
    if st.sleep.phase.is_sleeping_like() || st.sleep.phase == SleepPhase::WakingUp {
        return 0;
    }
    if st
        .active_block
        .as_ref()
        .is_some_and(|b| b.interruptibility == Interruptibility::HardBusy)
    {
        return 0;
    }
    if st.hunger_bp < 5_500 {
        return 0;
    }
    let excess = u32::from(st.hunger_bp.min(10_000) - 5_500);
    ((excess * 10_000) / 4_500).min(10_000) as u16
}

/// Effective idle check-in threshold shortened by up to 35% as physiological urgency rises,
/// clamped to at least `min_interval_ms.max(60_000)`.
pub fn effective_idle_checkin_threshold_ms(
    base_threshold_ms: i64,
    min_interval_ms: i64,
    urgency_bp: u16,
) -> i64 {
    let floor = min_interval_ms.max(MIN_MS);
    let base = base_threshold_ms.max(floor);
    let clamped = u32::from(urgency_bp.min(10_000));
    let reduction_bp = (clamped * 3_500) / 10_000;
    let keep_bp = 10_000_u32.saturating_sub(reduction_bp);
    let effective = ((i128::from(base) * i128::from(keep_bp)) / 10_000) as i64;
    effective.max(floor)
}

/// Candidate priority rank for scheduling order (higher = evaluated first):
/// `CommitmentReminder` (400) > `FollowUp` (300) > `LifeSpillover` (200 + hunger urgency bonus)
/// > `IdleCheckin` (100 + urgency bonus).
pub fn proactive_candidate_priority(
    trigger_kind: ProactiveTriggerKind,
    source_ref: Option<&str>,
    urgency_bp: u16,
) -> i32 {
    let urgency_bonus = i32::from(urgency_bp.min(10_000) / 100);
    match trigger_kind {
        ProactiveTriggerKind::CommitmentReminder => 400,
        ProactiveTriggerKind::FollowUp => 300,
        ProactiveTriggerKind::LifeSpillover => {
            if source_ref == Some("physiology:hunger") {
                200 + urgency_bonus
            } else {
                200
            }
        }
        ProactiveTriggerKind::IdleCheckin => 100 + urgency_bonus,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        ActiveLifeBlock, Presence, SleepProfile, SleepState, civil_date_from_days,
        parse_local_iso_date_to_day,
    };

    fn awake_state(hunger_bp: u16) -> WorldLifeState {
        let mut sleep = SleepState::initial(0, 8 * HOUR_MS, &SleepProfile::default());
        sleep.phase = SleepPhase::Awake;
        WorldLifeState {
            world_id: "w1".into(),
            current_location_id: "home".into(),
            presence: Presence::Idle,
            sleep,
            energy_bp: 7500,
            social_battery_bp: 7000,
            stress_bp: 1500,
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
            last_settled_ms: 0,
            state_rev: 1,
        }
    }

    #[test]
    fn m3_p2_physiological_urgency_threshold_and_priority() {
        assert_eq!(compute_physiological_urgency_bp(None), 0);
        assert_eq!(
            compute_physiological_urgency_bp(Some(&awake_state(5499))),
            0
        );
        assert_eq!(
            compute_physiological_urgency_bp(Some(&awake_state(5500))),
            0
        );
        assert_eq!(
            compute_physiological_urgency_bp(Some(&awake_state(7500))),
            4444
        );
        assert_eq!(
            compute_physiological_urgency_bp(Some(&awake_state(8500))),
            6666
        );
        assert_eq!(
            compute_physiological_urgency_bp(Some(&awake_state(10_000))),
            10_000
        );

        let mut sleeping = awake_state(9500);
        sleeping.sleep.phase = SleepPhase::Sleeping;
        assert_eq!(compute_physiological_urgency_bp(Some(&sleeping)), 0);

        let mut waking = awake_state(9500);
        waking.sleep.phase = SleepPhase::WakingUp;
        assert_eq!(compute_physiological_urgency_bp(Some(&waking)), 0);

        let mut busy = awake_state(9500);
        busy.active_block = Some(ActiveLifeBlock {
            block_id: "b1".into(),
            template_id: None,
            title: "开会".into(),
            location_id: "office".into(),
            target_location_id: None,
            interruptibility: Interruptibility::HardBusy,
            started_at_ms: 0,
            expected_end_ms: HOUR_MS,
            next_checkpoint_ms: None,
            is_external_lock: false,
            share_summary: String::new(),
            engrossing_bp: 5000,
            stimulation_bp: 3000,
            energy_delta_per_hour: 0,
            social_delta_per_hour: 0,
            queued_template_id: None,
        });
        assert_eq!(compute_physiological_urgency_bp(Some(&busy)), 0);

        // Threshold shortening up to 35% and floor clamping.
        let base = 10 * HOUR_MS;
        let min_iv = 2 * HOUR_MS;
        assert_eq!(effective_idle_checkin_threshold_ms(base, min_iv, 0), base);
        assert_eq!(
            effective_idle_checkin_threshold_ms(base, min_iv, 10_000),
            6_500 * HOUR_MS / 1_000
        );
        assert_eq!(
            effective_idle_checkin_threshold_ms(2 * HOUR_MS, 2 * HOUR_MS, 10_000),
            2 * HOUR_MS
        );

        // Priority ordering.
        let u = 6666;
        let p_cm = proactive_candidate_priority(ProactiveTriggerKind::CommitmentReminder, None, u);
        let p_fu = proactive_candidate_priority(ProactiveTriggerKind::FollowUp, None, u);
        let p_hunger = proactive_candidate_priority(
            ProactiveTriggerKind::LifeSpillover,
            Some("physiology:hunger"),
            u,
        );
        let p_life = proactive_candidate_priority(
            ProactiveTriggerKind::LifeSpillover,
            Some("life_event:e1"),
            u,
        );
        let p_idle = proactive_candidate_priority(ProactiveTriggerKind::IdleCheckin, None, u);
        assert!(p_cm > p_fu);
        assert!(p_fu > p_hunger);
        assert!(p_hunger > p_life);
        assert!(p_life > p_idle);
        assert_eq!(p_hunger, 266);
        assert_eq!(p_idle, 166);
    }

    #[test]
    fn m3_p2_evaluate_proactive_defers_and_expires_on_peer_typing() {
        let cfg = ProactiveCompanionConfig {
            enabled: true,
            mode: "send".into(),
            allowed_private_peers: vec!["1001".into()],
            ..ProactiveCompanionConfig::default()
        };
        let input = ProactiveCompanionEvalInput {
            now_ms: 1_795_600_000_000,
            tz_offset_ms: 8 * HOUR_MS,
            peer_id: "1001",
            trigger_kind: ProactiveTriggerKind::FollowUp,
            expires_at_ms: 1_795_600_000_000 + HOUR_MS,
            target_authorized: true,
            evidence_valid: true,
            has_concurrent_inbound: false,
            is_peer_typing: true,
            last_inbound_at_ms: None,
            last_proactive_at_ms: None,
            unreplied_streak: 0,
            sent_today: 0,
            world_life_state: None,
            is_at_home: true,
            policy_decision: None,
        };
        assert_eq!(
            evaluate_proactive_companion(&cfg, &input),
            ProactiveCompanionVerdict::DeferUntil {
                until_ms: 1_795_600_030_000,
                reason: "peer_typing"
            }
        );

        let mut soon_exp = input;
        soon_exp.expires_at_ms = soon_exp.now_ms + 15_000;
        assert_eq!(
            evaluate_proactive_companion(&cfg, &soon_exp),
            ProactiveCompanionVerdict::Expire("expired_peer_typing")
        );
    }

    #[test]
    fn m3_p2_parse_local_iso_date_roundtrip_and_validation() {
        for (raw, expected) in [
            ("1970-01-01", Some((1970, 1, 1))),
            ("2000-02-29", Some((2000, 2, 29))),
            ("2024-02-29", Some((2024, 2, 29))),
            ("2026-11-26", Some((2026, 11, 26))),
            ("2026-02-29", None),
            ("2026-13-01", None),
            ("2026-04-31", None),
            ("not-a-date", None),
        ] {
            let parsed = parse_local_iso_date_to_day(raw);
            assert_eq!(parsed.map(civil_date_from_days), expected, "raw={raw}");
        }
    }

    #[test]
    fn lpf_06_proactive_defers_moving_away_soft_busy_and_ending_soon_allows_home_soft_busy() {
        let cfg = ProactiveCompanionConfig {
            enabled: true,
            mode: "send".into(),
            allowed_private_peers: vec!["1001".into()],
            ..ProactiveCompanionConfig::default()
        };
        let now = 1_795_586_400_000_i64; // 14:00+08 (outside quiet hours)
        fn mk_input<'a>(
            now: i64,
            st: &'a WorldLifeState,
            is_at_home: bool,
        ) -> ProactiveCompanionEvalInput<'a> {
            ProactiveCompanionEvalInput {
                now_ms: now,
                tz_offset_ms: 8 * HOUR_MS,
                peer_id: "1001",
                trigger_kind: ProactiveTriggerKind::LifeSpillover,
                expires_at_ms: now + 2 * HOUR_MS,
                target_authorized: true,
                evidence_valid: true,
                has_concurrent_inbound: false,
                is_peer_typing: false,
                last_inbound_at_ms: None,
                last_proactive_at_ms: None,
                unreplied_streak: 0,
                sent_today: 0,
                world_life_state: Some(st),
                is_at_home,
                policy_decision: None,
            }
        }

        // 1. Moving -> DeferUntil("moving")
        let mut st_move = awake_state(0);
        st_move.active_block = Some(ActiveLifeBlock {
            block_id: "move:1".into(),
            template_id: None,
            title: "去咖啡馆的路上".into(),
            location_id: "home:study".into(),
            target_location_id: Some("street:cafe".into()),
            interruptibility: Interruptibility::SoftBusy,
            started_at_ms: now - 2 * MIN_MS,
            expected_end_ms: now + 15 * MIN_MS,
            next_checkpoint_ms: None,
            is_external_lock: false,
            share_summary: "路上".into(),
            engrossing_bp: 1500,
            stimulation_bp: 2000,
            energy_delta_per_hour: 0,
            social_delta_per_hour: 0,
            queued_template_id: None,
        });
        assert_eq!(
            evaluate_proactive_companion(&cfg, &mk_input(now, &st_move, false)),
            ProactiveCompanionVerdict::DeferUntil {
                until_ms: now + 15 * MIN_MS,
                reason: "moving"
            }
        );

        // 2. SoftBusy away from home -> DeferUntil("soft_busy_away")
        let mut st_soft = awake_state(0);
        st_soft.active_block = Some(ActiveLifeBlock {
            block_id: "act:cafe:1".into(),
            template_id: Some("cafe_reading".into()),
            title: "咖啡馆看书".into(),
            location_id: "street:cafe".into(),
            target_location_id: None,
            interruptibility: Interruptibility::SoftBusy,
            started_at_ms: now - 5 * MIN_MS,
            expected_end_ms: now + 25 * MIN_MS,
            next_checkpoint_ms: None,
            is_external_lock: false,
            share_summary: "看书".into(),
            engrossing_bp: 3000,
            stimulation_bp: 2000,
            energy_delta_per_hour: 0,
            social_delta_per_hour: 0,
            queued_template_id: None,
        });
        assert_eq!(
            evaluate_proactive_companion(&cfg, &mk_input(now, &st_soft, false)),
            ProactiveCompanionVerdict::DeferUntil {
                until_ms: now + 25 * MIN_MS,
                reason: "soft_busy_away"
            }
        );

        // 3. SoftBusy at home with >= 10m remaining -> Fire!
        assert_eq!(
            evaluate_proactive_companion(&cfg, &mk_input(now, &st_soft, true)),
            ProactiveCompanionVerdict::Fire
        );

        // 4. Home SoftBusy ending in < 10m -> DeferUntil("block_ending_soon")
        st_soft.active_block.as_mut().unwrap().expected_end_ms = now + 5 * MIN_MS;
        assert_eq!(
            evaluate_proactive_companion(&cfg, &mk_input(now, &st_soft, true)),
            ProactiveCompanionVerdict::DeferUntil {
                until_ms: now + 6 * MIN_MS,
                reason: "block_ending_soon"
            }
        );
    }
}
