//! World genesis, deterministic life stepping, social evolution, group/proactive control,
//! `WorldStore` implementation, and `silian world import <bundle.json>`.
use super::*;
use serde::Deserialize;
use serde_json::{Value, json};
use silian_kernel::{
    CommitRef, DecisionStore, RoleGateway, Trigger, WakeKey, WakeKind, WorldBasis, WorldDelta,
    WorldStore, review_proactive_draft,
};
use silian_memory::{Basis, SourceKey, SourceRef};
use silian_world::{
    Activity, ActivitySpec, ActivityStepOutcome, Goal, GoalState, GroupPolicy, Origin, Phase,
    ProactiveConfig, ProactiveContext, ProactiveMode, ProactiveVerdict, SocialBaseline,
    SocialObservation, SocialState, TimedSocialObservation, WorldbookEntry, activity_summary_text,
    advance_with_spec, decay_social_state, evaluate_proactive, local_day, pause_with_spec,
    project_social_at, resume_with_spec, validate_worldbook_entry,
};
use std::collections::BTreeMap;

/// Default Monday anchor from P4 spec: 2026-11-16 09:00 Asia/Shanghai (UTC+8).
pub const DEFAULT_GENESIS_TIME: i64 = 1_794_790_800_000;

/// Idempotently initialize the singleton individual head, default group policies for existing
/// groups, proactive config (off), and migrate existing P2/P3 `reservations` into `world_commitments`.
/// Static activities and materials are configured explicitly via `world import` or `register_activity_material`
/// rather than hardcoding demo scenarios in production genesis.
pub(super) fn ensure_genesis(tx: &Transaction) -> Result<(), Error> {
    let exists: bool = db(tx.query_row(
        "select exists(select 1 from world_head where id=1)",
        [],
        |r| r.get(0),
    ))?;
    if !exists {
        let origin = Origin::default_local();
        let init_clock: Option<i64> = std::env::var("SILIAN_VIRTUAL_CLOCK_START")
            .ok()
            .and_then(|v| v.parse::<i64>().ok());
        db(tx.execute(
            "insert into world_head(id,persona_id,display_name,origin_version,world_kind,rules_version,timezone,tz_offset_ms,world_rev,last_settled_at,virtual_clock)
             values(1,?,?,?,?,?,?,?,1,0,?)",
            params![
                origin.persona_id,
                origin.display_name,
                origin.origin_version as i64,
                origin.world_kind,
                origin.rules_version as i64,
                origin.timezone,
                origin.tz_offset_ms,
                init_clock,
            ],
        ))?;
        let origin_payload = serde_json::to_string(&origin).map_err(|_| Error::Invalid)?;
        let origin_digest = silian_memory::sha256_hex(origin_payload.as_bytes());
        db(tx.execute(
            "insert or ignore into world_materials values('genesis','origin','default',2,'global','active',?,?,0)",
            params![origin_payload, origin_digest],
        ))?;
        db(tx.execute(
            "insert or ignore into world_material_versions values('genesis','origin','default',2,?)",
            [origin_digest],
        ))?;
        db(tx.execute(
            "insert or ignore into world_life_events values(?,?,null,'genesis',0,0,'public',?)",
            params![
                uid(),
                "genesis:v1",
                json!({"persona_id": origin.persona_id}).to_string()
            ],
        ))?;
        db(tx.execute(
            "insert or ignore into proactive_config(id,mode) values(1,'off')",
            [],
        ))?;
    }
    if let Ok(raw) = std::env::var("SILIAN_VIRTUAL_CLOCK_START")
        && let Ok(start) = raw.parse::<i64>()
    {
        db(tx.execute(
            "update world_head set virtual_clock=? where id=1 and virtual_clock is null and last_settled_at=0",
            [start],
        ))?;
    }
    // Ensure every existing group conversation has a default policy (enabled, compatible with P1-P3).
    db(tx.execute(
        "insert or ignore into group_policies(conversation,enabled,require_mention,cooldown_ms,last_reply_at)
         select id,1,0,0,null from conversations where kind='group'",
        [],
    ))?;
    // Carry over any pre-existing P2/P3 reservations into world_commitments idempotently.
    db(tx.execute(
        "insert or ignore into world_commitments(id,turn,beneficiary,conversation,resource,start,end,condition_text,state,updated_at)
         select 'res:'||r.turn,r.turn,i.actor,i.conversation,r.resource,r.start,r.end,i.payload,'made',coalesce(i.known_at,i.received_at)
         from reservations r join turns t on t.id=r.turn join inbox i on i.input_id=t.input",
        [],
    ))?;
    Ok(())
}

pub(super) fn load_activity_spec(
    tx: &Transaction,
    activity_id: &str,
) -> Result<ActivitySpec, Error> {
    let raw: Option<String> = db(tx
        .query_row(
            "select payload from world_materials
             where kind='activity_spec' and id=?1 and state='active'
             order by rev desc limit 1",
            [activity_id],
            |r| r.get(0),
        )
        .optional())?;
    let Some(payload) = raw else {
        return Ok(ActivitySpec::default());
    };
    Ok(serde_json::from_str::<ActivitySpec>(&payload).unwrap_or_default())
}

pub(super) fn load_activity(tx: &Transaction, id: &str) -> Result<Option<Activity>, Error> {
    db(tx
        .query_row(
            "select id,goal,phase,step,spent_ms,running_since,rule_rev from world_activities where id=?",
            [id],
            |r| {
                let phase_str: String = r.get(2)?;
                let step: i64 = r.get(3)?;
                let rule_rev: i64 = r.get(6)?;
                Ok(Activity {
                    id: r.get(0)?,
                    goal: r.get(1)?,
                    phase: Phase::parse(&phase_str).unwrap_or(Phase::Planned),
                    step: step.max(0) as u32,
                    spent_ms: r.get(4)?,
                    running_since: r.get(5)?,
                    rule_rev: rule_rev.max(1) as u64,
                })
            },
        )
        .optional())
}

pub(super) fn load_running_activity(tx: &Transaction) -> Result<Option<Activity>, Error> {
    let id: Option<String> = db(tx
        .query_row(
            "select id from world_activities where phase='running' order by rowid limit 1",
            [],
            |r| r.get(0),
        )
        .optional())?;
    match id {
        Some(id) => load_activity(tx, &id),
        None => Ok(None),
    }
}

fn save_activity(tx: &Transaction, act: &Activity) -> Result<(), Error> {
    db(tx.execute(
        "update world_activities set phase=?,step=?,spent_ms=?,running_since=?,rule_rev=? where id=?",
        params![
            act.phase.as_str(),
            i64::from(act.step),
            act.spent_ms,
            act.running_since,
            act.rule_rev as i64,
            act.id,
        ],
    ))?;
    Ok(())
}

fn record_life_event(
    tx: &Transaction,
    cause_key: &str,
    kind: &str,
    occurred_at: i64,
    scope: &str,
    result_json: Value,
) -> Result<Option<String>, Error> {
    let existing: Option<String> = db(tx
        .query_row(
            "select id from world_life_events where cause_key=?",
            [cause_key],
            |r| r.get(0),
        )
        .optional())?;
    if existing.is_some() {
        return Ok(None);
    }
    let prev: Option<String> = db(tx
        .query_row(
            "select id from world_life_events order by rowid desc limit 1",
            [],
            |r| r.get(0),
        )
        .optional())?;
    let id = uid();
    db(tx.execute(
        "insert into world_life_events values(?,?,?,?,?,?,?,?)",
        params![
            id,
            cause_key,
            prev,
            kind,
            occurred_at,
            occurred_at,
            scope,
            result_json.to_string(),
        ],
    ))?;
    Ok(Some(id))
}

fn record_step_outcomes(
    tx: &Transaction,
    act: &Activity,
    outcomes: &[ActivityStepOutcome],
) -> Result<(), Error> {
    for o in outcomes {
        let cause = format!("step:{}:{}:{}", act.id, act.rule_rev, o.step);
        record_life_event(
            tx,
            &cause,
            "activity_step",
            o.completed_at,
            "public",
            json!({
                "activity": act.id,
                "rule_rev": act.rule_rev,
                "step": o.step,
                "summary": o.summary,
                "public_fact": o.public_fact,
            }),
        )?;
    }
    Ok(())
}

fn collect_activity_outcomes(
    tx: &Transaction,
    act: &Activity,
) -> Result<Vec<ActivityStepOutcome>, Error> {
    let prefix = format!("step:{}:{}:%", act.id, act.rule_rev);
    let mut stmt = db(tx.prepare(
        "select occurred_at,result_json from world_life_events where cause_key like ? order by rowid",
    ))?;
    let rows: Vec<(i64, String)> =
        db(db(stmt.query_map([prefix], |r| Ok((r.get(0)?, r.get(1)?))))?.collect())?;
    let mut out = Vec::new();
    for (at, raw) in rows {
        if let Ok(v) = serde_json::from_str::<Value>(&raw) {
            out.push(ActivityStepOutcome {
                step: v.get("step").and_then(Value::as_u64).unwrap_or(0) as u32,
                completed_at: at,
                summary: v
                    .get("summary")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned(),
                public_fact: v
                    .get("public_fact")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
            });
        }
    }
    Ok(out)
}

