//! SQLite persistence and runtime coordination for `world-life-rhythm` (v14):
//! world map/life profile sync, deterministic background life stepping,
//! external reality weather anchors, external activity locks with TTL,
//! cross-persona shared world events, presence-driven deferral & limited urgent interruption.

use super::*;
use serde_json::{Value, json};
use silian_world::{
    ActiveLifeBlock, ExternalWeatherSnapshot, Interruptibility, LifeProfile, PersonaContext,
    PresenceDelayInput, PresenceDelayVerdict, SleepPhase, WorldLifeState, WorldMapPack,
    classify_calendar_day, evaluate_presence_delay, find_location, format_daily_life_context,
    format_hunger_label, format_local_iso_date, format_location_label, format_sleep_phase_label,
    format_yesterday_iso_date, has_urgent_signal, meal_label_for_key,
    should_suppress_group_natural_join_by_life, step_world_life,
};

#[derive(Clone, Debug)]
pub struct WeatherRefreshTarget {
    pub world_id: String,
    pub anchor_label: String,
    pub latitude: f64,
    pub longitude: f64,
    pub tz_offset_ms: i64,
    pub config: ExternalAnchorConfig,
    pub seed: String,
}

pub(super) fn load_world_life_config_in_tx(
    tx: &Transaction,
) -> Result<(WorldLifeConfig, i64, String), Error> {
    let row: Option<(String, i64, String)> = db(tx
        .query_row(
            "select config_json, updated_at, updated_by from world_life_config where id=1",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional())?;
    let Some((raw, updated_at, updated_by)) = row else {
        return Ok((WorldLifeConfig::default(), 0, "default".into()));
    };
    let cfg = serde_json::from_str::<WorldLifeConfig>(&raw).unwrap_or_default();
    Ok((cfg, updated_at, updated_by))
}

pub(super) fn load_active_world_map_and_profile_in_tx(
    tx: &Transaction,
) -> Result<Option<(WorldMapPack, LifeProfile)>, Error> {
    let row: Option<(String, Option<String>)> = db(tx
        .query_row(
            "select map_json, profile_json from world_maps order by updated_at desc, rowid desc limit 1",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional())?;
    let Some((map_raw, Some(prof_raw))) = row else {
        return Ok(None);
    };
    let map = serde_json::from_str::<WorldMapPack>(&map_raw).map_err(|_| Error::Invalid)?;
    let profile = serde_json::from_str::<LifeProfile>(&prof_raw).map_err(|_| Error::Invalid)?;
    Ok(Some((map, profile)))
}

pub(super) fn load_saved_life_state_in_tx(
    tx: &Transaction,
) -> Result<Option<WorldLifeState>, Error> {
    let raw: Option<String> = db(tx
        .query_row(
            "select state_json from world_life_state where id=1",
            [],
            |r| r.get(0),
        )
        .optional())?;
    Ok(raw.and_then(|s| serde_json::from_str::<WorldLifeState>(&s).ok()))
}

fn load_or_init_life_state_in_tx(
    tx: &Transaction,
    map: &WorldMapPack,
    profile: &LifeProfile,
    now_ms: i64,
) -> Result<WorldLifeState, Error> {
    let row: Option<(String, String)> = db(tx
        .query_row(
            "select world_id, state_json from world_life_state where id=1",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional())?;
    if let Some((wid, raw)) = row
        && wid == map.world_id
        && let Ok(st) = serde_json::from_str::<WorldLifeState>(&raw)
    {
        return Ok(st);
    }
    let init = WorldLifeState::initial(now_ms, map, profile);
    save_life_state_in_tx(tx, &init, now_ms)?;
    Ok(init)
}

pub(super) fn save_life_state_pub_in_tx(
    tx: &Transaction,
    state: &WorldLifeState,
    now_ms: i64,
) -> Result<(), Error> {
    save_life_state_in_tx(tx, state, now_ms)
}

pub(super) fn record_life_event_pub_in_tx(
    tx: &Transaction,
    cause_key: &str,
    kind: &str,
    occurred_at: i64,
    scope: &str,
    result_json: Value,
) -> Result<bool, Error> {
    record_life_event_in_tx(tx, cause_key, kind, occurred_at, scope, result_json)
}

fn save_life_state_in_tx(
    tx: &Transaction,
    state: &WorldLifeState,
    now_ms: i64,
) -> Result<(), Error> {
    let raw = serde_json::to_string(state).map_err(|_| Error::Invalid)?;
    db(tx.execute(
        "insert into world_life_state(id,world_id,state_json,state_rev,last_settled_ms,updated_at)
         values(1,?1,?2,?3,?4,?5)
         on conflict(id) do update set
           world_id=excluded.world_id,
           state_json=excluded.state_json,
           state_rev=excluded.state_rev,
           last_settled_ms=excluded.last_settled_ms,
           updated_at=excluded.updated_at",
        params![
            state.world_id,
            raw,
            state.state_rev as i64,
            state.last_settled_ms,
            now_ms
        ],
    ))?;
    Ok(())
}

pub(super) fn load_weather_snapshot_in_tx(
    tx: &Transaction,
    world_id: &str,
) -> Result<Option<ExternalWeatherSnapshot>, Error> {
    let key = format!("weather:{world_id}");
    let raw: Option<String> = db(tx
        .query_row(
            "select payload_json from world_external_anchors where anchor_key=?1",
            [&key],
            |r| r.get(0),
        )
        .optional())?;
    Ok(raw.and_then(|s| serde_json::from_str::<ExternalWeatherSnapshot>(&s).ok()))
}

fn record_life_event_in_tx(
    tx: &Transaction,
    cause_key: &str,
    kind: &str,
    occurred_at: i64,
    scope: &str,
    result_json: Value,
) -> Result<bool, Error> {
    let exists: bool = db(tx.query_row(
        "select exists(select 1 from world_life_events where cause_key=?1)",
        [cause_key],
        |r| r.get(0),
    ))?;
    if exists {
        return Ok(false);
    }
    let prev: Option<String> = db(tx
        .query_row(
            "select id from world_life_events order by rowid desc limit 1",
            [],
            |r| r.get(0),
        )
        .optional())?;
    db(tx.execute(
        "insert into world_life_events values(?1,?2,?3,?4,?5,?6,?7,?8)",
        params![
            uid(),
            cause_key,
            prev,
            kind,
            occurred_at,
            occurred_at,
            scope,
            result_json.to_string(),
        ],
    ))?;
    Ok(true)
}

fn record_shared_event_in_tx(
    tx: &Transaction,
    ev: &SharedWorldEventDto,
    imported_at_ms: i64,
) -> Result<bool, Error> {
    let changed = db(tx.execute(
        "insert or ignore into world_shared_events(
           event_id,world_id,origin_persona_id,location_id,event_kind,summary,visibility,occurred_at_ms,imported_at_ms
         ) values(?1,?2,?3,?4,?5,?6,?7,?8,?9)",
        params![
            ev.event_id,
            ev.world_id,
            ev.origin_persona_id,
            ev.location_id,
            ev.event_kind,
            ev.summary,
            ev.visibility,
            ev.occurred_at_ms,
            imported_at_ms
        ],
    ))?;
    Ok(changed > 0)
}

type ExternalLockRow = (
    String,
    String,
    String,
    Option<String>,
    Interruptibility,
    String,
    i64,
    i64,
);

fn load_active_external_lock_in_tx(
    tx: &Transaction,
    now_ms: i64,
) -> Result<Option<ExternalLockRow>, Error> {
    let row = db(tx
        .query_row(
            "select lock_id, source, title, location_id, interruptibility, share_summary, acquired_at_ms, expires_at_ms
             from world_external_locks
             where state='active' and expires_at_ms > ?1
             order by acquired_at_ms desc, rowid desc limit 1",
            [now_ms],
            |r| {
                let intr_raw: String = r.get(4)?;
                let intr = Interruptibility::parse(&intr_raw).unwrap_or(Interruptibility::HardBusy);
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    intr,
                    r.get(5)?,
                    r.get(6)?,
                    r.get(7)?,
                ))
            },
        )
        .optional())?;
    Ok(row)
}

fn expire_due_external_locks_in_tx(tx: &Transaction, now_ms: i64) -> Result<usize, Error> {
    let mut stmt = db(tx.prepare(
        "select lock_id, title, location_id from world_external_locks
         where state='active' and expires_at_ms <= ?1",
    ))?;
    let rows: Vec<(String, String, Option<String>)> =
        db(db(stmt.query_map([now_ms], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))))?.collect())?;
    if rows.is_empty() {
        return Ok(0);
    }
    for (lid, title, loc) in &rows {
        db(tx.execute(
            "update world_external_locks set state='expired', released_at_ms=?1 where lock_id=?2",
            params![now_ms, lid],
        ))?;
        let cause = format!("ext_lock_exp:{lid}:{now_ms}");
        record_life_event_in_tx(
            tx,
            &cause,
            "external_lock_expired",
            now_ms,
            "public",
            json!({"lock_id": lid, "title": title, "location_id": loc}),
        )?;
    }
    Ok(rows.len())
}

fn release_deferred_by_reasons_in_tx(
    tx: &Transaction,
    reasons: &[&str],
    now_ms: i64,
    new_state: &str,
) -> Result<usize, Error> {
    if reasons.is_empty() {
        return Ok(0);
    }
    let reasons_json = serde_json::to_string(reasons).map_err(|_| Error::Invalid)?;
    let mut stmt = db(tx.prepare(
        "select input_id from inbox_presence_deferrals
         where state='deferred' and reason_code in (select value from json_each(?1))",
    ))?;
    let ids: Vec<String> = db(db(stmt.query_map([&reasons_json], |r| r.get(0)))?.collect())?;
    let mut woken = 0usize;
    for inp in ids {
        let changed = db(tx.execute(
            "update inbox_presence_deferrals set state=?1, updated_at_ms=?2
             where input_id=?3 and state='deferred'",
            params![new_state, now_ms, inp],
        ))?;
        if changed > 0 {
            db(tx.execute(
                "update inbox set wake_at=?1
                 where input_id=?2 and disposition in ('pending','deferred') and known_at is null",
                params![now_ms, inp],
            ))?;
            woken += 1;
        }
    }
    Ok(woken)
}

fn apply_external_lock_overlay_in_tx(
    tx: &Transaction,
    state: &mut WorldLifeState,
    now_ms: i64,
) -> Result<bool, Error> {
    if let Some((lid, _src, title, loc_opt, intr, share_sum, acq_ms, exp_ms)) =
        load_active_external_lock_in_tx(tx, now_ms)?
    {
        if let Some(loc) = loc_opt.as_deref().filter(|s| !s.trim().is_empty()) {
            state.current_location_id = loc.to_owned();
        }
        let summary = if share_sum.trim().is_empty() {
            format!("正在「{title}」")
        } else {
            share_sum
        };
        state.active_block = Some(ActiveLifeBlock {
            block_id: format!("ext:{lid}"),
            template_id: None,
            title,
            location_id: state.current_location_id.clone(),
            target_location_id: None,
            interruptibility: intr,
            started_at_ms: acq_ms,
            expected_end_ms: exp_ms,
            next_checkpoint_ms: None,
            is_external_lock: true,
            share_summary: summary,
            engrossing_bp: 8500,
            stimulation_bp: 7200,
            energy_delta_per_hour: -600,
            social_delta_per_hour: -300,
            queued_template_id: None,
        });
        state.presence = match intr {
            Interruptibility::HardBusy => silian_world::Presence::Focused,
            Interruptibility::SoftBusy => silian_world::Presence::Interruptible,
            Interruptibility::Asleep => silian_world::Presence::Sleeping,
            Interruptibility::Free => silian_world::Presence::Idle,
        };
        Ok(true)
    } else {
        if state
            .active_block
            .as_ref()
            .is_some_and(|b| b.is_external_lock)
        {
            state.active_block = None;
        }
        Ok(false)
    }
}

pub(super) fn step_world_life_in_tx(tx: &Transaction, now_ms: i64) -> Result<usize, Error> {
    let (cfg, _, _) = load_world_life_config_in_tx(tx)?;
    if !cfg.enabled {
        return Ok(0);
    }
    let Some((map, profile)) = load_active_world_map_and_profile_in_tx(tx)? else {
        return Ok(0);
    };
    let mut state = load_or_init_life_state_in_tx(tx, &map, &profile, now_ms)?;
    let expired_locks = expire_due_external_locks_in_tx(tx, now_ms)?;
    let mut woken = 0usize;
    if expired_locks > 0 {
        if let Some(prev) = state.active_block.take()
            && prev.is_external_lock
        {
            state.last_block_summary = Some(format!("刚结束了「{}」", prev.title));
            state.last_block_ended_ms = Some(now_ms);
        }
        woken += release_deferred_by_reasons_in_tx(
            tx,
            &["hard_busy", "soft_busy"],
            now_ms,
            "woken_due",
        )?;
    }
    let has_lock = apply_external_lock_overlay_in_tx(tx, &mut state, now_ms)?;
    let weather = load_weather_snapshot_in_tx(tx, &map.world_id)?;
    let calendar = classify_calendar_day(
        now_ms,
        map.tz_offset_ms,
        &cfg.external_anchor.holiday_dates,
        &cfg.external_anchor.workday_override_dates,
    );
    let seed = format!("{}:{}", profile.persona_id, map.world_id);
    let (mut next_state, transitions) = step_world_life(
        &state,
        &map,
        &profile,
        weather.as_ref(),
        calendar,
        now_ms,
        &seed,
    );
    if has_lock {
        let _ = apply_external_lock_overlay_in_tx(tx, &mut next_state, now_ms)?;
    }

    let mut release_sleep = false;
    let mut release_busy = false;
    for tr in &transitions {
        let cause = format!(
            "wl:{}:{}:{}:{}",
            map.world_id, tr.kind, tr.occurred_at_ms, tr.location_id
        );
        record_life_event_in_tx(
            tx,
            &cause,
            &tr.kind,
            tr.occurred_at_ms,
            "public",
            json!({
                "world_id": map.world_id,
                "location_id": tr.location_id,
                "detail": tr.detail,
                "is_meal": tr.is_meal,
                "block_id": tr.block_id,
                "hunger_before_bp": tr.hunger_before_bp,
            }),
        )?;
        if tr.kind == "life_block_completed"
            && let Some(tid) = next_state.last_template_id.as_deref()
            && let Some(tpl) = profile.activities.iter().find(|a| a.id == tid)
        {
            let today = format_local_iso_date(tr.occurred_at_ms, map.tz_offset_ms);
            let _ = db(tx.execute(
                "update life_intentions set status='done', updated_at_ms=?1
                 where local_date=?2 and status='open' and affordance_hint<>'' and affordance_hint=?3",
                params![tr.occurred_at_ms, today, tpl.affordance.to_ascii_lowercase()],
            ));
        }
        if matches!(
            tr.kind.as_str(),
            "location_arrived" | "life_block_completed"
        ) {
            let shared = SharedWorldEventDto {
                event_id: format!(
                    "wse:{}:{}:{}:{}",
                    profile.persona_id, map.world_id, tr.kind, tr.occurred_at_ms
                ),
                world_id: map.world_id.clone(),
                origin_persona_id: profile.persona_id.clone(),
                location_id: tr.location_id.clone(),
                event_kind: tr.kind.clone(),
                summary: tr.detail.clone(),
                visibility: "location_local".into(),
                occurred_at_ms: tr.occurred_at_ms,
            };
            let _ = record_shared_event_in_tx(tx, &shared, now_ms);
        }
        if tr.release_deferred_sleep {
            release_sleep = true;
        }
        if tr.release_deferred_busy {
            release_busy = true;
        }
    }

    if release_sleep {
        woken += release_deferred_by_reasons_in_tx(
            tx,
            &["asleep", "waking_buffer"],
            now_ms,
            "woken_due",
        )?;
        let _ = super::mood_protection::apply_mood_impulse_in_tx(
            tx,
            silian_world::MoodImpulse::SleepRefreshed,
            now_ms,
        )?;
    }
    if release_busy && !has_lock {
        woken +=
            release_deferred_by_reasons_in_tx(tx, &["hard_busy", "moving"], now_ms, "woken_due")?;
    }
    // Also mark any deferrals whose deferred_until_ms already elapsed as woken_due
    // and ensure their inbox rows are actually wakeable at `now_ms`.
    let mut due_stmt = db(tx.prepare(
        "select input_id from inbox_presence_deferrals
         where state='deferred' and deferred_until_ms <= ?1",
    ))?;
    let due_ids: Vec<String> = db(db(due_stmt.query_map([now_ms], |r| r.get(0)))?.collect())?;
    drop(due_stmt);
    for inp in due_ids {
        let changed = db(tx.execute(
            "update inbox_presence_deferrals set state='woken_due', updated_at_ms=?1
             where input_id=?2 and state='deferred'",
            params![now_ms, inp],
        ))?;
        if changed > 0 {
            db(tx.execute(
                "update inbox set wake_at=?1
                 where input_id=?2 and disposition in ('pending','deferred')
                   and known_at is null and (wake_at is null or wake_at > ?1)",
                params![now_ms, inp],
            ))?;
            woken += 1;
        }
    }

    save_life_state_in_tx(tx, &next_state, now_ms)?;
    if !transitions.is_empty() || expired_locks > 0 || woken > 0 {
        decision::append(
            tx,
            json!({
                "world_life_step": {
                    "world_id": map.world_id,
                    "now_ms": now_ms,
                    "transitions": transitions.len(),
                    "expired_locks": expired_locks,
                    "woken_deferred": woken,
                    "sleep_phase": next_state.sleep.phase.as_str(),
                    "location": next_state.current_location_id,
                }
            }),
        )?;
    }
    Ok(woken)
}