fn persist_activity_end_summary(
    tx: &Transaction,
    act: &Activity,
    finished_at: i64,
    summary_override: Option<&str>,
) -> Result<String, Error> {
    let end_cause = format!("end:{}:{}", act.id, act.rule_rev);
    let end_event_id = record_life_event(
        tx,
        &end_cause,
        "activity_completed",
        finished_at,
        "public",
        json!({"activity": act.id, "goal": act.goal, "spent_ms": act.spent_ms, "step": act.step}),
    )?;
    let source_id = format!("act-sum:{}:{}", act.id, act.rule_rev);
    if end_event_id.is_some() {
        let tz_offset_ms: i64 = db(tx
            .query_row("select tz_offset_ms from world_head where id=1", [], |r| {
                r.get(0)
            })
            .optional())?
        .unwrap_or(silian_world::SHANGHAI_OFFSET_MS);
        let finished_anchor = silian_world::format_local_datetime_hm(finished_at, tz_offset_ms);
        let outcomes = collect_activity_outcomes(tx, act)?;
        let raw_summary = summary_override
            .map(str::to_owned)
            .unwrap_or_else(|| activity_summary_text(act, &outcomes, true));
        let summary_text = match finished_anchor.as_deref() {
            Some(anchor) if !raw_summary.contains(anchor) => format!("[{anchor}] {raw_summary}"),
            _ => raw_summary,
        };
        // Store the activity summary in memory_sources (idempotent on primary key).
        // Group 'g' gets the public summary if share='public' so group & private readers can query it.
        let share: String = db(tx
            .query_row(
                "select share from world_activities where id=?",
                [&act.id],
                |r| r.get(0),
            )
            .optional())?
        .unwrap_or_else(|| "public".into());
        let (inst, scope, room, person) = {
            let onebot_route: Option<(String, String)> = db(tx
                .query_row(
                    "select instance, self_id from channel_routes order by (state='ready') desc, rowid desc limit 1",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional())?;
            if let Some((ri, sid)) = onebot_route {
                let ns = format!("onebot:{ri}:{sid}");
                if share == "public" {
                    let group_room: Option<String> = db(tx
                        .query_row(
                            "select conversation from conversation_routes
                             where channel_kind='onebot' and route_instance=?1 and self_id=?2 and peer_kind='group'
                             order by rowid asc limit 1",
                            params![ri, sid],
                            |r| r.get(0),
                        )
                        .optional())?;
                    if let Some(groom) = group_room {
                        (ns, "group", groom, None::<String>)
                    } else {
                        ("local:dev".into(), "group", "g".into(), None::<String>)
                    }
                } else {
                    let priv_room: Option<(String, String)> = db(tx
                        .query_row(
                            "select cr.conversation, cr.peer_id from conversation_routes cr
                             where cr.channel_kind='onebot' and cr.route_instance=?1 and cr.self_id=?2 and cr.peer_kind='private'
                             order by rowid asc limit 1",
                            params![ri, sid],
                            |r| Ok((r.get(0)?, r.get(1)?)),
                        )
                        .optional())?;
                    if let Some((proom, puid)) = priv_room {
                        let actor = format!("{ns}:user:{puid}");
                        let p: String = db(tx.query_row(
                            "select coalesce((select person from memory_bindings where actor=?1),'person:'||?1)",
                            [&actor],
                            |r| r.get(0),
                        ))?;
                        (ns, "private", proom, Some(p))
                    } else {
                        (
                            "local:dev".into(),
                            "private",
                            "dm-a".into(),
                            Some("person:a".to_owned()),
                        )
                    }
                }
            } else if share == "public" {
                ("local:dev".into(), "group", "g".into(), None::<String>)
            } else {
                (
                    "local:dev".into(),
                    "private",
                    "dm-a".into(),
                    Some("person:a".to_owned()),
                )
            }
        };
        db(tx.execute(
            "insert or ignore into memory_sources(instance,kind,id,rev,scope,room,speaker,person,known_at,state,text)
             values(?1,'activity_summary',?2,1,?3,?4,null,?5,?6,'active',?7)",
            params![inst, source_id, scope, room, person, finished_at, summary_text],
        ))?;
        db(tx.execute(
            "update world_activities set summary_source_id=? where id=?",
            params![source_id, act.id],
        ))?;
        // Register a proactive share reason if a target is configured (gated later by mode/budget/quiet).
        let cfg: Option<(String, Option<String>, Option<String>)> = db(tx
            .query_row(
                "select mode,target_conversation,target_actor from proactive_config where id=1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional())?;
        if let Some((mode, Some(target_conv), Some(target_actor))) = cfg
            && mode != "off"
        {
            let (ck, ri, sid, _, _) = super::onebot::lookup_conversation_route(tx, &target_conv)?;
            let route_prefix = if ck == "onebot" {
                format!("onebot:{ri}:{sid}")
            } else {
                "local".into()
            };
            let (title, share): (String, String) = db(tx
                .query_row(
                    "select title,share from world_activities where id=?",
                    [&act.id],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional())?
            .unwrap_or_else(|| (act.id.clone(), "public".into()));
            let _ = share;
            let reason_key = format!(
                "{route_prefix}:{target_conv}:activity_completed:{}:1",
                act.id
            );
            let share_text = match finished_anchor.as_deref() {
                Some(anchor) => format!("于 {anchor} 完成了「{title}」：{summary_text}"),
                None => format!("完成了「{title}」：{summary_text}"),
            };
            let expires_at = finished_at.saturating_add(6 * 3600 * 1000);
            db(tx.execute(
                "insert or ignore into proactive_reasons values(?,?,?,?,?,?,'activity_summary',?,1,?,?,1,'pending',null,?)",
                params![
                    reason_key,
                    target_conv,
                    target_actor,
                    act.goal,
                    share_text,
                    inst,
                    source_id,
                    finished_at,
                    expires_at,
                    finished_at,
                ],
            ))?;
            let pwake = WakeKey {
                owner: reason_key,
                kind: WakeKind::ProactiveReason,
                rev: 1,
            };
            db(tx.execute(
                "insert or ignore into world_wakes values(?,?,?,?,?,?, 'pending',?)",
                params![
                    pwake.key_string(),
                    pwake.owner,
                    pwake.kind.as_str(),
                    pwake.rev as i64,
                    finished_at,
                    expires_at,
                    finished_at,
                ],
            ))?;
        }
    }
    Ok(source_id)
}

/// Pause any currently running activity when an authorized inbound turn opens.
/// Saves confirmed progress up to `now`, clears `running_since`, and schedules a resume wake.
pub(super) fn pause_running_for_inbound(
    tx: &Transaction,
    input_id: &str,
    conv_kind: &str,
    now: i64,
) -> Result<(), Error> {
    let Some(act) = load_running_activity(tx)? else {
        return Ok(());
    };
    let spec = load_activity_spec(tx, &act.id)?;
    let delta = pause_with_spec(&act, &spec, now)?;
    record_step_outcomes(tx, &delta.next_activity, &delta.completed_steps)?;
    save_activity(tx, &delta.next_activity)?;
    if delta.finished {
        db(tx.execute(
            "update world_goals set state='completed',updated_at=? where id=?",
            params![now, delta.next_activity.goal],
        ))?;
        persist_activity_end_summary(tx, &delta.next_activity, now, None)?;
    } else {
        // Record sanitized interruption cause (never include private speaker or text in public scope).
        let cause = format!("interrupt:{}:{}", act.id, input_id);
        let scope = if conv_kind == "private" {
            "private_interruption"
        } else {
            "group_interruption"
        };
        record_life_event(
            tx,
            &cause,
            "activity_paused",
            now,
            scope,
            json!({
                "activity": act.id,
                "step": delta.next_activity.step,
                "spent_ms": delta.next_activity.spent_ms,
                "public_reason": "中间暂停处理了其他事务",
            }),
        )?;
        // Cancel superseded running boundary wakes and schedule resume opportunity after 5 minutes.
        db(tx.execute(
            "update world_wakes set state='canceled',updated_at=? where owner=? and kind='activity_boundary' and state='pending'",
            params![now, act.goal],
        ))?;
        let next_rev: i64 = db(tx.query_row(
            "select coalesce(max(rev),0)+1 from world_wakes where owner=?",
            [&act.goal],
            |r| r.get(0),
        ))?;
        let r_wake = WakeKey {
            owner: act.goal.clone(),
            kind: WakeKind::ResumeOpportunity,
            rev: next_rev as u64,
        };
        let resume_at = now.saturating_add(5 * 60_000);
        let deadline = now.saturating_add(2 * 3600 * 1000);
        db(tx.execute(
            "insert or ignore into world_wakes values(?,?,?,?,?,?,'pending',?)",
            params![
                r_wake.key_string(),
                r_wake.owner,
                r_wake.kind.as_str(),
                next_rev,
                resume_at,
                deadline,
                now,
            ],
        ))?;
    }
    Ok(())
}

/// Build audience-safe public facts describing confirmed life progress and calendar availability.
pub(super) fn audience_life_facts(
    tx: &Transaction,
    audience: &str,
    audience_kind: &str,
    now: i64,
) -> Result<Vec<String>, Error> {
    let mut facts = Vec::new();
    let mut stmt = db(
        tx.prepare("select id,title from world_activities where share='public' order by rowid")
    )?;
    let act_rows: Vec<(String, String)> =
        db(db(stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?))))?.collect())?;
    for (act_id, title) in act_rows {
        let Some(act) = load_activity(tx, &act_id)? else {
            continue;
        };
        let spec = load_activity_spec(tx, &act.id)?;
        let outcomes = collect_activity_outcomes(tx, &act)?;
        let spent_min = act.spent_ms / 60_000;
        let paused_before: bool = db(tx.query_row(
            "select exists(select 1 from world_life_events where kind='activity_paused' and cause_key like ?1)",
            [format!("interrupt:{}:%", act.id)],
            |r| r.get(0),
        ))?;
        if act.phase == Phase::Completed {
            let text = activity_summary_text(&act, &outcomes, true);
            facts.push(text);
        } else if !outcomes.is_empty() {
            let step_facts: Vec<String> = outcomes
                .iter()
                .filter_map(|o| o.public_fact.clone())
                .collect();
            let pause_note = if paused_before {
                "中间曾暂停处理了其他事务，"
            } else {
                ""
            };
            facts.push(format!(
                "活动「{}」进展（已投入 {} 分钟）：{}目前已完成第 {}/{} 步（{}），后续步骤待续。",
                title,
                spent_min,
                pause_note,
                act.step,
                spec.total_steps,
                step_facts.join("；")
            ));
        } else if act.phase == Phase::Running || act.phase == Phase::Paused {
            facts.push(format!(
                "活动「{}」进展（已投入 {} 分钟）：刚起步，尚未得出阶段结果。",
                title, spent_min
            ));
        }
    }
    // Public calendar availability notice (NEVER exposes counterparty identity or private reason!).
    let busy_count: i64 = db(tx.query_row(
        "select count(*) from reservations where end>?",
        [now],
        |r| r.get(0),
    ))?;
    if busy_count > 0 && audience_kind == "group" {
        facts.push("日程可用性：已有确认时段占用，若时间冲突我们可以另约其他时段。".into());
    }
    let _ = audience;
    Ok(facts)
}

/// Format `/生活 状态` command response for the current audience.
pub(super) fn life_status_reply(
    tx: &Transaction,
    audience_kind: &str,
    now: i64,
) -> Result<String, Error> {
    let persona: String = db(tx.query_row(
        "select display_name from world_head where id=1",
        [],
        |r| r.get(0),
    ))?;
    let mut parts = vec![format!("身份：{persona}")];
    let mut stmt = db(tx.prepare("select id from world_activities order by rowid"))?;
    let act_ids: Vec<String> = db(db(stmt.query_map([], |r| r.get(0)))?.collect())?;
    for act_id in act_ids {
        if let Some(act) = load_activity(tx, &act_id)? {
            let spec = load_activity_spec(tx, &act.id)?;
            let spent_min = act.spent_ms / 60_000;
            parts.push(format!(
                "活动 {}：状态={}，步数={}/{}，已投入={}分钟",
                act.id,
                act.phase.as_str(),
                act.step,
                spec.total_steps,
                spent_min
            ));
            let outcomes = collect_activity_outcomes(tx, &act)?;
            for o in outcomes {
                if let Some(f) = o.public_fact {
                    parts.push(f);
                }
            }
        }
    }
    let next_due: Option<i64> = db(tx
        .query_row(
            "select min(due_at) from world_wakes where state='pending'",
            [],
            |r| r.get(0),
        )
        .optional())?
    .flatten();
    if let Some(due) = next_due {
        parts.push(format!("下次唤醒：{due}"));
    }
    let _ = (audience_kind, now);
    Ok(parts.join("；"))
}

/// Read `global_social_states` for `person_id`, applying 48h `tension` natural decay up to `now`
/// and checking read-only `caution_habit` recovery when decayed tension drops below 1500.
pub(super) fn load_decayed_global_social_state_in_tx(
    tx: &Transaction,
    person_id: &str,
    now: i64,
) -> Result<Option<SocialState>, Error> {
    type Row = (i32, i32, i32, i32, i64, Option<i64>);
    let row: Option<Row> = db(tx
        .query_row(
            "select familiarity, trust, warmth, tension, caution_habit, last_observation_at
             from global_social_states where person_id=?1",
            [person_id],
            |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                ))
            },
        )
        .optional())?;
    let Some((familiarity, trust, warmth, tension, caution_i64, last_at)) = row else {
        return Ok(None);
    };
    let stored = SocialState {
        familiarity,
        trust,
        warmth,
        tension,
        caution_habit: caution_i64 != 0,
    };
    let mut decayed = decay_social_state(&stored, last_at, now);
    if decayed.caution_habit && decayed.tension < 1500 {
        let mut stmt = db(tx.prepare(
            "select kind, valence, intensity, retracted, occurred_at
             from social_observations
             where (person_id=?1
                    or person_id in (select 'person:'||actor from memory_bindings where person=?1))
               and (valid_until is null or valid_until>?2)
             order by occurred_at, rowid",
        ))?;
        let timed_obs: Vec<TimedSocialObservation> =
            db(db(stmt.query_map(params![person_id, now], |r| {
                Ok(TimedSocialObservation {
                    obs: SocialObservation {
                        kind: r.get(0)?,
                        valence: r.get(1)?,
                        intensity: r.get(2)?,
                        retracted: r.get::<_, i64>(3)? != 0,
                    },
                    occurred_at: r.get(4)?,
                })
            }))?
            .collect())?;
        drop(stmt);
        if !timed_obs.is_empty() {
            let baseline: SocialBaseline = db(tx
                .query_row(
                    "select familiarity, trust, warmth, tension from global_social_baselines where person_id=?1",
                    [person_id],
                    |r| {
                        Ok(SocialBaseline {
                            familiarity: r.get(0)?,
                            trust: r.get(1)?,
                            warmth: r.get(2)?,
                            tension: r.get(3)?,
                        })
                    },
                )
                .optional())?
            .unwrap_or_default();
            let projected = project_social_at(&baseline, &timed_obs, now);
            decayed.caution_habit = projected.caution_habit;
            decayed.tension = projected.tension;
        }
    }
    Ok(Some(decayed))
}