/// Evaluate whether an open-floor group natural join should be suppressed by current world life state.
pub(super) fn should_suppress_group_natural_join_in_tx(
    tx: &Transaction,
    now_ms: i64,
) -> Result<bool, Error> {
    let (cfg, _, _) = load_world_life_config_in_tx(tx)?;
    if !cfg.enabled {
        return Ok(false);
    }
    let Some((map, profile)) = load_active_world_map_and_profile_in_tx(tx)? else {
        return Ok(false);
    };
    let _ = step_world_life_in_tx(tx, now_ms)?;
    let state = load_or_init_life_state_in_tx(tx, &map, &profile, now_ms)?;
    Ok(should_suppress_group_natural_join_by_life(&state))
}

/// Apply presence-driven delayed reply or limited urgent interruption to a newly inserted
/// `pending` inbox row inside the same write transaction.
#[allow(clippy::too_many_arguments)]
pub(super) fn apply_presence_delay_in_tx(
    tx: &Transaction,
    input_id: &str,
    conv: &str,
    actor: &str,
    audience_kind: &str,
    is_owner: bool,
    is_command: bool,
    text: &str,
    now_ms: i64,
) -> Result<PresenceDelayVerdict, Error> {
    let (cfg, _, _) = load_world_life_config_in_tx(tx)?;
    if !cfg.enabled || !cfg.presence_delay_enabled || is_command {
        return Ok(PresenceDelayVerdict::Immediate);
    }
    let Some((map, profile)) = load_active_world_map_and_profile_in_tx(tx)? else {
        return Ok(PresenceDelayVerdict::Immediate);
    };
    let _ = step_world_life_in_tx(tx, now_ms)?;
    let mut state = load_or_init_life_state_in_tx(tx, &map, &profile, now_ms)?;

    // Resolve actor relationship tier (prefer global_social_states, fallback to legacy social_states).
    let person_key = super::world::resolve_person_id_in_tx(tx, actor)?;
    let social_state: silian_world::SocialState = db(tx
        .query_row(
            "select familiarity, trust, warmth, tension, caution_habit
             from global_social_states where person_id=?1",
            [&person_key],
            |r| {
                Ok(silian_world::SocialState {
                    familiarity: r.get(0)?,
                    trust: r.get(1)?,
                    warmth: r.get(2)?,
                    tension: r.get(3)?,
                    caution_habit: r.get::<_, i64>(4)? != 0,
                })
            },
        )
        .optional())?
    .or_else(|| {
        tx.query_row(
            "select familiarity, trust, warmth, tension, caution_habit
             from social_states where person_id=?1 and audience=?2 and group_scope=?3",
            params![
                person_key,
                audience_kind,
                if audience_kind == "group" { conv } else { "" }
            ],
            |r| {
                Ok(silian_world::SocialState {
                    familiarity: r.get(0)?,
                    trust: r.get(1)?,
                    warmth: r.get(2)?,
                    tension: r.get(3)?,
                    caution_habit: r.get::<_, i64>(4)? != 0,
                })
            },
        )
        .optional()
        .ok()
        .flatten()
    })
    .unwrap_or(silian_world::SocialState {
        familiarity: 1000,
        trust: 3000,
        warmth: 3000,
        tension: 0,
        caution_habit: false,
    });
    let tier = silian_world::relationship_tier(&social_state);

    // Count recent unpresented messages from this conversation within urgent_interrupt_window_ms.
    let win_start = now_ms.saturating_sub(cfg.urgent_interrupt_window_ms);
    let mut p_stmt = db(tx.prepare(
        "select payload from inbox
         where conversation=?1 and disposition in ('pending','deferred')
           and known_at is null and received_at >= ?2",
    ))?;
    let payloads: Vec<String> =
        db(db(p_stmt.query_map(params![conv, win_start], |r| r.get(0)))?.collect())?;
    let recent_pending_count = payloads.len();
    let recent_has_urgent = payloads.iter().any(|p| has_urgent_signal(p));

    let last_interrupt_at_ms: Option<i64> = db(tx
        .query_row(
            "select max(interrupted_at_ms) from inbox_presence_deferrals
             where conversation=?1 and state='woken_interrupted' and interrupted_at_ms is not null",
            [conv],
            |r| r.get(0),
        )
        .optional())?
    .flatten();

    let seed = format!("{}:{}:{}", profile.persona_id, map.world_id, conv);
    let input = PresenceDelayInput {
        now_ms,
        conversation: conv,
        audience_kind,
        relationship_tier: tier,
        is_owner,
        is_command,
        text,
        recent_pending_count,
        recent_has_urgent_signal: recent_has_urgent,
        last_interrupt_at_ms,
        seed: &seed,
    };
    let verdict = evaluate_presence_delay(&cfg, &state, &map, &input);

    match &verdict {
        PresenceDelayVerdict::Immediate => {
            state.last_chat_at_ms = Some(now_ms);
            save_life_state_in_tx(tx, &state, now_ms)?;
        }
        PresenceDelayVerdict::DeferUntil {
            until_ms,
            reason_code,
            activity_summary,
        } => {
            // Avoid splitting consecutive messages received during the same sleep/busy/moving
            // window into staggered replies seconds apart: if this conversation already has an
            // active future presence deferral scheduled to wake sooner than `until_ms`, align
            // this message with that earlier wake point (and never push back earlier messages).
            let earliest_future: Option<i64> = db(tx
                .query_row(
                    "select min(d.deferred_until_ms)
                     from inbox_presence_deferrals d
                     join inbox i on i.input_id = d.input_id
                     where d.conversation = ?1
                       and d.state = 'deferred'
                       and d.deferred_until_ms > ?2
                       and i.disposition in ('pending', 'deferred')
                       and i.known_at is null",
                    params![conv, now_ms],
                    |r| r.get(0),
                )
                .optional())?
            .flatten();
            let effective_until = match earliest_future {
                Some(earlier) if earlier < *until_ms => earlier,
                _ => *until_ms,
            };
            db(tx.execute(
                "update inbox set wake_at=case when wake_at is null or wake_at < ?1 then ?1 else wake_at end
                 where input_id=?2 and disposition in ('pending','deferred') and known_at is null",
                params![effective_until, input_id],
            ))?;
            db(tx.execute(
                "insert into inbox_presence_deferrals(
                   input_id,conversation,actor,received_at_ms,deferred_until_ms,reason_code,
                   activity_summary,interrupted_at_ms,interruption_kind,interruption_note,state,updated_at_ms
                 ) values(?1,?2,?3,?4,?5,?6,?7,null,null,null,'deferred',?8)
                 on conflict(input_id) do update set
                   deferred_until_ms=excluded.deferred_until_ms,
                   reason_code=excluded.reason_code,
                   activity_summary=excluded.activity_summary,
                   state='deferred',
                   updated_at_ms=excluded.updated_at_ms",
                params![
                    input_id,
                    conv,
                    actor,
                    now_ms,
                    effective_until,
                    reason_code,
                    activity_summary,
                    now_ms
                ],
            ))?;
            tracing::info!(
                input_id = %input_id,
                conv = %conv,
                reason = %reason_code,
                defer_ms = effective_until.saturating_sub(now_ms),
                "deferred inbound message due to world presence"
            );
        }
        PresenceDelayVerdict::InterruptNow {
            kind,
            reason_code,
            interruption_note,
        } => {
            // Wake all deferred pending messages in this conversation immediately.
            db(tx.execute(
                "update inbox set wake_at=?1
                 where conversation=?2 and disposition in ('pending','deferred') and known_at is null",
                params![now_ms, conv],
            ))?;
            db(tx.execute(
                "update inbox_presence_deferrals
                 set state='woken_interrupted', interrupted_at_ms=?1,
                     interruption_kind=?2, interruption_note=?3, updated_at_ms=?1
                 where conversation=?4 and state='deferred'",
                params![now_ms, kind.as_str(), interruption_note, conv],
            ))?;
            db(tx.execute(
                "insert into inbox_presence_deferrals(
                   input_id,conversation,actor,received_at_ms,deferred_until_ms,reason_code,
                   activity_summary,interrupted_at_ms,interruption_kind,interruption_note,state,updated_at_ms
                 ) values(?1,?2,?3,?4,?4,?5,'',?4,?6,?7,'woken_interrupted',?4)
                 on conflict(input_id) do update set
                   interrupted_at_ms=excluded.interrupted_at_ms,
                   interruption_kind=excluded.interruption_kind,
                   interruption_note=excluded.interruption_note,
                   state='woken_interrupted',
                   updated_at_ms=excluded.updated_at_ms",
                params![
                    input_id,
                    conv,
                    actor,
                    now_ms,
                    reason_code,
                    kind.as_str(),
                    interruption_note
                ],
            ))?;
            // Record a real life event if woken from sleep or pulled from HardBusy.
            if state.sleep.phase.is_sleeping_like() {
                state.sleep.phase = SleepPhase::MidnightWake;
                state.sleep.phase_since_ms = now_ms;
            }
            state.last_chat_at_ms = Some(now_ms);
            save_life_state_in_tx(tx, &state, now_ms)?;
            let cause = format!("wl_intr:{conv}:{now_ms}");
            record_life_event_in_tx(
                tx,
                &cause,
                "interrupted_by_urgent",
                now_ms,
                "private",
                json!({
                    "conversation": conv,
                    "kind": kind.as_str(),
                    "reason": reason_code,
                }),
            )?;
            tracing::info!(
                input_id = %input_id,
                conv = %conv,
                interruption_kind = %kind.as_str(),
                reason = %reason_code,
                "urgent close contact interrupted sleep/busy presence"
            );
        }
    }

    Ok(verdict)
}

pub(super) fn cancel_presence_deferral_in_tx(
    tx: &Transaction,
    input_id: &str,
    now_ms: i64,
) -> Result<(), Error> {
    db(tx.execute(
        "update inbox_presence_deferrals set state='canceled', updated_at_ms=?1
         where input_id=?2 and state='deferred'",
        params![now_ms, input_id],
    ))?;
    Ok(())
}

/// Load L4 situational enrichment from world life state & turn deferral records,
/// and patch an already-projected `PersonaContext`.
/// Read-only `/life` (`/生活`) status summary for QQ slash command (`CAP-01`).
/// Returns `Ok(None)` when `world_life` is disabled or uninitialized so caller can fall back.
pub(super) fn format_life_status_command_in_tx(
    tx: &Transaction,
    now_ms: i64,
) -> Result<Option<String>, Error> {
    let (cfg, _, _) = load_world_life_config_in_tx(tx)?;
    if !cfg.enabled {
        return Ok(None);
    }
    let Some((map, profile)) = load_active_world_map_and_profile_in_tx(tx)? else {
        return Ok(None);
    };
    let state = load_or_init_life_state_in_tx(tx, &map, &profile, now_ms)?;
    let mut lines: Vec<String> = Vec::new();
    lines.push(format!("【{} · 生活状态】", map.display_name));
    if let Some(loc) = format_location_label(&state, &map) {
        lines.push(format!("位置：{loc}"));
    }
    if let Some(block) = &state.active_block {
        lines.push(format!("正在：{}", block.share_summary));
    } else if let Some(sum) = &state.last_block_summary {
        lines.push(format!("刚才：{sum}"));
    } else {
        lines.push("正在：空闲休息".into());
    }
    if let Some(rhythm) = format_sleep_phase_label(&state, now_ms) {
        lines.push(format!("作息：{rhythm}"));
    }
    if cfg.hunger_enabled
        && let Some(hunger) = format_hunger_label(&state, now_ms)
    {
        lines.push(format!("饮食：{hunger}"));
    }
    if let Some(w) = load_weather_snapshot_in_tx(tx, &map.world_id)? {
        lines.push(format!("天气：{}", w.format_label()));
    }
    let today_date = format_local_iso_date(now_ms, map.tz_offset_ms);
    let meals = super::life_parity::load_recent_meals_in_tx(tx, 6).unwrap_or_default();
    let today_meals: Vec<String> = meals
        .iter()
        .filter(|m| m.get("local_date").and_then(Value::as_str) == Some(today_date.as_str()))
        .filter_map(|m| {
            let slot = m
                .get("meal_key")
                .or_else(|| m.get("meal_slot"))
                .and_then(Value::as_str)?;
            let dish = m.get("dish_name").and_then(Value::as_str)?;
            Some(format!("{}:{dish}", meal_label_for_key(slot)))
        })
        .collect();
    if !today_meals.is_empty() {
        lines.push(format!("今日三餐：{}", today_meals.join(" / ")));
    }
    let intentions =
        super::life_parity::load_intentions_for_date_in_tx(tx, &today_date).unwrap_or_default();
    let active_intentions: Vec<String> = intentions
        .iter()
        .take(4)
        .map(|it| it.text.clone())
        .collect();
    if !active_intentions.is_empty() {
        lines.push(format!("今日念头：{}", active_intentions.join("；")));
    }
    let active_lock: Option<String> = db(tx
        .query_row(
            "select title from world_external_locks where state='active' and expires_at_ms>?1 order by acquired_at_ms desc limit 1",
            [now_ms],
            |r| r.get(0),
        )
        .optional())?;
    if let Some(lock_title) = active_lock {
        lines.push(format!("外部活动：{lock_title}"));
    }
    Ok(Some(lines.join("\n")))
}

#[cfg(test)]
pub(super) fn enrich_persona_context_from_world_life_in_tx(
    tx: &Transaction,
    turn_id: &str,
    now_ms: i64,
    persona: &mut PersonaContext,
) -> Result<Option<WorldLifeState>, Error> {
    enrich_persona_context_from_world_life_inner_in_tx(tx, Some(turn_id), true, now_ms, persona)
}