/// Resolve an actor ID to its canonical `person_id` via `memory_bindings` (fallback `'person:' || actor`).
pub(super) fn resolve_person_id_in_tx(tx: &Transaction, actor: &str) -> Result<String, Error> {
    db(tx.query_row(
        "select coalesce((select person from memory_bindings where actor=?1),'person:'||?1)",
        [actor],
        |r| r.get(0),
    ))
}

/// Recompute and persist global person-unique `global_social_states` for `person_id` from
/// `global_social_baselines` + all non-retracted, valid `social_observations` across all audiences
/// (including historical observations recorded under `'person:' || actor` before binding).
/// Mirrors the canonical state to legacy `social_states(person_id, 'private', '')` for P4/NF compatibility.
pub(super) fn recompute_global_social_state(
    tx: &Transaction,
    person_id: &str,
    now: i64,
) -> Result<SocialState, Error> {
    let baseline: SocialBaseline = db(tx
        .query_row(
            "select familiarity,trust,warmth,tension from global_social_baselines
             where person_id=?1",
            [person_id],
            |r| {
                Ok(SocialBaseline {
                    familiarity: r.get(0)?,
                    trust: r.get(1)?,
                    warmth: r.get(2)?,
                    tension: r.get(3)?,
                })
            },
        )
        .optional())?
    .or(db(tx
        .query_row(
            "select familiarity,trust,warmth,tension from global_social_baselines
             where person_id in (select 'person:'||actor from memory_bindings where person=?1)
             order by updated_at desc, person_id asc limit 1",
            [person_id],
            |r| {
                Ok(SocialBaseline {
                    familiarity: r.get(0)?,
                    trust: r.get(1)?,
                    warmth: r.get(2)?,
                    tension: r.get(3)?,
                })
            },
        )
        .optional())?)
    .unwrap_or_default();

    type ObsRow = (SocialObservation, String, String, i64);
    let mut stmt = db(tx.prepare(
        "select kind,valence,intensity,retracted,audience,group_scope,occurred_at
         from social_observations
         where (person_id=?1
                or person_id in (select 'person:'||actor from memory_bindings where person=?1))
           and (valid_until is null or valid_until>?2)
         order by occurred_at,rowid",
    ))?;
    let rows: Vec<ObsRow> = db(db(stmt.query_map(params![person_id, now], |r| {
        Ok((
            SocialObservation {
                kind: r.get(0)?,
                valence: r.get(1)?,
                intensity: r.get(2)?,
                retracted: r.get::<_, i64>(3)? != 0,
            },
            r.get::<_, String>(4)?,
            r.get::<_, String>(5)?,
            r.get::<_, i64>(6)?,
        ))
    }))?
    .collect())?;
    drop(stmt);

    let timed_obs: Vec<TimedSocialObservation> = rows
        .iter()
        .map(|(o, _, _, at)| TimedSocialObservation {
            obs: o.clone(),
            occurred_at: *at,
        })
        .collect();
    let mut private_interactions = 0i64;
    let mut group_interactions = 0i64;
    let mut last_at: Option<i64> = None;
    let mut last_audience: Option<String> = None;
    let mut last_group_scope: Option<String> = None;
    for (o, aud, gscope, at) in &rows {
        if o.retracted {
            continue;
        }
        if aud == "private" {
            private_interactions += 1;
        } else {
            group_interactions += 1;
        }
        if last_at.is_none_or(|prev| *at >= prev) {
            last_at = Some(*at);
            last_audience = Some(aud.clone());
            last_group_scope = if gscope.is_empty() {
                None
            } else {
                Some(gscope.clone())
            };
        }
    }

    let state = project_social_at(&baseline, &timed_obs, now);

    db(tx.execute(
        "insert into global_social_states(
            person_id,familiarity,trust,warmth,tension,caution_habit,revision,
            last_observation_at,private_interactions,group_interactions,last_audience,last_group_scope
         ) values(?1,?2,?3,?4,?5,?6,1,?7,?8,?9,?10,?11)
         on conflict(person_id) do update set
           familiarity=excluded.familiarity,
           trust=excluded.trust,
           warmth=excluded.warmth,
           tension=excluded.tension,
           caution_habit=excluded.caution_habit,
           revision=global_social_states.revision+1,
           last_observation_at=excluded.last_observation_at,
           private_interactions=excluded.private_interactions,
           group_interactions=excluded.group_interactions,
           last_audience=excluded.last_audience,
           last_group_scope=excluded.last_group_scope",
        params![
            person_id,
            state.familiarity,
            state.trust,
            state.warmth,
            state.tension,
            i64::from(state.caution_habit),
            last_at,
            private_interactions,
            group_interactions,
            last_audience,
            last_group_scope,
        ],
    ))?;

    // Compatibility mirror into legacy `social_states(person_id, 'private', '')` (never writes spurious group rows).
    db(tx.execute(
        "insert into social_states(person_id,audience,group_scope,familiarity,trust,warmth,tension,caution_habit,revision,last_observation_at)
         values(?1,'private','',?2,?3,?4,?5,?6,1,?7)
         on conflict(person_id,audience,group_scope) do update set
           familiarity=excluded.familiarity,
           trust=excluded.trust,
           warmth=excluded.warmth,
           tension=excluded.tension,
           caution_habit=excluded.caution_habit,
           revision=social_states.revision+1,
           last_observation_at=excluded.last_observation_at",
        params![
            person_id,
            state.familiarity,
            state.trust,
            state.warmth,
            state.tension,
            i64::from(state.caution_habit),
            last_at,
        ],
    ))?;

    tracing::debug!(
        person_id,
        familiarity = state.familiarity,
        trust = state.trust,
        warmth = state.warmth,
        tension = state.tension,
        caution_habit = state.caution_habit,
        private_interactions,
        group_interactions,
        "recomputed global social state"
    );
    Ok(state)
}