pub(super) fn enrich_persona_context_from_world_life_inner_in_tx(
    tx: &Transaction,
    turn_id: Option<&str>,
    touch_last_chat: bool,
    now_ms: i64,
    persona: &mut PersonaContext,
) -> Result<Option<WorldLifeState>, Error> {
    let (cfg, _, _) = load_world_life_config_in_tx(tx)?;
    if !cfg.enabled {
        return Ok(None);
    }
    let Some((map, profile)) = load_active_world_map_and_profile_in_tx(tx)? else {
        return Ok(None);
    };
    if touch_last_chat {
        let _ = step_world_life_in_tx(tx, now_ms)?;
    }
    let mut state = load_or_init_life_state_in_tx(tx, &map, &profile, now_ms)?;
    if touch_last_chat {
        state.last_chat_at_ms = Some(now_ms);
        save_life_state_in_tx(tx, &state, now_ms)?;
    }

    persona.presence = state.presence;
    if now_ms >= silian_world::MIN_CALENDAR_TS_MS {
        let calendar = classify_calendar_day(
            now_ms,
            map.tz_offset_ms,
            &cfg.external_anchor.holiday_dates,
            &cfg.external_anchor.workday_override_dates,
        );
        persona.calendar_kind_label = Some(calendar.label_zh().to_owned());
    }
    persona.current_location = format_location_label(&state, &map);
    if let Some(w) = load_weather_snapshot_in_tx(tx, &map.world_id)? {
        persona.weather_label = Some(w.format_label());
    }
    persona.sleep_phase_label = format_sleep_phase_label(&state, now_ms);
    if cfg.hunger_enabled {
        persona.hunger_label = format_hunger_label(&state, now_ms);
    }
    let today_date = format_local_iso_date(now_ms, map.tz_offset_ms);
    let yesterday_date = format_yesterday_iso_date(now_ms, map.tz_offset_ms);
    let today_intentions =
        super::life_parity::load_intentions_for_date_in_tx(tx, &today_date).unwrap_or_default();
    let yesterday_diary =
        super::life_parity::load_diary_for_date_in_tx(tx, &yesterday_date).unwrap_or(None);
    persona.daily_life_context = format_daily_life_context(
        &today_intentions,
        yesterday_diary.as_ref(),
        now_ms,
        map.tz_offset_ms,
    );

    // Populate current_activity from world_life_state if none already set by legacy world_activities.
    if persona.current_activity.is_none() {
        if let Some(block) = &state.active_block {
            persona.current_activity = Some(block.share_summary.clone());
        } else if let (Some(sum), Some(ended)) =
            (&state.last_block_summary, state.last_block_ended_ms)
            && now_ms.saturating_sub(ended) <= 30 * 60_000
        {
            persona.current_activity = Some(format!("刚结束：{sum}"));
        }
    }

    // Check deferral/interruption records for inputs attached to this turn.
    if let Some(tid) = turn_id {
        let mut d_stmt = db(tx.prepare(
            "select d.received_at_ms, d.reason_code, d.activity_summary, d.state, d.interruption_note
             from inbox_presence_deferrals d
             join turn_inputs ti on ti.input = d.input_id
             where ti.turn = ?1
             order by d.received_at_ms asc",
        ))?;
        let rows: Vec<(i64, String, String, String, Option<String>)> = db(db(d_stmt
            .query_map([tid], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
            }))?
        .collect())?;

        if let Some(&(earliest_received, _, _, _, _)) = rows.first() {
            let elapsed_min = now_ms.saturating_sub(earliest_received) / 60_000;
            let intr_note = rows.iter().rev().find_map(|(_, _, _, st, note)| {
                (st == "woken_interrupted")
                    .then_some(note.as_deref())
                    .flatten()
                    .filter(|s| !s.trim().is_empty())
            });
            if let Some(note) = intr_note {
                persona.interruption_context = Some(note.to_owned());
            }
            if elapsed_min >= 5 {
                let reason_summary = rows
                    .iter()
                    .find(|(_, _, act, _, _)| !act.trim().is_empty())
                    .map(|(_, _, act, _, _)| act.as_str())
                    .unwrap_or("刚才有事没看手机");
                let time_desc = if elapsed_min >= 60 {
                    let h = elapsed_min / 60;
                    let m = elapsed_min % 60;
                    if m > 0 {
                        format!("约 {h} 小时 {m} 分钟前")
                    } else {
                        format!("约 {h} 小时前")
                    }
                } else {
                    format!("约 {elapsed_min} 分钟前")
                };
                persona.delay_context = Some(format!(
                    "对方最早这条消息是{time_desc}发来的（当时你{reason_summary}），仅作背景参考，不必刻意道歉或每次解释刚才在忙，自然接话即可"
                ));
            }
        }
    }

    Ok(Some(state))
}

pub(super) fn is_natural_closing_enabled_in_tx(tx: &Transaction) -> Result<bool, Error> {
    let (cfg, _, _) = load_world_life_config_in_tx(tx)?;
    Ok(cfg.enabled && cfg.natural_closing_silence)
}

/// Apply post-turn `chat_hold` engagement stickiness inside the turn commit transaction:
/// - Private chats update `chat_engaged_until_ms` (and pause internal non-external `HardBusy`
///   when `Keep`/`Normal`), or clear engagement immediately on `Silent`/`Release`.
/// - Group chats only update an independent per-group short hold window (`group_engaged_until`)
///   and never block background routines or bypass `HardBusy`.
pub(super) fn apply_chat_hold_after_turn_in_tx(
    tx: &Transaction,
    conv: &str,
    audience_kind: &str,
    chat_hold: silian_kernel::ChatHold,
    is_silent: bool,
    reply_text: Option<&str>,
    now_ms: i64,
) -> Result<(), Error> {
    let (cfg, _, _) = load_world_life_config_in_tx(tx)?;
    if !cfg.enabled {
        return Ok(());
    }
    let Some((map, profile)) = load_active_world_map_and_profile_in_tx(tx)? else {
        return Ok(());
    };
    let _ = step_world_life_in_tx(tx, now_ms)?;
    let mut state = load_or_init_life_state_in_tx(tx, &map, &profile, now_ms)?;
    let effective_hold = if is_silent {
        silian_kernel::ChatHold::Release
    } else if chat_hold == silian_kernel::ChatHold::Release
        && reply_text.is_some_and(silian_kernel::reply_ends_with_question)
    {
        silian_kernel::ChatHold::Normal
    } else {
        chat_hold
    };

    if audience_kind == "private" {
        match effective_hold {
            silian_kernel::ChatHold::Release => {
                state.chat_engaged_until_ms = None;
                state.chat_hold_hard_busy_paused = false;
            }
            silian_kernel::ChatHold::Normal | silian_kernel::ChatHold::Keep => {
                let dur = if effective_hold == silian_kernel::ChatHold::Keep {
                    cfg.chat_hold_keep_ms
                } else {
                    cfg.chat_hold_normal_ms
                };
                if dur > 0 {
                    let target = now_ms.saturating_add(dur);
                    let cur = state.chat_engaged_until_ms.unwrap_or(0);
                    state.chat_engaged_until_ms = Some(cur.max(target));
                    if state.active_block.as_ref().is_some_and(|b| {
                        !b.is_external_lock && b.interruptibility == Interruptibility::HardBusy
                    }) {
                        state.chat_hold_hard_busy_paused = true;
                    }
                }
                state.last_chat_at_ms = Some(now_ms);
            }
        }
        save_life_state_in_tx(tx, &state, now_ms)?;
    } else if audience_kind == "group"
        && !is_silent
        && effective_hold != silian_kernel::ChatHold::Release
        && reply_text.is_some()
        && cfg.group_chat_hold_ms > 0
    {
        let target = now_ms.saturating_add(cfg.group_chat_hold_ms);
        let entry = state
            .group_engaged_until
            .entry(conv.to_owned())
            .or_insert(0);
        if target > *entry {
            *entry = target;
        }
        state.prune_group_engaged(now_ms);
        save_life_state_in_tx(tx, &state, now_ms)?;
    }
    Ok(())
}

/// Apply a gentle short wait-for-reply hold after sending a proactive private message.
pub(super) fn apply_proactive_hold_in_tx(tx: &Transaction, now_ms: i64) -> Result<(), Error> {
    let (cfg, _, _) = load_world_life_config_in_tx(tx)?;
    if !cfg.enabled || cfg.proactive_hold_ms <= 0 {
        return Ok(());
    }
    let Some((map, profile)) = load_active_world_map_and_profile_in_tx(tx)? else {
        return Ok(());
    };
    let _ = step_world_life_in_tx(tx, now_ms)?;
    let mut state = load_or_init_life_state_in_tx(tx, &map, &profile, now_ms)?;
    let target = now_ms.saturating_add(cfg.proactive_hold_ms);
    let cur = state.chat_engaged_until_ms.unwrap_or(0);
    state.chat_engaged_until_ms = Some(cur.max(target));
    state.last_chat_at_ms = Some(now_ms);
    save_life_state_in_tx(tx, &state, now_ms)?;
    Ok(())
}

impl Store {
    /// Sync startup `[world_life]` config from TOML. Preserves Admin WebUI overrides when `updated_by='admin'`,
    /// while ALWAYS refreshing locked startup-only paths and weather endpoint security fields.
    pub fn sync_world_life_from_config(
        &self,
        cfg: &WorldLifeConfig,
        now_ms: i64,
    ) -> Result<(), Error> {
        cfg.validate().map_err(|_| Error::Invalid)?;
        self.write(|tx| {
            let existing: Option<(String, String)> = db(tx
                .query_row(
                    "select config_json, updated_by from world_life_config where id=1",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional())?;
            let (final_cfg, updated_by) = match existing {
                Some((raw, by)) if by == "admin" => {
                    let mut saved = serde_json::from_str::<WorldLifeConfig>(&raw)
                        .unwrap_or_else(|_| cfg.clone());
                    // Startup-only locked fields always come from config file to prevent LFI/SSRF.
                    saved.world_map_path = cfg.world_map_path.clone();
                    saved.life_profile_path = cfg.life_profile_path.clone();
                    saved.external_anchor.weather_endpoint =
                        cfg.external_anchor.weather_endpoint.clone();
                    saved.external_anchor.allow_private_endpoint =
                        cfg.external_anchor.allow_private_endpoint;
                    (saved, "admin".to_owned())
                }
                _ => (cfg.clone(), "config".to_owned()),
            };
            let raw = serde_json::to_string(&final_cfg).map_err(|_| Error::Invalid)?;
            db(tx.execute(
                "insert into world_life_config(id,config_json,updated_at,updated_by)
                 values(1,?1,?2,?3)
                 on conflict(id) do update set
                   config_json=excluded.config_json,
                   updated_at=excluded.updated_at,
                   updated_by=excluded.updated_by",
                params![raw, now_ms, updated_by],
            ))?;
            Ok(())
        })
    }

    /// Sync validated world map and life profile packs into `world_maps` and initialize `world_life_state`.
    pub fn sync_world_life_packs(
        &self,
        map: &WorldMapPack,
        map_digest: &str,
        profile: &LifeProfile,
        profile_digest: &str,
        now_ms: i64,
    ) -> Result<(), Error> {
        silian_world::validate_world_map(map)?;
        silian_world::validate_life_profile(profile, map)?;
        self.write(|tx| {
            let map_json = serde_json::to_string(map).map_err(|_| Error::Invalid)?;
            let prof_json = serde_json::to_string(profile).map_err(|_| Error::Invalid)?;
            db(tx.execute(
                "insert into world_maps(world_id,world_rev,map_json,map_digest,profile_json,profile_digest,updated_at)
                 values(?1,?2,?3,?4,?5,?6,?7)
                 on conflict(world_id) do update set
                   world_rev=excluded.world_rev,
                   map_json=excluded.map_json,
                   map_digest=excluded.map_digest,
                   profile_json=excluded.profile_json,
                   profile_digest=excluded.profile_digest,
                   updated_at=excluded.updated_at",
                params![
                    map.world_id,
                    map.world_rev as i64,
                    map_json,
                    map_digest,
                    prof_json,
                    profile_digest,
                    now_ms
                ],
            ))?;
            // Sync timezone metadata in world_head if still default or matching.
            db(tx.execute(
                "update world_head set timezone=?1, tz_offset_ms=?2 where id=1",
                params![map.timezone, map.tz_offset_ms],
            ))?;
            let _ = load_or_init_life_state_in_tx(tx, map, profile, now_ms)?;
            Ok(())
        })
    }

    /// Sync only a validated world map pack into `world_maps` (without overwriting an existing
    /// life profile) and update `world_head` timezone metadata.
    pub fn sync_world_map_only(
        &self,
        map: &WorldMapPack,
        map_digest: &str,
        now_ms: i64,
    ) -> Result<(), Error> {
        silian_world::validate_world_map(map)?;
        self.write(|tx| {
            let map_json = serde_json::to_string(map).map_err(|_| Error::Invalid)?;
            db(tx.execute(
                "insert into world_maps(world_id,world_rev,map_json,map_digest,profile_json,profile_digest,updated_at)
                 values(?1,?2,?3,?4,null,null,?5)
                 on conflict(world_id) do update set
                   world_rev=excluded.world_rev,
                   map_json=excluded.map_json,
                   map_digest=excluded.map_digest,
                   updated_at=excluded.updated_at",
                params![
                    map.world_id,
                    map.world_rev as i64,
                    map_json,
                    map_digest,
                    now_ms
                ],
            ))?;
            db(tx.execute(
                "update world_head set timezone=?1, tz_offset_ms=?2 where id=1",
                params![map.timezone, map.tz_offset_ms],
            ))?;
            Ok(())
        })
    }

    /// Deterministically advance world life state, expire timed-out external locks,
    /// and release any deferred inbox messages whose wait condition cleared.
    /// Returns number of woken deferred messages.
    pub fn step_world_life_now(&self, now_ms: i64) -> Result<usize, Error> {
        self.write(|tx| step_world_life_in_tx(tx, now_ms))
    }

    /// Inspect whether external weather anchor needs an out-of-transaction refresh.
    pub fn weather_refresh_target(
        &self,
        now_ms: i64,
    ) -> Result<Option<WeatherRefreshTarget>, Error> {
        self.write(|tx| {
            let (cfg, _, _) = load_world_life_config_in_tx(tx)?;
            if !cfg.enabled || !cfg.external_anchor.weather_enabled {
                return Ok(None);
            }
            let Some((map, profile)) = load_active_world_map_and_profile_in_tx(tx)? else {
                return Ok(None);
            };
            let (Some(lat), Some(lon)) =
                (map.external_anchor.latitude, map.external_anchor.longitude)
            else {
                return Ok(None);
            };
            if let Some(existing) = load_weather_snapshot_in_tx(tx, &map.world_id)?
                && existing.valid_until_ms > now_ms
            {
                return Ok(None);
            }
            Ok(Some(WeatherRefreshTarget {
                world_id: map.world_id.clone(),
                anchor_label: map.external_anchor.anchor_label.clone(),
                latitude: lat,
                longitude: lon,
                tz_offset_ms: map.tz_offset_ms,
                config: cfg.external_anchor,
                seed: format!("{}:{}", profile.persona_id, map.world_id),
            }))
        })
    }

    /// Persist a weather snapshot fetched outside any SQLite transaction.
    pub fn save_weather_snapshot(
        &self,
        world_id: &str,
        snapshot: &ExternalWeatherSnapshot,
    ) -> Result<(), Error> {
        self.write(|tx| {
            let key = format!("weather:{world_id}");
            let raw = serde_json::to_string(snapshot).map_err(|_| Error::Invalid)?;
            db(tx.execute(
                "insert into world_external_anchors(anchor_key,world_id,kind,source,payload_json,fetched_at_ms,valid_until_ms)
                 values(?1,?2,'weather',?3,?4,?5,?6)
                 on conflict(anchor_key) do update set
                   source=excluded.source,
                   payload_json=excluded.payload_json,
                   fetched_at_ms=excluded.fetched_at_ms,
                   valid_until_ms=excluded.valid_until_ms",
                params![
                    key,
                    world_id,
                    snapshot.source,
                    raw,
                    snapshot.fetched_at_ms,
                    snapshot.valid_until_ms
                ],
            ))?;
            Ok(())
        })
    }

    pub fn load_world_life_state(&self) -> Result<Option<WorldLifeState>, Error> {
        self.write(|tx| {
            let raw: Option<String> = db(tx
                .query_row(
                    "select state_json from world_life_state where id=1",
                    [],
                    |r| r.get(0),
                )
                .optional())?;
            Ok(raw.and_then(|s| serde_json::from_str(&s).ok()))
        })
    }

    /// Test/admin helper to overwrite current world life state directly for deterministic scenarios.
    pub fn set_world_life_state_for_test(
        &self,
        state: &WorldLifeState,
        now_ms: i64,
    ) -> Result<(), Error> {
        self.write(|tx| save_life_state_in_tx(tx, state, now_ms))
    }

    pub fn admin_world_life_overview(&self, now_ms: i64) -> Result<Value, Error> {
        self.write(|tx| {
            let (cfg, updated_at, updated_by) = load_world_life_config_in_tx(tx)?;
            if cfg.enabled {
                let _ = step_world_life_in_tx(tx, now_ms);
            }
            let map_profile = load_active_world_map_and_profile_in_tx(tx)?;
            let state: Option<WorldLifeState> = db(tx
                .query_row(
                    "select state_json from world_life_state where id=1",
                    [],
                    |r| r.get::<_, String>(0),
                )
                .optional())?
            .and_then(|s| serde_json::from_str(&s).ok());
            let weather = map_profile
                .as_ref()
                .map(|(m, _)| load_weather_snapshot_in_tx(tx, &m.world_id))
                .transpose()?
                .flatten();

            let mut lock_stmt = db(tx.prepare(
                "select lock_id, source, title, location_id, interruptibility, share_summary,
                        acquired_at_ms, expires_at_ms, released_at_ms, state
                 from world_external_locks order by acquired_at_ms desc limit 20",
            ))?;
            let locks: Vec<Value> = db(db(lock_stmt.query_map([], |r| {
                Ok(json!({
                    "lock_id": r.get::<_, String>(0)?,
                    "source": r.get::<_, String>(1)?,
                    "title": r.get::<_, String>(2)?,
                    "location_id": r.get::<_, Option<String>>(3)?,
                    "interruptibility": r.get::<_, String>(4)?,
                    "share_summary": r.get::<_, String>(5)?,
                    "acquired_at_ms": r.get::<_, i64>(6)?,
                    "expires_at_ms": r.get::<_, i64>(7)?,
                    "released_at_ms": r.get::<_, Option<i64>>(8)?,
                    "state": r.get::<_, String>(9)?,
                }))
            }))?
            .collect())?;

            let mut def_stmt = db(tx.prepare(
                "select input_id, conversation, actor, received_at_ms, deferred_until_ms,
                        reason_code, activity_summary, interrupted_at_ms, interruption_kind,
                        interruption_note, state, updated_at_ms
                 from inbox_presence_deferrals
                 order by updated_at_ms desc limit 40",
            ))?;
            let deferrals: Vec<Value> = db(db(def_stmt.query_map([], |r| {
                Ok(json!({
                    "input_id": r.get::<_, String>(0)?,
                    "conversation": r.get::<_, String>(1)?,
                    "actor": r.get::<_, String>(2)?,
                    "received_at_ms": r.get::<_, i64>(3)?,
                    "deferred_until_ms": r.get::<_, i64>(4)?,
                    "reason_code": r.get::<_, String>(5)?,
                    "activity_summary": r.get::<_, String>(6)?,
                    "interrupted_at_ms": r.get::<_, Option<i64>>(7)?,
                    "interruption_kind": r.get::<_, Option<String>>(8)?,
                    "interruption_note": r.get::<_, Option<String>>(9)?,
                    "state": r.get::<_, String>(10)?,
                    "updated_at_ms": r.get::<_, i64>(11)?,
                }))
            }))?
            .collect())?;

            let mut ev_stmt = db(tx.prepare(
                "select id, kind, occurred_at, scope, result_json
                 from world_life_events order by rowid desc limit 20",
            ))?;
            let recent_events: Vec<Value> = db(db(ev_stmt.query_map([], |r| {
                let raw: String = r.get(4)?;
                Ok(json!({
                    "id": r.get::<_, String>(0)?,
                    "kind": r.get::<_, String>(1)?,
                    "occurred_at": r.get::<_, i64>(2)?,
                    "scope": r.get::<_, String>(3)?,
                    "detail": serde_json::from_str::<Value>(&raw).unwrap_or(Value::String(raw)),
                }))
            }))?
            .collect())?;

            let map_summary = map_profile.as_ref().map(|(m, p)| {
                json!({
                    "world_id": m.world_id,
                    "world_rev": m.world_rev,
                    "display_name": m.display_name,
                    "timezone": m.timezone,
                    "anchor_label": m.external_anchor.anchor_label,
                    "location_count": m.locations.len(),
                    "edge_count": m.edges.len(),
                    "locations": m.locations,
                    "persona_id": p.persona_id,
                    "home_location_id": p.home_location_id,
                    "sleep_location_id": p.sleep_location_id,
                })
            });

            let tz = map_profile
                .as_ref()
                .map(|(m, _)| m.tz_offset_ms)
                .unwrap_or(silian_world::SHANGHAI_OFFSET_MS);
            let today_date = format_local_iso_date(now_ms, tz);
            let meals = super::life_parity::load_recent_meals_in_tx(tx, 10)?;
            let today_intentions =
                super::life_parity::load_intentions_for_date_in_tx(tx, &today_date)?;
            let recent_diaries = super::life_parity::load_recent_diaries_in_tx(tx, 5)?;
            let daily_used =
                super::life_parity::load_budget_used_in_tx(tx, &today_date, "daily_life")?;
            let meal_used = super::life_parity::load_budget_used_in_tx(tx, &today_date, "meal")?;

            Ok(json!({
                "config": cfg,
                "config_updated_at": updated_at,
                "config_updated_by": updated_by,
                "map": map_summary,
                "state": state,
                "weather": weather,
                "external_locks": locks,
                "deferrals": deferrals,
                "recent_events": recent_events,
                "meals": meals,
                "today_intentions": today_intentions,
                "recent_diaries": recent_diaries,
                "llm_budgets": {
                    "budget_day": today_date,
                    "daily_life_used": daily_used,
                    "daily_life_limit": cfg.daily_life_llm_budget,
                    "meal_used": meal_used,
                    "meal_limit": cfg.meal_daily_llm_budget,
                },
                "now_ms": now_ms,
            }))
        })
    }

    /// Update runtime-tunable `[world_life]` fields via Admin API.
    /// Rejects attempts to tamper with startup-locked paths or weather endpoint security fields.
    pub fn admin_update_world_life_config(
        &self,
        incoming: &WorldLifeConfig,
        locked_map_path: Option<&str>,
        locked_profile_path: Option<&str>,
        locked_weather_endpoint: &str,
        locked_allow_private: bool,
        now_ms: i64,
    ) -> Result<Value, Error> {
        incoming.validate().map_err(|_| Error::Invalid)?;
        if incoming.world_map_path.as_deref() != locked_map_path
            || incoming.life_profile_path.as_deref() != locked_profile_path
            || incoming.external_anchor.weather_endpoint.trim() != locked_weather_endpoint.trim()
            || incoming.external_anchor.allow_private_endpoint != locked_allow_private
        {
            return Err(Error::Invalid);
        }
        self.write(|tx| {
            let raw = serde_json::to_string(incoming).map_err(|_| Error::Invalid)?;
            db(tx.execute(
                "insert into world_life_config(id,config_json,updated_at,updated_by)
                 values(1,?1,?2,'admin')
                 on conflict(id) do update set
                   config_json=excluded.config_json,
                   updated_at=excluded.updated_at,
                   updated_by='admin'",
                params![raw, now_ms],
            ))?;
            decision::append(
                tx,
                json!({"admin_world_life_config_updated": true, "enabled": incoming.enabled, "at": now_ms}),
            )?;
            Ok(json!({
                "config": incoming,
                "updated_at": now_ms,
                "updated_by": "admin",
            }))
        })
    }

    pub fn admin_wake_world_life_pending(
        &self,
        req: &AdminWorldLifeWakeReq,
        now_ms: i64,
    ) -> Result<Value, Error> {
        self.write(|tx| {
            let ids: Vec<String> = if let Some(conv) =
                req.conversation.as_deref().map(str::trim).filter(|s| !s.is_empty())
            {
                let mut stmt = db(tx.prepare(
                    "select input_id from inbox_presence_deferrals
                     where state='deferred' and conversation=?1",
                ))?;
                db(db(stmt.query_map([conv], |r| r.get(0)))?.collect())?
            } else {
                let mut stmt = db(tx.prepare(
                    "select input_id from inbox_presence_deferrals where state='deferred'",
                ))?;
                db(db(stmt.query_map([], |r| r.get(0)))?.collect())?
            };
            let mut woken = 0usize;
            for inp in &ids {
                let changed = db(tx.execute(
                    "update inbox_presence_deferrals set state='woken_manual', updated_at_ms=?1
                     where input_id=?2 and state='deferred'",
                    params![now_ms, inp],
                ))?;
                if changed > 0 {
                    db(tx.execute(
                        "update inbox set wake_at=?1
                         where input_id=?2 and disposition in ('pending','deferred') and known_at is null",
                        params![now_ms, inp],
                    ))?;
                    woken += 1;
                }
            }
            // Also release any drifted pending/deferred inbox rows whose wake_at is still in the future.
            let extra_woken = if let Some(conv) =
                req.conversation.as_deref().map(str::trim).filter(|s| !s.is_empty())
            {
                db(tx.execute(
                    "update inbox set wake_at=?1
                     where conversation=?2 and disposition in ('pending','deferred')
                       and known_at is null and wake_at is not null and wake_at > ?1",
                    params![now_ms, conv],
                ))?
            } else {
                db(tx.execute(
                    "update inbox set wake_at=?1
                     where disposition in ('pending','deferred')
                       and known_at is null and wake_at is not null and wake_at > ?1",
                    params![now_ms],
                ))?
            };
            woken += extra_woken;
            if woken > 0 {
                decision::append(
                    tx,
                    json!({"admin_world_life_manual_wake": woken, "conversation": req.conversation, "at": now_ms}),
                )?;
            }
            Ok(json!({ "woken": woken, "at": now_ms }))
        })
    }

    pub fn admin_acquire_external_activity_lock(
        &self,
        req: &ExternalActivityLockReq,
        now_ms: i64,
    ) -> Result<Value, Error> {
        req.validate().map_err(|_| Error::Invalid)?;
        self.write(|tx| {
            if let Some(loc_id) = req
                .location_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                && let Some((map, _)) = load_active_world_map_and_profile_in_tx(tx)?
                && find_location(&map, loc_id).is_none()
            {
                return Err(Error::Invalid);
            }
            let expires_at = now_ms.saturating_add(req.ttl_ms);
            let lid = req.lock_id.trim();
            db(tx.execute(
                "insert into world_external_locks(
                   lock_id,source,title,location_id,interruptibility,share_summary,
                   acquired_at_ms,expires_at_ms,released_at_ms,state
                 ) values(?1,?2,?3,?4,?5,?6,?7,?8,null,'active')
                 on conflict(lock_id) do update set
                   source=excluded.source,
                   title=excluded.title,
                   location_id=excluded.location_id,
                   interruptibility=excluded.interruptibility,
                   share_summary=excluded.share_summary,
                   expires_at_ms=excluded.expires_at_ms,
                   released_at_ms=null,
                   state='active'",
                params![
                    lid,
                    req.source.trim(),
                    req.title.trim(),
                    req.location_id.as_deref().map(str::trim),
                    req.interruptibility,
                    req.share_summary.trim(),
                    now_ms,
                    expires_at
                ],
            ))?;
            let cause = format!("ext_lock_acq:{lid}:{now_ms}");
            record_life_event_in_tx(
                tx,
                &cause,
                "external_lock_acquired",
                now_ms,
                "public",
                json!({
                    "lock_id": lid,
                    "source": req.source.trim(),
                    "title": req.title.trim(),
                    "interruptibility": req.interruptibility,
                    "expires_at_ms": expires_at,
                }),
            )?;
            let _ = step_world_life_in_tx(tx, now_ms)?;
            decision::append(
                tx,
                json!({"external_lock_acquired": lid, "expires_at_ms": expires_at}),
            )?;
            Ok(json!({
                "lock_id": lid,
                "state": "active",
                "acquired_at_ms": now_ms,
                "expires_at_ms": expires_at,
            }))
        })
    }