/// Deterministic `v10 -> v11` backfill merging legacy per-occasion `social_baselines` and
/// replaying all `social_observations` into `global_social_baselines` and `global_social_states`.
pub(super) fn backfill_v11_in_tx(tx: &Transaction, now: i64) -> Result<(), Error> {
    let mut p_stmt = db(tx.prepare(
        "select person_id from social_baselines
         union select person_id from social_observations
         union select person_id from social_states
         order by 1",
    ))?;
    let persons: Vec<String> = db(db(p_stmt.query_map([], |r| r.get(0)))?.collect())?;
    drop(p_stmt);

    for pid in persons {
        type BaseRow = (
            String,
            String,
            i64,
            i64,
            i64,
            i64,
            String,
            String,
            i64,
            String,
            i64,
        );
        let mut b_stmt = db(tx.prepare(
            "select audience,group_scope,familiarity,trust,warmth,tension,
                    asserted_by,review_state,rev,source_ref,updated_at
             from social_baselines
             where person_id=?1
             order by (audience='private' and group_scope='') desc, updated_at desc, rev desc, group_scope asc",
        ))?;
        let base_rows: Vec<BaseRow> = db(db(b_stmt.query_map([&pid], |r| {
            Ok((
                r.get(0)?,
                r.get(1)?,
                r.get(2)?,
                r.get(3)?,
                r.get(4)?,
                r.get(5)?,
                r.get(6)?,
                r.get(7)?,
                r.get(8)?,
                r.get(9)?,
                r.get(10)?,
            ))
        }))?
        .collect())?;
        drop(b_stmt);

        let has_baseline = !base_rows.is_empty();
        if let Some((
            aud,
            gscope,
            mut fam,
            trust,
            warmth,
            _,
            asserted_by,
            review_state,
            rev,
            source_ref,
            updated_at,
        )) = base_rows.first().cloned()
        {
            let max_tension = base_rows.iter().map(|r| r.5).max().unwrap_or(0);
            if !(aud == "private" && gscope.is_empty()) {
                fam = base_rows.iter().map(|r| r.2).max().unwrap_or(fam);
            }
            db(tx.execute(
                "insert or ignore into global_social_baselines(
                    person_id,familiarity,trust,warmth,tension,asserted_by,review_state,rev,source_ref,updated_at
                 ) values(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10)",
                params![
                    pid,
                    fam.clamp(0, 10000),
                    trust.clamp(0, 10000),
                    warmth.clamp(0, 10000),
                    max_tension.clamp(0, 10000),
                    asserted_by,
                    review_state,
                    rev,
                    source_ref,
                    updated_at,
                ],
            ))?;
        }

        let obs_count: i64 = db(tx.query_row(
            "select count(*) from social_observations where person_id=?1",
            [&pid],
            |r| r.get(0),
        ))?;
        if has_baseline || obs_count > 0 {
            let _ = recompute_global_social_state(tx, &pid, now)?;
        } else {
            // Preserve any manually seeded legacy social_states row that had no baseline/observations.
            type LegacyStateRow = (i64, i64, i64, i64, i64, i64, Option<i64>, String, String);
            let legacy_state: Option<LegacyStateRow> = db(tx
                .query_row(
                    "select familiarity,trust,warmth,tension,caution_habit,revision,last_observation_at,audience,group_scope
                     from social_states
                     where person_id=?1
                     order by (audience='private' and group_scope='') desc, coalesce(last_observation_at,0) desc, revision desc
                     limit 1",
                    [&pid],
                    |r| {
                        Ok((
                            r.get(0)?,
                            r.get(1)?,
                            r.get(2)?,
                            r.get(3)?,
                            r.get(4)?,
                            r.get(5)?,
                            r.get(6)?,
                            r.get(7)?,
                            r.get(8)?,
                        ))
                    },
                )
                .optional())?;
            if let Some((fam, trust, warmth, tension, caution, rev, last_at, aud, gscope)) =
                legacy_state
            {
                let lg = if gscope.is_empty() {
                    None
                } else {
                    Some(gscope)
                };
                db(tx.execute(
                    "insert or ignore into global_social_states(
                        person_id,familiarity,trust,warmth,tension,caution_habit,revision,
                        last_observation_at,private_interactions,group_interactions,last_audience,last_group_scope
                     ) values(?1,?2,?3,?4,?5,?6,?7,?8,0,0,?9,?10)",
                    params![
                        pid,
                        fam.clamp(0, 10000),
                        trust.clamp(0, 10000),
                        warmth.clamp(0, 10000),
                        tension.clamp(0, 10000),
                        i64::from(caution != 0),
                        rev.max(1),
                        last_at,
                        aud,
                        lg,
                    ],
                ))?;
            }
        }
    }
    Ok(())
}

/// Backward-compatible wrapper delegating to global person-unique social state recomputation.
pub(super) fn recompute_social_state(
    tx: &Transaction,
    person_id: &str,
    _audience: &str,
    _group_scope: &str,
    now: i64,
) -> Result<SocialState, Error> {
    recompute_global_social_state(tx, person_id, now)
}

pub(super) fn load_group_policy(
    tx: &Transaction,
    conversation: &str,
) -> Result<GroupPolicy, Error> {
    let row = db(tx
        .query_row(
            "select enabled,require_mention,cooldown_ms,last_reply_at from group_policies where conversation=?",
            [conversation],
            |r| {
                Ok(GroupPolicy {
                    conversation: ConversationId(conversation.to_owned()),
                    enabled: r.get::<_, i64>(0)? != 0,
                    require_mention: r.get::<_, i64>(1)? != 0,
                    cooldown_ms: r.get(2)?,
                    last_reply_at: r.get(3)?,
                })
            },
        )
        .optional())?;
    Ok(row.unwrap_or(GroupPolicy {
        conversation: ConversationId(conversation.to_owned()),
        enabled: false,
        require_mention: true,
        cooldown_ms: 0,
        last_reply_at: None,
    }))
}

fn load_proactive_config(
    tx: &Transaction,
) -> Result<(ProactiveConfig, Option<i64>, Option<i64>, i64), Error> {
    let tz_offset_ms: i64 = db(tx.query_row(
        "select tz_offset_ms from world_head where id=1",
        [],
        |r| r.get(0),
    ))?;
    let row = db(tx
        .query_row(
            "select mode,target_conversation,target_actor,quiet_start_hour,quiet_end_hour,
                    min_interval_ms,daily_budget,last_sent_at,sent_day,sent_count
             from proactive_config where id=1",
            [],
            |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, Option<String>>(1)?,
                    r.get::<_, Option<String>>(2)?,
                    r.get::<_, i64>(3)?,
                    r.get::<_, i64>(4)?,
                    r.get::<_, i64>(5)?,
                    r.get::<_, i64>(6)?,
                    r.get::<_, Option<i64>>(7)?,
                    r.get::<_, Option<i64>>(8)?,
                    r.get::<_, i64>(9)?,
                ))
            },
        )
        .optional())?;
    if let Some((mode_s, conv, actor, qs, qe, min_int, budget, last_sent, sent_day, sent_count)) =
        row
    {
        Ok((
            ProactiveConfig {
                mode: ProactiveMode::parse(&mode_s).unwrap_or(ProactiveMode::Off),
                target_conversation: conv.map(ConversationId),
                target_actor: actor,
                quiet_start_hour: qs.clamp(0, 23) as u8,
                quiet_end_hour: qe.clamp(0, 23) as u8,
                min_interval_ms: min_int,
                daily_budget: budget,
                tz_offset_ms,
            },
            last_sent,
            sent_day,
            sent_count,
        ))
    } else {
        Ok((
            ProactiveConfig {
                mode: ProactiveMode::Off,
                target_conversation: None,
                target_actor: None,
                quiet_start_hour: 23,
                quiet_end_hour: 7,
                min_interval_ms: 3_600_000,
                daily_budget: 3,
                tz_offset_ms,
            },
            None,
            None,
            0,
        ))
    }
}

fn read_world_basis(tx: &Transaction, term: i64) -> Result<WorldBasis, Error> {
    let world_rev: i64 = db(tx.query_row(
        "select world_rev from world_head where id=1",
        [],
        |r| r.get(0),
    ))?;
    let policy_rev: i64 = db(tx.query_row(
        "select coalesce((select rev from memory_policy_epoch where id=1),0)",
        [],
        |r| r.get(0),
    ))?;
    let memory_rev: i64 =
        db(tx.query_row("select basis from revisions where id=1", [], |r| r.get(0)))?;
    Ok(WorldBasis {
        term,
        world_rev: world_rev.max(0) as u64,
        memory: Basis {
            term,
            policy_rev: policy_rev.max(0) as u64,
            memory_rev: memory_rev.max(0) as u64,
            groups: Vec::new(),
        },
        valid_until: None,
    })
}

impl Store {
    pub fn next_inbox_wake(&self) -> Result<Option<i64>, Error> {
        let c = self.db.lock().map_err(|_| Error::Unavailable)?;
        db(c.query_row(
            "select min(wake_at) from inbox where disposition in ('pending','deferred','presented') and wake_at is not null",
            [],
            |r| r.get(0),
        )
        .optional())
        .map(Option::flatten)
    }
}