    pub fn admin_release_external_activity_lock(
        &self,
        lock_id: &str,
        now_ms: i64,
    ) -> Result<Value, Error> {
        let lid = lock_id.trim();
        if lid.is_empty() {
            return Err(Error::Invalid);
        }
        self.write(|tx| {
            let title_opt: Option<String> = db(tx
                .query_row(
                    "select title from world_external_locks where lock_id=?1 and state='active'",
                    [lid],
                    |r| r.get(0),
                )
                .optional())?;
            let Some(title) = title_opt else {
                return Err(Error::Missing);
            };
            db(tx.execute(
                "update world_external_locks set state='released', released_at_ms=?1
                 where lock_id=?2 and state='active'",
                params![now_ms, lid],
            ))?;
            let cause = format!("ext_lock_rel:{lid}:{now_ms}");
            record_life_event_in_tx(
                tx,
                &cause,
                "external_lock_released",
                now_ms,
                "public",
                json!({"lock_id": lid, "title": title}),
            )?;
            if let Some((map, profile)) = load_active_world_map_and_profile_in_tx(tx)? {
                let mut state = load_or_init_life_state_in_tx(tx, &map, &profile, now_ms)?;
                if state
                    .active_block
                    .as_ref()
                    .is_some_and(|b| b.is_external_lock)
                {
                    state.active_block = None;
                    state.last_block_summary = Some(format!("刚结束了「{title}」"));
                    state.last_block_ended_ms = Some(now_ms);
                    let _ = apply_external_lock_overlay_in_tx(tx, &mut state, now_ms)?;
                    save_life_state_in_tx(tx, &state, now_ms)?;
                }
            }
            let woken = release_deferred_by_reasons_in_tx(
                tx,
                &["hard_busy", "soft_busy"],
                now_ms,
                "woken_due",
            )?;
            decision::append(
                tx,
                json!({"external_lock_released": lid, "woken": woken, "at": now_ms}),
            )?;
            Ok(json!({
                "lock_id": lid,
                "state": "released",
                "woken": woken,
                "released_at_ms": now_ms,
            }))
        })
    }

    pub fn admin_list_shared_world_events(
        &self,
        query: &SharedWorldEventsQuery,
    ) -> Result<Value, Error> {
        let limit = query.limit.unwrap_or(50).clamp(1, 200) as i64;
        let after_ms = query.after_ms.unwrap_or(i64::MIN);
        self.write(|tx| {
            let rows: Vec<SharedWorldEventDto> = if let Some(wid) = query
                .world_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                let mut stmt = db(tx.prepare(
                    "select event_id, world_id, origin_persona_id, location_id, event_kind,
                            summary, visibility, occurred_at_ms
                     from world_shared_events
                     where world_id=?1 and occurred_at_ms > ?2
                     order by occurred_at_ms desc limit ?3",
                ))?;
                db(db(stmt.query_map(params![wid, after_ms, limit], |r| {
                    Ok(SharedWorldEventDto {
                        event_id: r.get(0)?,
                        world_id: r.get(1)?,
                        origin_persona_id: r.get(2)?,
                        location_id: r.get(3)?,
                        event_kind: r.get(4)?,
                        summary: r.get(5)?,
                        visibility: r.get(6)?,
                        occurred_at_ms: r.get(7)?,
                    })
                }))?
                .collect())?
            } else {
                let mut stmt = db(tx.prepare(
                    "select event_id, world_id, origin_persona_id, location_id, event_kind,
                            summary, visibility, occurred_at_ms
                     from world_shared_events
                     where occurred_at_ms > ?1
                     order by occurred_at_ms desc limit ?2",
                ))?;
                db(db(stmt.query_map(params![after_ms, limit], |r| {
                    Ok(SharedWorldEventDto {
                        event_id: r.get(0)?,
                        world_id: r.get(1)?,
                        origin_persona_id: r.get(2)?,
                        location_id: r.get(3)?,
                        event_kind: r.get(4)?,
                        summary: r.get(5)?,
                        visibility: r.get(6)?,
                        occurred_at_ms: r.get(7)?,
                    })
                }))?
                .collect())?
            };
            Ok(json!({ "events": rows, "count": rows.len() }))
        })
    }

    pub fn admin_import_shared_world_events(
        &self,
        req: &SharedWorldEventsImportReq,
        now_ms: i64,
    ) -> Result<Value, Error> {
        if req.events.len() > 200 {
            return Err(Error::Invalid);
        }
        for ev in &req.events {
            ev.validate().map_err(|_| Error::Invalid)?;
        }
        self.write(|tx| {
            let mut added = 0usize;
            let mut duplicate = 0usize;
            for ev in &req.events {
                if record_shared_event_in_tx(tx, ev, now_ms)? {
                    added += 1;
                } else {
                    duplicate += 1;
                }
            }
            if added > 0 {
                decision::append(
                    tx,
                    json!({"shared_world_events_imported": added, "duplicate": duplicate, "at": now_ms}),
                )?;
            }
            Ok(json!({ "added": added, "duplicate": duplicate }))
        })
    }
}