impl WorldStore for Store {
    fn next_due(&self) -> Result<Option<i64>, Error> {
        let c = self.db.lock().map_err(|_| Error::Unavailable)?;
        let wake_due: Option<i64> = db(c
            .query_row(
                "select min(due_at) from world_wakes where state='pending'",
                [],
                |r| r.get(0),
            )
            .optional())?
        .flatten();
        let inbox_due: Option<i64> = db(c
            .query_row(
                "select min(wake_at) from inbox where disposition in ('pending','deferred','presented') and wake_at is not null",
                [],
                |r| r.get(0),
            )
            .optional())?
        .flatten();
        Ok(match (wake_due, inbox_due) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        })
    }

    fn commit_world(
        &self,
        trigger: &Trigger,
        basis: &WorldBasis,
        delta: &WorldDelta,
        now: i64,
    ) -> Result<CommitRef, Error> {
        self.write(|tx| {
            if self.term != basis.term {
                return Err(Error::Conflict);
            }
            let cur = read_world_basis(tx, self.term)?;
            if cur.world_rev != basis.world_rev
                || cur.memory.policy_rev != basis.memory.policy_rev
                || cur.memory.memory_rev != basis.memory.memory_rev
            {
                return Err(Error::Conflict);
            }
            let trigger_key = match trigger {
                Trigger::Input(id) => format!("input:{}", id.0),
                Trigger::Due(w) => w.key_string(),
            };
            // Idempotency: return existing CommitRef if this trigger was already committed.
            if let Some(existing) = db(tx
                .query_row(
                    "select wt.id,coalesce(wt.decision_version,0),wt.reply,d.action
                     from world_turns wt left join delivery d on d.message=wt.reply
                     where wt.wake_key=?",
                    [&trigger_key],
                    |r| {
                        Ok(CommitRef {
                            turn: r.get(0)?,
                            decision_version: r.get(1)?,
                            message: r.get(2)?,
                            action: r.get(3)?,
                        })
                    },
                )
                .optional())?
            {
                return Ok(existing);
            }

            if let Some(act) = &delta.activity {
                record_step_outcomes(tx, act, &delta.step_outcomes)?;
                save_activity(tx, act)?;
                if act.phase == Phase::Completed {
                    persist_activity_end_summary(tx, act, now, delta.activity_summary.as_deref())?;
                }
            }
            if let Some(goal) = &delta.goal {
                db(tx.execute(
                    "update world_goals set state=?,updated_at=? where id=?",
                    params![goal.state.as_str(), now, goal.id],
                ))?;
            }
            if let Trigger::Due(w) = trigger {
                db(tx.execute(
                    "update world_wakes set state='consumed',updated_at=? where wake_key=? and state='pending'",
                    params![now, w.key_string()],
                ))?;
            }
            if let Some((next_wake, due_at, deadline)) = &delta.next_wake {
                db(tx.execute(
                    "insert or ignore into world_wakes values(?,?,?,?,?,?,'pending',?)",
                    params![
                        next_wake.key_string(),
                        next_wake.owner,
                        next_wake.kind.as_str(),
                        next_wake.rev as i64,
                        due_at,
                        deadline,
                        now,
                    ],
                ))?;
            }
            if !delta.life_event_kind.is_empty() {
                record_life_event(
                    tx,
                    &format!("turn:{trigger_key}"),
                    &delta.life_event_kind,
                    now,
                    "public",
                    json!({"detail": delta.life_event_detail}),
                )?;
            }

            let mut message = None;
            let mut action = None;
            let mut state_label = "settled";

            if let Some(shadow_key) = &delta.shadow_reason_key {
                let tz_offset: i64 = db(tx.query_row(
                    "select tz_offset_ms from world_head where id=1",
                    [],
                    |r| r.get(0),
                ))?;
                let day = local_day(now, tz_offset);
                db(tx.execute(
                    "update proactive_config set shadow_day=?1,
                     shadow_count=case when shadow_day=?1 then shadow_count+1 else 1 end where id=1",
                    [day],
                ))?;
                db(tx.execute(
                    "update proactive_reasons set state='shadowed',updated_at=? where reason_key=?",
                    params![now, shadow_key],
                ))?;
                state_label = "shadowed";
            } else if let Some((reason_key, _why)) = &delta.expire_reason {
                db(tx.execute(
                    "update proactive_reasons set state='expired',updated_at=? where reason_key=?",
                    params![now, reason_key],
                ))?;
                state_label = "expired";
            } else if let Some((reason_key, defer_to)) = &delta.defer_reason {
                db(tx.execute(
                    "update proactive_reasons set due_at=?,updated_at=? where reason_key=?",
                    params![defer_to, now, reason_key],
                ))?;
                let next_rev: i64 = db(tx.query_row(
                    "select coalesce(max(rev),0)+1 from world_wakes where owner=?",
                    [reason_key],
                    |r| r.get(0),
                ))?;
                let dwake = WakeKey {
                    owner: reason_key.clone(),
                    kind: WakeKind::ProactiveReason,
                    rev: next_rev as u64,
                };
                let exp: i64 = db(tx.query_row(
                    "select expires_at from proactive_reasons where reason_key=?",
                    [reason_key],
                    |r| r.get(0),
                ))?;
                db(tx.execute(
                    "insert or ignore into world_wakes values(?,?,?,?,?,?,'pending',?)",
                    params![
                        dwake.key_string(),
                        dwake.owner,
                        dwake.kind.as_str(),
                        next_rev,
                        defer_to,
                        exp,
                        now,
                    ],
                ))?;
                state_label = "deferred";
            } else if let Some(notice) = &delta.proactive_notice {
                // Recheck no concurrent inbound arrived for this target conversation before sending!
                let has_inbound: bool = db(tx.query_row(
                    "select exists(select 1 from inbox where conversation=? and disposition in ('pending','presented'))",
                    [&notice.conversation.0],
                    |r| r.get(0),
                ))?;
                if has_inbound {
                    return Err(Error::Conflict);
                }
                let mid = uid();
                let aid = uid();
                db(tx.execute(
                    "update conversations set head=head+1 where id=?",
                    [&notice.conversation.0],
                ))?;
                db(tx.execute(
                    "insert into events(message_id,conversation,seq,input_id,kind,body,occurred_at,audience_version)
                     select ?,id,head,null,'assistant_message',?,?,audience_version
                     from conversations where id=?",
                    params![mid, notice.text, now, notice.conversation.0],
                ))?;
                super::decision::record_event_origin_in_tx(
                    tx,
                    &mid,
                    None,
                    ReplyOrigin::Proactive,
                    now,
                )?;
                db(tx.execute(
                    "insert into event_readers
                     select distinct ?1,actor from members
                     where conversation=?2 and since<=?3 and (until is null or until>?3)",
                    params![mid, notice.conversation.0, now],
                ))?;
                db(tx.execute(
                    "insert into delivery(action,message,state) values(?,?,'pending')",
                    params![aid, mid],
                ))?;
                super::onebot::record_delivery_route(tx, &aid, &notice.conversation.0)?;
                db(tx.execute(
                    "insert into memory_action_policy values(?,coalesce((select rev from memory_policy_epoch),0),?)",
                    params![aid, basis.valid_until],
                ))?;
                for src in &notice.source_deps {
                    let rev = i64::try_from(src.rev).unwrap_or(1);
                    db(tx.execute(
                        "insert or ignore into memory_dependencies values(?,?,?,?,?)",
                        params![aid, src.key.instance, src.key.kind, src.key.id, rev],
                    ))?;
                }
                let tz_offset: i64 = db(tx.query_row(
                    "select tz_offset_ms from world_head where id=1",
                    [],
                    |r| r.get(0),
                ))?;
                let day = local_day(now, tz_offset);
                db(tx.execute(
                    "update proactive_config set last_sent_at=?1,sent_day=?2,
                     sent_count=case when sent_day=?2 then sent_count+1 else 1 end where id=1",
                    params![now, day],
                ))?;
                if let Some(rk) = &notice.reason_key {
                    db(tx.execute(
                        "update proactive_reasons set state='submitted',action_id=?,updated_at=? where reason_key=?",
                        params![aid, now, rk],
                    ))?;
                }
                message = Some(mid);
                action = Some(aid);
                state_label = "proactive_sent";
            }

            db(tx.execute(
                "update world_head set last_settled_at=max(last_settled_at,?),world_rev=world_rev+1 where id=1",
                [now],
            ))?;
            let version: i64 = db(tx.query_row(
                "update revisions set basis=basis+1 returning basis",
                [],
                |r| r.get(0),
            ))?;
            let turn_id = uid();
            db(tx.execute(
                "insert into world_turns values(?,?,?,?,?,?)",
                params![turn_id, trigger_key, state_label, message, version, now],
            ))?;
            super::decision::append(
                tx,
                json!({
                    "world_turn": turn_id,
                    "trigger": trigger_key,
                    "state": state_label,
                    "message": message,
                    "action": action,
                    "at": now,
                }),
            )?;
            Ok(CommitRef {
                turn: turn_id,
                decision_version: version,
                message,
                action,
            })
        })
    }
}

impl Store {
    /// Set or advance the persistent virtual clock (idempotent on equal value, Invalid on rollback).
    pub fn advance_virtual_clock(&self, now: i64) -> Result<Option<i64>, Error> {
        self.write(|tx| {
            let current: Option<i64> = db(tx.query_row(
                "select virtual_clock from world_head where id=1",
                [],
                |r| r.get(0),
            ))?;
            if let Some(cur) = current
                && now < cur
            {
                return Err(Error::Invalid);
            }
            db(tx.execute("update world_head set virtual_clock=? where id=1", [now]))?;
            Ok(())
        })?;
        // Settle all deterministic due items up to `now` while keeping inbound priority rules.
        self.settle_due(now)?;
        self.next_due()
    }

    pub fn virtual_clock(&self) -> Result<Option<i64>, Error> {
        let c = self.db.lock().map_err(|_| Error::Unavailable)?;
        db(
            c.query_row("select virtual_clock from world_head where id=1", [], |r| {
                r.get(0)
            }),
        )
    }

    /// Settle only already-running activity boundaries up to `now` (called before selecting an
    /// inbound message at the same timestamp, e.g. T+10m completes step 1 before a-call pauses it).
    pub fn settle_running_activity(&self, now: i64) -> Result<Option<CommitRef>, Error> {
        let plan = {
            let mut conn = self.db.lock().map_err(|_| Error::Unavailable)?;
            let tx = db(conn.transaction())?;
            let has_open_turn: bool = db(tx.query_row(
                "select exists(select 1 from turns where state='open')",
                [],
                |r| r.get(0),
            ))?;
            if has_open_turn {
                return Ok(None);
            }
            let Some(act) = load_running_activity(&tx)? else {
                return Ok(None);
            };
            let spec = load_activity_spec(&tx, &act.id)?;
            let delta = advance_with_spec(&act, &spec, now)?;
            if delta.completed_steps.is_empty() && !delta.finished {
                return Ok(None);
            }
            let basis = read_world_basis(&tx, self.term)?;
            let next_rev: i64 = db(tx.query_row(
                "select coalesce(max(rev),0)+1 from world_wakes where owner=?",
                [&act.goal],
                |r| r.get(0),
            ))?;
            let trigger_wake = WakeKey {
                owner: act.goal.clone(),
                kind: WakeKind::ActivityBoundary,
                rev: next_rev as u64,
            };
            let next_wake = delta.next_boundary.map(|b| {
                (
                    WakeKey {
                        owner: act.goal.clone(),
                        kind: WakeKind::ActivityBoundary,
                        rev: (next_rev + 1) as u64,
                    },
                    b,
                    None,
                )
            });
            let goal = if delta.finished {
                Some(Goal {
                    id: act.goal.clone(),
                    motive_ref: format!("material:{}", act.goal),
                    state: GoalState::Completed,
                })
            } else {
                None
            };
            (
                Trigger::Due(trigger_wake),
                basis,
                WorldDelta {
                    activity: Some(delta.next_activity),
                    step_outcomes: delta.completed_steps,
                    goal,
                    next_wake,
                    life_event_kind: if delta.finished {
                        "activity_finished".into()
                    } else {
                        "activity_step_settled".into()
                    },
                    life_event_detail: act.id,
                    ..WorldDelta::default()
                },
            )
        };
        self.commit_world(&plan.0, &plan.1, &plan.2, now).map(Some)
    }

    /// Process one due wake item without a review gateway (offline deterministic ticks: proactive
    /// shares that require `Role::Review` remain pending until processed with a gateway).
    pub fn step_due_once(&self, now: i64) -> Result<Option<CommitRef>, Error> {
        self.step_due_once_with_review(now, None)
    }

    /// Process one due wake item; proactive `Fire` notices MUST pass `Role::Review` outside any
    /// DB lock before committing delivery (P7-04 unified review gate).
    pub fn step_due_once_with_review(
        &self,
        now: i64,
        gateway: Option<&dyn RoleGateway>,
    ) -> Result<Option<CommitRef>, Error> {
        if let Some(c) = self.settle_running_activity(now)? {
            return Ok(Some(c));
        }
        #[allow(clippy::large_enum_variant)]
        enum StepPlan {
            Commit(Trigger, WorldBasis, WorldDelta),
            ReviewProactive {
                trigger: Trigger,
                basis: WorldBasis,
                reason_key: String,
                target_conv: String,
                text: String,
                source_deps: Vec<SourceRef>,
            },
        }
        let work: Result<Option<StepPlan>, Error> = (|| {
            let mut conn = self.db.lock().map_err(|_| Error::Unavailable)?;
            let tx = db(conn.transaction())?;
            let has_open_turn: bool = db(tx.query_row(
                "select exists(select 1 from turns where state='open')",
                [],
                |r| r.get(0),
            ))?;
            if has_open_turn {
                return Ok(None);
            }
            let due_row: Option<(String, String, String, i64, i64, Option<i64>)> = db(tx
                .query_row(
                    "select wake_key,owner,kind,rev,due_at,deadline_at from world_wakes
                     where state='pending' and due_at<=?1 order by due_at,rowid limit 1",
                    [now],
                    |r| {
                        Ok((
                            r.get(0)?,
                            r.get(1)?,
                            r.get(2)?,
                            r.get(3)?,
                            r.get(4)?,
                            r.get(5)?,
                        ))
                    },
                )
                .optional())?;
            let Some((wake_key_str, owner, kind_str, rev, _due_at, deadline)) = due_row else {
                return Ok(None);
            };
            let Some(kind) = WakeKind::parse(&kind_str) else {
                return Ok(None);
            };
            let wake = WakeKey {
                owner: owner.clone(),
                kind,
                rev: rev.max(0) as u64,
            };
            let basis = read_world_basis(&tx, self.term)?;

            match kind {
                WakeKind::ActivityBoundary | WakeKind::ResumeOpportunity => {
                    // Check if missed deadline (e.g. downtime crossed a resume opportunity window).
                    if let Some(dl) = deadline
                        && now >= dl
                    {
                        return Ok(Some(StepPlan::Commit(
                            Trigger::Due(wake),
                            basis,
                            WorldDelta {
                                life_event_kind: "opportunity_missed".into(),
                                life_event_detail: wake_key_str,
                                ..WorldDelta::default()
                            },
                        )));
                    }
                    let act_id = format!("act:{owner}");
                    let Some(act) = load_activity(&tx, &act_id)? else {
                        return Ok(Some(StepPlan::Commit(
                            Trigger::Due(wake),
                            basis,
                            WorldDelta::default(),
                        )));
                    };
                    let spec = load_activity_spec(&tx, &act.id)?;
                    // If busy with an active reservation at `now`, defer start/resume until reservation ends.
                    let busy_until: Option<i64> = db(tx
                        .query_row(
                            "select max(end) from reservations where start<=?1 and end>?1",
                            [now],
                            |r| r.get(0),
                        )
                        .optional())?
                    .flatten();
                    if let Some(end) = busy_until
                        && matches!(act.phase, Phase::Planned | Phase::Paused)
                    {
                        let next_wake = WakeKey {
                            owner: owner.clone(),
                            kind,
                            rev: (rev + 1) as u64,
                        };
                        return Ok(Some(StepPlan::Commit(
                            Trigger::Due(wake),
                            basis,
                            WorldDelta {
                                next_wake: Some((next_wake, end, deadline)),
                                life_event_kind: "activity_deferred_busy".into(),
                                life_event_detail: act.id,
                                ..WorldDelta::default()
                            },
                        )));
                    }
                    let delta = match act.phase {
                        Phase::Planned | Phase::Paused => resume_with_spec(&act, &spec, now)?,
                        Phase::Running => advance_with_spec(&act, &spec, now)?,
                        _ => {
                            return Ok(Some(StepPlan::Commit(
                                Trigger::Due(wake),
                                basis,
                                WorldDelta::default(),
                            )));
                        }
                    };
                    let next_wake = delta.next_boundary.map(|b| {
                        (
                            WakeKey {
                                owner: owner.clone(),
                                kind: WakeKind::ActivityBoundary,
                                rev: (rev + 1) as u64,
                            },
                            b,
                            None,
                        )
                    });
                    let goal = if delta.finished {
                        Some(Goal {
                            id: owner.clone(),
                            motive_ref: format!("material:{owner}"),
                            state: GoalState::Completed,
                        })
                    } else {
                        None
                    };
                    Ok(Some(StepPlan::Commit(
                        Trigger::Due(wake),
                        basis,
                        WorldDelta {
                            activity: Some(delta.next_activity),
                            step_outcomes: delta.completed_steps,
                            goal,
                            next_wake,
                            life_event_kind: if delta.finished {
                                "activity_finished".into()
                            } else if act.phase == Phase::Paused {
                                "activity_resumed".into()
                            } else {
                                "activity_started".into()
                            },
                            life_event_detail: act.id,
                            ..WorldDelta::default()
                        },
                    )))
                }
                WakeKind::ProactiveReason => {
                    struct ProactiveRow {
                        target_conv: String,
                        target_actor: String,
                        text: String,
                        src_inst: Option<String>,
                        src_kind: Option<String>,
                        src_id: Option<String>,
                        src_rev: Option<i64>,
                        expires_at: i64,
                        r_state: String,
                    }
                    let reason_row: Option<ProactiveRow> = db(tx
                        .query_row(
                            "select target_conversation,target_actor,text,source_instance,source_kind,source_id,source_rev,expires_at,state
                             from proactive_reasons where reason_key=?",
                            [&owner],
                            |r| {
                                Ok(ProactiveRow {
                                    target_conv: r.get(0)?,
                                    target_actor: r.get(1)?,
                                    text: r.get(2)?,
                                    src_inst: r.get(3)?,
                                    src_kind: r.get(4)?,
                                    src_id: r.get(5)?,
                                    src_rev: r.get(6)?,
                                    expires_at: r.get(7)?,
                                    r_state: r.get(8)?,
                                })
                            },
                        )
                        .optional())?;
                    let Some(ProactiveRow {
                        target_conv,
                        target_actor,
                        text,
                        src_inst,
                        src_kind,
                        src_id,
                        src_rev,
                        expires_at,
                        r_state,
                    }) = reason_row
                    else {
                        return Ok(Some(StepPlan::Commit(
                            Trigger::Due(wake),
                            basis,
                            WorldDelta::default(),
                        )));
                    };
                    if r_state != "pending" {
                        return Ok(Some(StepPlan::Commit(
                            Trigger::Due(wake),
                            basis,
                            WorldDelta::default(),
                        )));
                    }
                    let (cfg, last_sent, sent_day, sent_count) = load_proactive_config(&tx)?;
                    let today = local_day(now, cfg.tz_offset_ms);
                    let sent_today = if sent_day == Some(today) {
                        sent_count
                    } else {
                        0
                    };
                    let target_matches_policy = cfg
                        .target_conversation
                        .as_ref()
                        .is_some_and(|c| c.0 == target_conv)
                        && cfg
                            .target_actor
                            .as_deref()
                            .is_none_or(|a| a == target_actor);
                    let target_authorized: bool = db(tx.query_row(
                        "select exists(select 1 from members m join conversations c on c.id=m.conversation
                         where c.id=?1 and c.kind='private' and m.actor=?2 and m.since<=?3 and (m.until is null or m.until>?3))",
                        params![target_conv, target_actor, now],
                        |r| r.get(0),
                    ))?;
                    let (evidence_valid, source_deps) = if let (
                        Some(inst),
                        Some(k),
                        Some(id),
                        Some(srev),
                    ) = (src_inst, src_kind, src_id, src_rev)
                    {
                        let ok: bool = db(tx.query_row(
                                "select exists(select 1 from memory_sources where instance=?1 and kind=?2 and id=?3 and rev=?4 and state='active')",
                                params![inst, k, id, srev],
                                |r| r.get(0),
                            ))?;
                        (
                            ok,
                            vec![SourceRef {
                                key: SourceKey {
                                    instance: inst,
                                    kind: k,
                                    id,
                                },
                                rev: srev.max(1) as u64,
                            }],
                        )
                    } else {
                        (true, Vec::new())
                    };
                    let has_concurrent_inbound: bool = db(tx.query_row(
                        "select exists(select 1 from inbox where conversation=? and disposition in ('pending','presented'))",
                        [&target_conv],
                        |r| r.get(0),
                    ))?;
                    let verdict = evaluate_proactive(
                        &cfg,
                        &ProactiveContext {
                            now,
                            expires_at,
                            target_matches_policy,
                            target_authorized,
                            evidence_valid,
                            has_concurrent_inbound,
                            last_sent_at: last_sent,
                            sent_today,
                        },
                    );
                    match verdict {
                        ProactiveVerdict::Fire => Ok(Some(StepPlan::ReviewProactive {
                            trigger: Trigger::Due(wake),
                            basis,
                            reason_key: owner,
                            target_conv,
                            text,
                            source_deps,
                        })),
                        ProactiveVerdict::ShadowOnly => Ok(Some(StepPlan::Commit(
                            Trigger::Due(wake),
                            basis,
                            WorldDelta {
                                shadow_reason_key: Some(owner.clone()),
                                life_event_kind: "proactive_shadowed".into(),
                                life_event_detail: owner,
                                ..WorldDelta::default()
                            },
                        ))),
                        ProactiveVerdict::DeferUntil(until) => Ok(Some(StepPlan::Commit(
                            Trigger::Due(wake),
                            basis,
                            WorldDelta {
                                defer_reason: Some((owner.clone(), until)),
                                life_event_kind: "proactive_deferred".into(),
                                life_event_detail: format!("{owner}->{until}"),
                                ..WorldDelta::default()
                            },
                        ))),
                        ProactiveVerdict::SuppressConcurrent => Ok(None),
                        ProactiveVerdict::Expire(why) => Ok(Some(StepPlan::Commit(
                            Trigger::Due(wake),
                            basis,
                            WorldDelta {
                                expire_reason: Some((owner.clone(), why.into())),
                                life_event_kind: "proactive_expired".into(),
                                life_event_detail: format!("{owner}:{why}"),
                                ..WorldDelta::default()
                            },
                        ))),
                    }
                }
                WakeKind::CommitmentDue => {
                    db(tx.execute(
                        "update world_commitments set state='overdue',updated_at=? where id=? and state='made'",
                        params![now, owner],
                    ))?;
                    Ok(Some(StepPlan::Commit(
                        Trigger::Due(wake),
                        basis,
                        WorldDelta {
                            life_event_kind: "commitment_due".into(),
                            life_event_detail: owner,
                            ..WorldDelta::default()
                        },
                    )))
                }
            }
        })();
        match work? {
            None => Ok(None),
            Some(StepPlan::Commit(trigger, basis, delta)) => {
                self.commit_world(&trigger, &basis, &delta, now).map(Some)
            }
            Some(StepPlan::ReviewProactive {
                trigger,
                basis,
                reason_key,
                target_conv,
                text,
                source_deps,
            }) => {
                let Some(gw) = gateway else {
                    // Never send a proactive message without Role::Review!
                    return Ok(None);
                };
                // DB lock is already released before external review I/O.
                let (allowed, audit) = review_proactive_draft(
                    gw,
                    &reason_key,
                    &target_conv,
                    "private",
                    &text,
                    vec![text.clone()],
                    basis.memory.memory_rev as i64,
                    now,
                    || now,
                );
                let _ = self.record_call_audit(&audit);
                let delta = if allowed {
                    WorldDelta {
                        proactive_notice: Some(silian_kernel::OutboundNotice {
                            conversation: ConversationId(target_conv),
                            text,
                            reason_key: Some(reason_key.clone()),
                            source_deps,
                        }),
                        life_event_kind: "proactive_submitted".into(),
                        life_event_detail: reason_key,
                        ..WorldDelta::default()
                    }
                } else {
                    WorldDelta {
                        expire_reason: Some((reason_key.clone(), "review_blocked".into())),
                        life_event_kind: "proactive_review_blocked".into(),
                        life_event_detail: reason_key,
                        ..WorldDelta::default()
                    }
                };
                self.commit_world(&trigger, &basis, &delta, now).map(Some)
            }
        }
    }

    /// Settle all due world items up to `now` (bounded loop).
    pub fn settle_due(&self, now: i64) -> Result<usize, Error> {
        let mut count = 0;
        for _ in 0..32 {
            match self.step_due_once(now)? {
                Some(_) => count += 1,
                None => break,
            }
        }
        Ok(count)
    }

    /// Settle all due world items up to `now` using the provided `RoleGateway` for proactive review.
    pub fn settle_due_with_review(
        &self,
        now: i64,
        gateway: &dyn RoleGateway,
    ) -> Result<usize, Error> {
        let mut count = 0;
        for _ in 0..32 {
            match self.step_due_once_with_review(now, Some(gateway))? {
                Some(_) => count += 1,
                None => break,
            }
        }
        Ok(count)
    }

    /// Declaratively configure an activity + its static step specification material (used by world
    /// material bundles and tests instead of hardcoding demo activities in production genesis).
    #[allow(clippy::too_many_arguments)]
    pub fn register_activity_material(
        &self,
        goal_id: &str,
        goal_title: &str,
        activity_id: &str,
        activity_kind: &str,
        activity_title: &str,
        share: &str,
        due_at: i64,
        spec: &ActivitySpec,
    ) -> Result<(), Error> {
        let payload = serde_json::to_string(spec).map_err(|_| Error::Invalid)?;
        let digest = silian_memory::sha256_hex(payload.as_bytes());
        self.write(|tx| {
            db(tx.execute(
                "insert into world_materials values('configured','activity_spec',?,1,'global','active',?,?,0)
                 on conflict(instance,kind,id) do update set payload=excluded.payload,digest=excluded.digest,state='active'",
                params![activity_id, payload, digest],
            ))?;
            db(tx.execute(
                "insert or ignore into world_goals values(?,?,?,'active',0)",
                params![goal_id, format!("material:{goal_id}"), goal_title],
            ))?;
            db(tx.execute(
                "insert or ignore into world_activities values(?,?,?,?,'planned',0,0,null,1,?,null)",
                params![activity_id, goal_id, activity_kind, activity_title, share],
            ))?;
            let wake = WakeKey {
                owner: goal_id.to_owned(),
                kind: WakeKind::ActivityBoundary,
                rev: 1,
            };
            db(tx.execute(
                "insert or ignore into world_wakes values(?,?,?,?,?,null,'pending',0)",
                params![
                    wake.key_string(),
                    wake.owner,
                    wake.kind.as_str(),
                    wake.rev as i64,
                    due_at,
                ],
            ))?;
            Ok(())
        })
    }

    /// Configure group trigger policy (`enabled`, `require_mention`, `cooldown_ms`).
    pub fn set_group_policy(
        &self,
        conversation: &str,
        enabled: bool,
        require_mention: bool,
        cooldown_ms: i64,
    ) -> Result<(), Error> {
        self.write(|tx| {
            db(tx.execute(
                "insert into group_policies(conversation,enabled,require_mention,cooldown_ms,last_reply_at)
                 values(?1,?2,?3,?4,null)
                 on conflict(conversation) do update set
                  enabled=excluded.enabled,
                  require_mention=excluded.require_mention,
                  cooldown_ms=excluded.cooldown_ms",
                params![
                    conversation,
                    i64::from(enabled),
                    i64::from(require_mention),
                    cooldown_ms
                ],
            ))?;
            Ok(())
        })
    }

    /// Configure proactive scheduling mode, single approved private target, quiet hours, and budgets.
    pub fn set_proactive_config(&self, cfg: &ProactiveConfig) -> Result<(), Error> {
        self.write(|tx| {
            db(tx.execute(
                "update proactive_config set mode=?1,target_conversation=?2,target_actor=?3,
                 quiet_start_hour=?4,quiet_end_hour=?5,min_interval_ms=?6,daily_budget=?7 where id=1",
                params![
                    cfg.mode.as_str(),
                    cfg.target_conversation.as_ref().map(|c| c.0.as_str()),
                    cfg.target_actor.as_deref(),
                    i64::from(cfg.quiet_start_hour),
                    i64::from(cfg.quiet_end_hour),
                    cfg.min_interval_ms,
                    cfg.daily_budget,
                ],
            ))?;
            Ok(())
        })
    }

    /// Record a social observation and recompute the occasion-scoped relationship state.
    #[allow(clippy::too_many_arguments)]
    pub fn record_social_observation(
        &self,
        id: &str,
        person_id: &str,
        audience: &str,
        group_scope: &str,
        kind: &str,
        valence: i32,
        intensity: i32,
        judgment: &str,
        asserted_by: &str,
        review_state: &str,
        support_ref: &str,
        counter_ref: Option<&str>,
        valid_until: Option<i64>,
        now: i64,
    ) -> Result<SocialState, Error> {
        self.write(|tx| {
            db(tx.execute(
                "insert or ignore into social_observations values(?,?,?,?,?,?,?,?,?,?,?,?,?,null,0,?)",
                params![
                    id,
                    person_id,
                    audience,
                    group_scope,
                    kind,
                    valence,
                    intensity,
                    judgment,
                    asserted_by,
                    review_state,
                    support_ref,
                    counter_ref,
                    valid_until,
                    now,
                ],
            ))?;
            recompute_social_state(tx, person_id, audience, group_scope, now)
        })
    }

    /// Retract a previously recorded social observation and recompute relationship state cleanly.
    pub fn retract_social_observation(
        &self,
        id: &str,
        now: i64,
    ) -> Result<Option<SocialState>, Error> {
        self.write(|tx| {
            let meta: Option<(String, String, String)> = db(tx
                .query_row(
                    "select person_id,audience,group_scope from social_observations where id=?",
                    [id],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .optional())?;
            let Some((person_id, audience, group_scope)) = meta else {
                return Ok(None);
            };
            db(tx.execute(
                "update social_observations set retracted=1 where id=?",
                [id],
            ))?;
            Ok(Some(recompute_social_state(
                tx,
                &person_id,
                &audience,
                &group_scope,
                now,
            )?))
        })
    }

    /// Offline maintenance command: `silian world import <bundle.json>`.
    /// Validates operator trust (`world-import-trust.json`), deduplicates by `(instance,kind,id,rev)`,
    /// aborts whole bundle with Conflict on same-key-same-rev different payload, quarantines
    /// untrusted bindings or invalid materials without overwriting existing familiarity.
    pub fn import_world(dir: &Path, path: &Path) -> Result<String, Box<dyn std::error::Error>> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Bundle {
            format: u32,
            instance: String,
            snapshot: String,
            timezone: String,
            material_version: u32,
            rows: Vec<BundleRow>,
        }
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct BundleRow {
            kind: String,
            id: String,
            rev: i64,
            scope: String,
            payload: Value,
        }

        let bytes = std::fs::read(path)?;
        let file_digest = silian_memory::sha256_hex(&bytes);
        let approved: BTreeMap<String, String> =
            serde_json::from_slice(&std::fs::read(dir.join("world-import-trust.json"))?)?;
        let bundle: Bundle = serde_json::from_slice(&bytes)?;
        if bundle.format != 1
            || bundle.instance.trim().is_empty()
            || bundle.snapshot.trim().is_empty()
            || bundle.timezone.trim().is_empty()
            || bundle.material_version == 0
        {
            return Err("invalid world bundle manifest".into());
        }
        if approved.get(&file_digest) != Some(&bundle.instance) {
            return Err("world bundle digest or instance is not approved".into());
        }

        let store = Self::open(dir)?;
        let res = store.write(|tx| {
            let mut added = 0u64;
            let mut duplicate = 0u64;
            let mut quarantined = 0u64;
            let now: i64 = db(tx.query_row(
                "select coalesce(virtual_clock,last_settled_at) from world_head where id=1",
                [],
                |r| r.get(0),
            ))?;

            for row in &bundle.rows {
                if row.rev <= 0 || row.id.trim().is_empty() || row.kind.trim().is_empty() {
                    return Err(Error::Invalid);
                }
                let payload_str = row.payload.to_string();
                let digest = silian_memory::sha256_hex(format!("{}:{}:{}:{}", row.kind, row.id, row.scope, payload_str).as_bytes());
                let seen: Option<String> = db(tx
                    .query_row(
                        "select digest from world_material_versions where instance=? and kind=? and id=? and rev=?",
                        params![bundle.instance, row.kind, row.id, row.rev],
                        |r| r.get(0),
                    )
                    .optional())?;
                if let Some(old_digest) = seen {
                    if old_digest != digest {
                        return Err(Error::Conflict);
                    }
                    duplicate += 1;
                    continue;
                }
                db(tx.execute(
                    "insert into world_material_versions values(?,?,?,?,?)",
                    params![bundle.instance, row.kind, row.id, row.rev, digest],
                ))?;

                let mut state = "active";
                match row.kind.as_str() {
                    "origin" => {
                        let ver = row.payload.get("origin_version").and_then(|v| v.as_u64());
                        let pid = row
                            .payload
                            .get("persona_id")
                            .and_then(|v| v.as_str())
                            .filter(|s| !s.trim().is_empty());
                        let dname = row.payload.get("display_name").and_then(|v| v.as_str());
                        let tz_off = row
                            .payload
                            .get("tz_offset_ms")
                            .and_then(|v| v.as_i64())
                            .filter(|off| (-12 * 3_600_000..=14 * 3_600_000).contains(off));
                        if let (Some(2), Some(pid_val)) = (ver, pid) {
                            if let Some(off) = tz_off {
                                db(tx.execute(
                                    "update world_head set persona_id=?,display_name=?,origin_version=2,timezone=?,tz_offset_ms=? where id=1",
                                    params![pid_val, dname.unwrap_or("Silian"), bundle.timezone, off],
                                ))?;
                            } else {
                                db(tx.execute(
                                    "update world_head set persona_id=?,display_name=?,origin_version=2,timezone=? where id=1",
                                    params![pid_val, dname.unwrap_or("Silian"), bundle.timezone],
                                ))?;
                            }
                        } else {
                            state = "quarantined";
                        }
                    }
                    "activity_spec" => {
                        match serde_json::from_value::<ActivitySpec>(row.payload.clone()) {
                            Ok(spec) if spec.step_ms > 0 && spec.total_steps > 0 => {
                                let goal_id = row
                                    .payload
                                    .get("goal_id")
                                    .and_then(|v| v.as_str())
                                    .unwrap_or(&row.id);
                                let title = row
                                    .payload
                                    .get("title")
                                    .and_then(|v| v.as_str())
                                    .unwrap_or(&row.id);
                                let share = row
                                    .payload
                                    .get("share")
                                    .and_then(|v| v.as_str())
                                    .unwrap_or("public");
                                let due_at = row
                                    .payload
                                    .get("due_at")
                                    .and_then(|v| v.as_i64())
                                    .unwrap_or(DEFAULT_GENESIS_TIME);
                                db(tx.execute(
                                    "insert or ignore into world_goals values(?,?,?,'active',?)",
                                    params![goal_id, format!("import:{goal_id}"), title, now],
                                ))?;
                                db(tx.execute(
                                    "insert or ignore into world_activities values(?,?,'configured',?,'planned',0,0,null,1,?,null)",
                                    params![row.id, goal_id, title, share],
                                ))?;
                                let wake = WakeKey {
                                    owner: goal_id.to_owned(),
                                    kind: WakeKind::ActivityBoundary,
                                    rev: 1,
                                };
                                db(tx.execute(
                                    "insert or ignore into world_wakes values(?,?,?,?,?,null,'pending',?)",
                                    params![
                                        wake.key_string(),
                                        wake.owner,
                                        wake.kind.as_str(),
                                        wake.rev as i64,
                                        due_at,
                                        now,
                                    ],
                                ))?;
                            }
                            _ => state = "quarantined",
                        }
                    }
                    "worldbook" => {
                        match serde_json::from_value::<WorldbookEntry>(row.payload.clone()) {
                            Ok(entry) if validate_worldbook_entry(&entry).is_ok() => {}
                            _ => state = "quarantined",
                        }
                    }
                    "life_intention" => {
                        let title = row.payload.get("title").and_then(|v| v.as_str()).unwrap_or("");
                        let motive = row.payload.get("motive_ref").and_then(|v| v.as_str()).unwrap_or("import:life");
                        let gstate = row.payload.get("state").and_then(|v| v.as_str()).unwrap_or("active");
                        if title.trim().is_empty() || GoalState::parse(gstate).is_none() {
                            state = "quarantined";
                        } else {
                            db(tx.execute(
                                "insert into world_goals values(?,?,?,?,?)
                                 on conflict(id) do update set title=excluded.title,state=excluded.state,updated_at=excluded.updated_at",
                                params![row.id, motive, title, gstate, now],
                            ))?;
                            // Only reserve hard calendar if原记录 explicitly proves a made commitment.
                            if row.payload.get("committed").and_then(|v| v.as_bool()) == Some(true)
                                && let (Some(start), Some(end), Some(conv), Some(actor)) = (
                                    row.payload.get("start").and_then(|v| v.as_i64()),
                                    row.payload.get("end").and_then(|v| v.as_i64()),
                                    row.payload.get("conversation").and_then(|v| v.as_str()),
                                    row.payload.get("beneficiary").and_then(|v| v.as_str()),
                                )
                                && start < end
                            {
                                db(tx.execute(
                                    "insert or ignore into world_commitments values(?,null,?,?,'silian',?,?,?,'made',?)",
                                    params![format!("imp:{}", row.id), actor, conv, start, end, title, now],
                                ))?;
                            }
                        }
                    }
                    "social_baseline" => {
                        let person_id = row.payload.get("person_id").and_then(|v| v.as_str()).unwrap_or("");
                        let audience = row.payload.get("audience").and_then(|v| v.as_str()).unwrap_or("");
                        let group_scope = row.payload.get("group_scope").and_then(|v| v.as_str()).unwrap_or("");
                        let asserted_by = row.payload.get("asserted_by").and_then(|v| v.as_str()).unwrap_or("");
                        let review_state = row.payload.get("review_state").and_then(|v| v.as_str()).unwrap_or("");
                        let fam = row.payload.get("familiarity").and_then(|v| v.as_i64());
                        let trust = row.payload.get("trust").and_then(|v| v.as_i64());
                        let warmth = row.payload.get("warmth").and_then(|v| v.as_i64());
                        let tension = row.payload.get("tension").and_then(|v| v.as_i64());

                        // Verify trusted person binding exists in actors / memory_bindings.
                        let binding_valid: bool = db(tx.query_row(
                            "select exists(select 1 from actors a where 'person:'||a.id=?1)
                             or exists(select 1 from memory_bindings where person=?1)",
                            [person_id],
                            |r| r.get(0),
                        ))?;
                        let audience_valid = (audience == "private" && group_scope.is_empty())
                            || (audience == "group" && !group_scope.is_empty())
                            || ((audience.is_empty() || audience == "global")
                                && group_scope.is_empty());
                        let trusted_review =
                            review_state == "confirmed" && matches!(asserted_by, "user" | "owner" | "admin");
                        let dims = match (fam, trust, warmth, tension) {
                            (Some(f), Some(tr), Some(w), Some(te)) => Some((f, tr, w, te)),
                            _ => None,
                        };
                        if let Some((f, tr, w, te)) = dims
                            && binding_valid
                            && audience_valid
                            && trusted_review
                        {
                            let src_ref = format!("{}:{}:{}", bundle.instance, row.kind, row.id);
                            if audience == "private" || audience == "group" {
                                db(tx.execute(
                                    "insert into social_baselines values(?,?,?,?,?,?,?,?,?,?,?,?)
                                     on conflict(person_id,audience,group_scope) do update set
                                      familiarity=excluded.familiarity,trust=excluded.trust,
                                      warmth=excluded.warmth,tension=excluded.tension,
                                      asserted_by=excluded.asserted_by,review_state=excluded.review_state,
                                      rev=excluded.rev,source_ref=excluded.source_ref,updated_at=excluded.updated_at
                                     where excluded.rev>=social_baselines.rev",
                                    params![
                                        person_id,
                                        audience,
                                        group_scope,
                                        f.clamp(0, 10000),
                                        tr.clamp(0, 10000),
                                        w.clamp(0, 10000),
                                        te.clamp(0, 10000),
                                        asserted_by,
                                        review_state,
                                        row.rev,
                                        src_ref,
                                        now,
                                    ],
                                ))?;
                            }
                            db(tx.execute(
                                "insert into global_social_baselines(
                                    person_id,familiarity,trust,warmth,tension,asserted_by,review_state,rev,source_ref,updated_at
                                 ) values(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10)
                                 on conflict(person_id) do update set
                                  familiarity=excluded.familiarity,trust=excluded.trust,
                                  warmth=excluded.warmth,tension=excluded.tension,
                                  asserted_by=excluded.asserted_by,review_state=excluded.review_state,
                                  rev=excluded.rev,source_ref=excluded.source_ref,updated_at=excluded.updated_at
                                 where excluded.rev>=global_social_baselines.rev",
                                params![
                                    person_id,
                                    f.clamp(0, 10000),
                                    tr.clamp(0, 10000),
                                    w.clamp(0, 10000),
                                    te.clamp(0, 10000),
                                    asserted_by,
                                    review_state,
                                    row.rev,
                                    src_ref,
                                    now,
                                ],
                            ))?;
                            recompute_global_social_state(tx, person_id, now)?;
                        } else {
                            // Quarantine without overwriting existing social_states!
                            state = "quarantined";
                        }
                    }
                    _ => state = "quarantined",
                }

                db(tx.execute(
                    "insert into world_materials values(?,?,?,?,?,?,?,?,?)
                     on conflict(instance,kind,id) do update set
                      rev=excluded.rev,scope=excluded.scope,state=excluded.state,
                      payload=excluded.payload,digest=excluded.digest,imported_at=excluded.imported_at
                     where excluded.rev>=world_materials.rev",
                    params![
                        bundle.instance,
                        row.kind,
                        row.id,
                        row.rev,
                        row.scope,
                        state,
                        payload_str,
                        digest,
                        now,
                    ],
                ))?;
                if state == "active" {
                    added += 1;
                } else {
                    quarantined += 1;
                }
            }

            Ok(json!({
                "added": added,
                "duplicate": duplicate,
                "quarantined": quarantined,
            })
            .to_string())
        });
        res.map_err(|e| {
            format!(
                "world import {}/{}: {:?}",
                bundle.instance, bundle.snapshot, e
            )
            .into()
        })
    }
}
