//! Phase 2 (`proactive-companion`, v15) persistence, four-source candidate scanning,
//! presence-aware + exponential-backoff gating, out-of-transaction Express+Review drafting,
//! Shadow observation logging, segmented delivery materialization, and Admin CRUD.

use super::*;
use serde_json::{Value, json};
use silian_kernel::{
    CallAuditRecord, HistoryRound, ProactiveDraftRequest, RoleGateway, WireMessage,
    draft_and_review_proactive,
};
use silian_protocol::{
    ProactiveCandidateCreateReq, ProactiveCompanionConfig, ReplyOrigin, plan_segmented_reply,
};
use silian_world::{
    ProactiveCompanionEvalInput, ProactiveCompanionVerdict, ProactiveTriggerKind,
    compute_physiological_urgency_bp, effective_idle_checkin_threshold_ms,
    evaluate_proactive_companion, extract_followup_candidate, format_hunger_label,
    format_location_label, local_day, local_hour, parse_local_iso_date_to_day,
    proactive_candidate_priority,
};

const MIN_MS: i64 = 60_000;
const HOUR_MS: i64 = 3_600_000;
const DAY_MS: i64 = 24 * HOUR_MS;

pub(super) fn load_proactive_companion_config_in_tx(
    tx: &Transaction,
) -> Result<(ProactiveCompanionConfig, i64, String), Error> {
    let row: Option<(String, i64, String)> = db(tx
        .query_row(
            "select config_json, updated_at, updated_by from proactive_companion_config where id=1",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional())?;
    let Some((raw, updated_at, updated_by)) = row else {
        return Ok((ProactiveCompanionConfig::default(), 0, "default".into()));
    };
    let cfg = serde_json::from_str::<ProactiveCompanionConfig>(&raw).unwrap_or_default();
    Ok((cfg, updated_at, updated_by))
}

fn tz_offset_in_tx(tx: &Transaction) -> Result<i64, Error> {
    Ok(db(tx
        .query_row("select tz_offset_ms from world_head where id=1", [], |r| {
            r.get(0)
        })
        .optional())?
    .unwrap_or(silian_world::SHANGHAI_OFFSET_MS))
}

fn resolve_private_conversation_for_peer_in_tx(
    tx: &Transaction,
    peer_id: &str,
) -> Result<Option<String>, Error> {
    // Prefer active OneBot conversation route for this private peer.
    let via_route: Option<String> = db(tx
        .query_row(
            "select conversation from conversation_routes
             where peer_kind='private' and peer_id=?1
             order by rowid desc limit 1",
            [peer_id],
            |r| r.get(0),
        )
        .optional())?;
    if via_route.is_some() {
        return Ok(via_route);
    }
    // Fallback to local private conversation where peer_id is an active member.
    db(tx
        .query_row(
            "select c.id from conversations c
             join members m on m.conversation=c.id
             where c.kind='private' and m.actor=?1 and m.until is null
             order by c.rowid desc limit 1",
            [peer_id],
            |r| r.get(0),
        )
        .optional())
}

fn is_peer_authorized_in_tx(
    tx: &Transaction,
    peer_id: &str,
    conv: &str,
    now_ms: i64,
) -> Result<bool, Error> {
    // Check conversation is private and has an active member.
    let has_member: bool = db(tx.query_row(
        "select exists(
           select 1 from conversations c
           join members m on m.conversation=c.id
           where c.id=?1 and c.kind='private' and m.since<=?2 and (m.until is null or m.until>?2)
         )",
        params![conv, now_ms],
        |r| r.get(0),
    ))?;
    if !has_member {
        return Ok(false);
    }
    // If OneBot route exists for this conversation, ensure private chat or peer allowlist/owner is active.
    let route_info: Option<(String, String)> = db(tx
        .query_row(
            "select route_instance, self_id from conversation_routes
             where conversation=?1 and peer_kind='private' limit 1",
            [conv],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional())?;
    if let Some((inst, self_id)) = route_info {
        let actor = silian_protocol::Route {
            instance: inst.clone(),
            self_id: self_id.clone(),
        }
        .actor_id(peer_id)
        .0;
        let is_owner: bool = db(tx.query_row(
            "select exists(select 1 from owner_actors where actor=?1)",
            [&actor],
            |r| r.get(0),
        ))?;
        if is_owner {
            return Ok(true);
        }
        let allowed: bool = db(tx.query_row(
            "select exists(select 1 from private_allowlist where route_instance=?1 and self_id=?2 and user_id=?3 and feature='chat' and enabled=1)",
            params![inst, self_id, peer_id],
            |r| r.get(0),
        ))?;
        return Ok(allowed);
    }
    Ok(true)
}

#[allow(clippy::too_many_arguments)]
fn insert_candidate_idempotent_in_tx(
    tx: &Transaction,
    dedup_key: &str,
    peer_id: &str,
    conversation: &str,
    trigger_kind: ProactiveTriggerKind,
    topic: &str,
    context_fact: &str,
    source_ref: Option<&str>,
    due_at_ms: i64,
    expires_at_ms: i64,
    now_ms: i64,
) -> Result<Option<String>, Error> {
    let existing: Option<String> = db(tx
        .query_row(
            "select candidate_id from proactive_candidates where dedup_key=?1",
            [dedup_key],
            |r| r.get(0),
        )
        .optional())?;
    if existing.is_some() {
        return Ok(None);
    }
    let cid = uid();
    db(tx.execute(
        "insert into proactive_candidates(
           candidate_id,dedup_key,peer_id,conversation,trigger_kind,topic,context_fact,
           source_ref,due_at_ms,expires_at_ms,state,draft_text,action_id,outcome_reason,
           created_at_ms,updated_at_ms
         ) values(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,'pending',null,null,null,?11,?11)",
        params![
            cid,
            dedup_key,
            peer_id,
            conversation,
            trigger_kind.as_str(),
            topic,
            context_fact,
            source_ref,
            due_at_ms,
            expires_at_ms,
            now_ms
        ],
    ))?;
    Ok(Some(cid))
}

/// Called inside the inbound private message write transaction (`onebot.rs`):
/// 1. Resets `unreplied_streak = 0` and updates `last_inbound_at_ms`.
/// 2. Absorbs any due `pending` proactive candidates for this conversation (`suppressed_concurrent`).
/// 3. Automatically extracts time-anchored `follow_up` candidates for whitelisted peers.
pub(super) fn on_private_inbound_for_proactive_in_tx(
    tx: &Transaction,
    peer_id: &str,
    conversation: &str,
    text: &str,
    message_id: &str,
    now_ms: i64,
) -> Result<(), Error> {
    // 1. Always reset unreplied streak upon receiving an inbound private message.
    db(tx.execute(
        "insert into proactive_peer_state(
           peer_id,conversation,unreplied_streak,last_proactive_at_ms,last_inbound_at_ms,
           sent_day,sent_count,shadow_day,shadow_count,updated_at_ms
         ) values(?1,?2,0,null,?3,null,0,null,0,?3)
         on conflict(peer_id) do update set
           conversation=excluded.conversation,
           unreplied_streak=0,
           last_inbound_at_ms=excluded.last_inbound_at_ms,
           updated_at_ms=excluded.updated_at_ms",
        params![peer_id, conversation, now_ms],
    ))?;

    // 2. Absorb any due pending candidates AND any unqueued short-horizon
    //    `life_spillover` / `idle_checkin` candidates (active chat supersedes
    //    ambient spillover/idle nudges; future `follow_up` and `commitment_reminder`
    //    candidates remain intact).
    db(tx.execute(
        "update proactive_candidates
         set state='suppressed_concurrent', outcome_reason='absorbed_by_inbound', updated_at_ms=?1
         where conversation=?2 and state='pending'
           and (
               due_at_ms<=?1
               or (action_id is null and trigger_kind in ('life_spillover','idle_checkin'))
           )",
        params![now_ms, conversation],
    ))?;

    // 3. Extract follow-up cues if enabled and peer is whitelisted.
    let (cfg, _, _) = load_proactive_companion_config_in_tx(tx)?;
    if !cfg.enabled || cfg.mode == "off" || !cfg.enable_follow_up {
        return Ok(());
    }
    if !cfg
        .allowed_private_peers
        .iter()
        .any(|p| p.trim() == peer_id.trim())
    {
        return Ok(());
    }
    let tz = tz_offset_in_tx(tx)?;
    if let Some(fu) = extract_followup_candidate(text, now_ms, tz) {
        let day = local_day(now_ms, tz);
        let dedup = format!("fu:{peer_id}:{day}:{}", fu.topic);
        let src_ref = format!("message:{message_id}");
        let _ = insert_candidate_idempotent_in_tx(
            tx,
            &dedup,
            peer_id,
            conversation,
            ProactiveTriggerKind::FollowUp,
            &fu.topic,
            &fu.context_fact,
            Some(&src_ref),
            fu.due_at_ms,
            fu.expires_at_ms,
            now_ms,
        )?;
    }
    Ok(())
}

fn normalize_followup_topic_slug(topic: &str) -> String {
    let mut slug = String::new();
    for ch in topic.trim().chars() {
        if ch.is_whitespace() || ch.is_control() || ch == ':' {
            continue;
        }
        for lc in ch.to_lowercase() {
            slug.push(lc);
        }
        if slug.chars().count() >= 32 {
            break;
        }
    }
    if slug.is_empty() {
        "followup".to_owned()
    } else {
        slug
    }
}

fn resolve_private_peer_for_conversation_in_tx(
    tx: &Transaction,
    conv: &str,
) -> Result<Option<String>, Error> {
    let via_route: Option<String> = db(tx
        .query_row(
            "select peer_id from conversation_routes
             where conversation=?1 and peer_kind='private'
             limit 1",
            [conv],
            |r| r.get(0),
        )
        .optional())?;
    if via_route.is_some() {
        return Ok(via_route);
    }
    db(tx
        .query_row(
            "select m.actor from conversations c
             join members m on m.conversation=c.id
             where c.id=?1 and c.kind='private' and m.until is null
             order by m.rowid asc limit 1",
            [conv],
            |r| r.get(0),
        )
        .optional())
}

/// Persist validated `Role::Reflect` semantic follow-up proposals into `proactive_candidates`
/// idempotently for whitelisted private peers (while keeping deterministic inbound regex fallback).
pub(super) fn record_reflect_followups_in_tx(
    tx: &Transaction,
    conv: &str,
    turn_id: &str,
    followups: &[silian_kernel::FollowUpProposal],
    now_ms: i64,
) -> Result<usize, Error> {
    if followups.is_empty() {
        return Ok(0);
    }
    let Some(peer_id) = resolve_private_peer_for_conversation_in_tx(tx, conv)? else {
        return Ok(0);
    };
    let (cfg, _, _) = load_proactive_companion_config_in_tx(tx)?;
    if !cfg.enabled || cfg.mode == "off" || !cfg.enable_follow_up {
        return Ok(0);
    }
    if !cfg
        .allowed_private_peers
        .iter()
        .any(|p| p.trim() == peer_id.trim())
    {
        return Ok(0);
    }
    let tz = tz_offset_in_tx(tx)?;
    let min_due = now_ms.saturating_add(30 * MIN_MS);
    let max_due = now_ms.saturating_add(14 * DAY_MS);
    let source_ref = format!("reflect:{turn_id}");
    let mut inserted = 0usize;

    for fu in followups {
        let due_at_ms = if let Some(target_date) = fu.target_date.as_deref()
            && let Some(target_day) = parse_local_iso_date_to_day(target_date)
        {
            let hour = i64::from(fu.target_hour.unwrap_or(18).min(23));
            let raw_due = target_day
                .saturating_mul(DAY_MS)
                .saturating_sub(tz)
                .saturating_add(hour.saturating_mul(HOUR_MS));
            raw_due.clamp(min_due, max_due)
        } else if let Some(hours) = fu.due_in_hours {
            now_ms
                .saturating_add(i64::from(hours).saturating_mul(HOUR_MS))
                .clamp(min_due, max_due)
        } else {
            continue;
        };
        let expires_at_ms = due_at_ms.saturating_add(8 * HOUR_MS);
        let due_day = local_day(due_at_ms, tz);
        let topic_slug = normalize_followup_topic_slug(&fu.topic);
        let dedup_key = format!("rfu:{peer_id}:{due_day}:{topic_slug}");
        if insert_candidate_idempotent_in_tx(
            tx,
            &dedup_key,
            &peer_id,
            conv,
            ProactiveTriggerKind::FollowUp,
            fu.topic.trim(),
            fu.context_fact.trim(),
            Some(&source_ref),
            due_at_ms,
            expires_at_ms,
            now_ms,
        )?
        .is_some()
        {
            inserted += 1;
        }
    }
    Ok(inserted)
}

/// Deterministic zero-LLM scan of commitment reminders, Phase 1 life spillover events,
/// and low-frequency idle check-ins for whitelisted peers.
pub(super) fn scan_proactive_sources_in_tx(tx: &Transaction, now_ms: i64) -> Result<usize, Error> {
    let (cfg, _, _) = load_proactive_companion_config_in_tx(tx)?;
    if !cfg.enabled || cfg.mode == "off" || cfg.allowed_private_peers.is_empty() {
        return Ok(0);
    }
    let tz = tz_offset_in_tx(tx)?;
    let day = local_day(now_ms, tz);
    let mut created = 0usize;

    let life_state = super::world_life::load_saved_life_state_in_tx(tx)?;
    let urgency_bp = compute_physiological_urgency_bp(life_state.as_ref());
    let map_prof = super::world_life::load_active_world_map_and_profile_in_tx(tx)?;
    let weather_label = map_prof
        .as_ref()
        .and_then(|(m, _)| super::world_life::load_weather_snapshot_in_tx(tx, &m.world_id).ok())
        .flatten()
        .map(|w| w.format_label());

    for raw_peer in &cfg.allowed_private_peers {
        let peer_id = raw_peer.trim();
        let Some(conv) = resolve_private_conversation_for_peer_in_tx(tx, peer_id)? else {
            continue;
        };
        if !is_peer_authorized_in_tx(tx, peer_id, &conv, now_ms)? {
            continue;
        }

        // 1. Commitment reminders (30..60 minutes before start).
        if cfg.enable_commitment_reminder {
            let mut c_stmt = db(tx.prepare(
                "select id, start, condition_text from world_commitments
                 where state='made' and conversation=?1 and start > ?2 and start <= ?3
                 order by start asc limit 3",
            ))?;
            let rows: Vec<(String, i64, String)> = db(db(c_stmt
                .query_map(params![conv, now_ms, now_ms.saturating_add(HOUR_MS)], |r| {
                    Ok((r.get(0)?, r.get(1)?, r.get(2)?))
                }))?
            .collect())?;
            for (cid, start_ms, cond_text) in rows {
                let dedup = format!("cm:{cid}");
                let due = now_ms.max(start_ms.saturating_sub(45 * MIN_MS));
                let snippet: String = cond_text.trim().chars().take(120).collect();
                let fact = format!("和对方有即将开始的约定「{snippet}」，可以提前自然确认一下安排");
                if insert_candidate_idempotent_in_tx(
                    tx,
                    &dedup,
                    peer_id,
                    &conv,
                    ProactiveTriggerKind::CommitmentReminder,
                    "约定前自然确认",
                    &fact,
                    Some(&format!("commitment:{cid}")),
                    due,
                    start_ms,
                    now_ms,
                )?
                .is_some()
                {
                    created += 1;
                }
            }
        }

        // 2. Life spillover from recent real world_life_events (within last 30m).
        if cfg.enable_life_spillover {
            let cutoff = now_ms.saturating_sub(30 * MIN_MS);
            let mut e_stmt = db(tx.prepare(
                "select id, kind, result_json, occurred_at from world_life_events
                 where kind in ('life_block_completed','sleep_woke_up','external_lock_released','meal_planned')
                   and occurred_at >= ?1 and occurred_at <= ?2
                 order by occurred_at desc limit 3",
            ))?;
            let rows: Vec<(String, String, String, i64)> = db(db(e_stmt
                .query_map(params![cutoff, now_ms], |r| {
                    Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
                }))?
            .collect())?;
            for (eid, ekind, rjson, occ) in rows {
                let detail = serde_json::from_str::<Value>(&rjson)
                    .ok()
                    .and_then(|v| {
                        v.get("detail")
                            .or_else(|| v.get("title"))
                            .and_then(Value::as_str)
                            .map(str::to_owned)
                    })
                    .unwrap_or_else(|| ekind.clone());
                if detail.trim().is_empty() {
                    continue;
                }
                let dedup = format!("ls:{peer_id}:{eid}");
                let topic = match ekind.as_str() {
                    "sleep_woke_up" => "刚睡醒顺口打个招呼",
                    "external_lock_released" => "刚结束手头的事随口聊两句",
                    "meal_planned" => "刚吃过或正准备吃饭随口分享",
                    _ => "刚结束日常活动随口分享",
                };
                let fact = format!("你刚经历的真实生活动态：{detail}");
                if insert_candidate_idempotent_in_tx(
                    tx,
                    &dedup,
                    peer_id,
                    &conv,
                    ProactiveTriggerKind::LifeSpillover,
                    topic,
                    &fact,
                    Some(&format!("life_event:{eid}")),
                    occ.saturating_add(2 * MIN_MS).max(now_ms),
                    occ.saturating_add(3 * HOUR_MS),
                    now_ms,
                )?
                .is_some()
                {
                    created += 1;
                }
            }

            // 2b. High-hunger physiological spillover (awake & not HardBusy, hunger_bp >= 7500).
            if urgency_bp >= 4444
                && let Some(st) = &life_state
            {
                let hour = local_hour(now_ms, tz);
                let meal_slot = match hour {
                    6..=10 => "morning",
                    11..=14 => "noon",
                    17..=21 => "evening",
                    _ => "late",
                };
                let dedup = format!("ls_hunger:{peer_id}:{day}:{meal_slot}");
                let mut ctx_parts = Vec::new();
                if let Some((map, _)) = &map_prof
                    && let Some(loc) = format_location_label(st, map)
                {
                    ctx_parts.push(format!("当下你在{loc}"));
                }
                if let Some(w) = &weather_label {
                    ctx_parts.push(format!("今天天气：{w}"));
                }
                let hunger_desc = format_hunger_label(st, now_ms)
                    .unwrap_or_else(|| "肚子挺饿了，该找点东西吃了".into());
                ctx_parts.push(format!("当前生理感受：{hunger_desc}"));
                let fact = ctx_parts.join("；");
                if insert_candidate_idempotent_in_tx(
                    tx,
                    &dedup,
                    peer_id,
                    &conv,
                    ProactiveTriggerKind::LifeSpillover,
                    "肚子饿了随口念叨吃的",
                    &fact,
                    Some("physiology:hunger"),
                    now_ms,
                    now_ms.saturating_add(2 * HOUR_MS),
                    now_ms,
                )?
                .is_some()
                {
                    created += 1;
                }
            }
        }

        // 3. Low-frequency idle check-in (strictly requires unreplied_streak == 0 & long idle;
        //    threshold modestly shortened by up to 35% as physiological urgency rises).
        if cfg.enable_idle_checkin {
            let eff_idle_threshold = effective_idle_checkin_threshold_ms(
                cfg.checkin_idle_threshold_ms,
                cfg.min_interval_ms,
                urgency_bp,
            );
            let pstate: Option<(i64, Option<i64>)> = db(tx
                .query_row(
                    "select unreplied_streak, last_inbound_at_ms from proactive_peer_state where peer_id=?1",
                    [peer_id],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional())?;
            if let Some((streak, Some(last_in))) = pstate
                && streak == 0
                && now_ms.saturating_sub(last_in) >= eff_idle_threshold
            {
                let dedup = format!("ic:{peer_id}:{day}");
                let mut ctx_parts = Vec::new();
                if let (Some(st), Some((map, _))) = (&life_state, &map_prof)
                    && let Some(loc) = format_location_label(st, map)
                {
                    ctx_parts.push(format!("当下你在{loc}"));
                }
                if let Some(w) = &weather_label {
                    ctx_parts.push(format!("今天天气：{w}"));
                }
                let hours_idle = now_ms.saturating_sub(last_in) / HOUR_MS;
                ctx_parts.push(format!(
                    "和对方大约 {hours_idle} 小时没聊了，可以自然轻戳一句近况"
                ));
                let fact = ctx_parts.join("；");
                if insert_candidate_idempotent_in_tx(
                    tx,
                    &dedup,
                    peer_id,
                    &conv,
                    ProactiveTriggerKind::IdleCheckin,
                    "许久未聊自然问候",
                    &fact,
                    None,
                    now_ms,
                    now_ms.saturating_add(6 * HOUR_MS),
                    now_ms,
                )?
                .is_some()
                {
                    created += 1;
                }
            }
        }
    }

    Ok(created)
}

fn load_recent_private_history_in_tx(
    tx: &Transaction,
    conv: &str,
    now_ms: i64,
    tz_offset_ms: i64,
) -> Result<Vec<HistoryRound>, Error> {
    let mut stmt = db(tx.prepare(
        "select e.seq,
                e.kind,
                case
                    when length(trim(e.body)) > 0 then e.body
                    else coalesce(
                        (
                            select '[图片] ' || ma.caption
                            from message_media mm
                            join media_assets ma on ma.asset_id = mm.asset_id
                            where mm.message_id = e.message_id
                              and mm.status = 'ready'
                              and ma.status = 'ready'
                              and ma.caption is not null
                              and length(trim(ma.caption)) > 0
                            order by mm.segment_index asc
                            limit 1
                        ),
                        ''
                    )
                end,
                e.occurred_at
         from events e
         left join inbox i on i.input_id = e.input_id
         left join memory_sources s
                on s.instance = coalesce(i.instance, '')
               and s.kind = 'message'
               and s.id = e.message_id
         where e.conversation = ?1
           and e.kind in ('user_message', 'assistant_message')
           and (s.state is null or s.state = 'active')
           and (i.disposition is null or i.disposition not in ('skipped', 'filtered'))
           and e.body not like '[debug] %'
           and not exists(
               select 1 from event_origins eo
               where eo.message_id = e.message_id
                 and eo.origin in ('command', 'debug')
           )
           and not exists(
               select 1 from event_origins eo
               where e.input_id is not null
                 and eo.input_id = e.input_id
                 and (
                     eo.origin = 'command'
                     or (
                         eo.origin = 'debug'
                         and (
                             e.kind = 'assistant_message'
                             or ltrim(e.body) like '/%'
                         )
                     )
                 )
           )
           and not exists(
               select 1 from inbox di
               where di.input_id = e.input_id
                 and (
                     trim(di.payload) = '/debug' or ltrim(di.payload) like '/debug %'
                     or trim(di.payload) = '/reset' or ltrim(di.payload) like '/reset %'
                     or trim(di.payload) = '/重置' or ltrim(di.payload) like '/重置 %'
                     or trim(di.payload) = '/life' or ltrim(di.payload) like '/life %'
                     or trim(di.payload) = '/生活' or ltrim(di.payload) like '/生活 %'
                 )
           )
           and e.seq > coalesce(
               (
                   select max(hc.anchor_seq) from history_checkpoints hc
                   where hc.conversation = ?1
                     and hc.status = 'anchored'
                     and hc.reason in ('user_reset', 'provider_content_filter')
               ),
               0
           )
           and not exists(
               select m.actor from members m
               where m.conversation = ?1 and m.since <= ?2 and (m.until is null or m.until > ?2)
               except select r.actor from event_readers r where r.message_id = e.message_id
           )
         order by e.seq desc limit 16",
    ))?;
    let mut rows: Vec<(i64, String, String, i64)> = db(db(stmt
        .query_map(params![conv, now_ms], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
        }))?
    .collect())?;
    rows.reverse();
    let mut rounds: Vec<HistoryRound> = Vec::new();
    let mut cur: Option<HistoryRound> = None;
    for (seq, kind, body, occurred_at) in rows {
        if body.trim().is_empty() {
            continue;
        }
        let time_label = silian_world::format_memory_time_tag(occurred_at, now_ms, tz_offset_ms);
        if kind == "user_message" {
            if let Some(prev) = cur.take() {
                rounds.push(prev);
            }
            cur = Some(HistoryRound {
                seq_start: seq,
                seq_end: seq,
                messages: vec![WireMessage::User { content: body }],
                leaf_refs: Vec::new(),
                time_label,
            });
        } else if kind == "assistant_message" {
            if let Some(mut r) = cur.take() {
                r.seq_end = seq;
                r.messages.push(WireMessage::Assistant {
                    content: Some(body),
                    tool_calls: Vec::new(),
                });
                rounds.push(r);
            } else {
                rounds.push(HistoryRound {
                    seq_start: seq,
                    seq_end: seq,
                    messages: vec![WireMessage::Assistant {
                        content: Some(body),
                        tool_calls: Vec::new(),
                    }],
                    leaf_refs: Vec::new(),
                    time_label,
                });
            }
        }
    }
    if let Some(last) = cur {
        rounds.push(last);
    }
    Ok(rounds)
}

fn record_proactive_audits_in_tx(
    tx: &Transaction,
    audits: &[CallAuditRecord],
) -> Result<(), Error> {
    for a in audits {
        let has_reason = i64::from(a.review_reason.is_some());
        db(tx.execute(
            "insert or ignore into call_audits(
               call_id,turn,attempt,role,provider_id,model,input_watermark,
               started_at,finished_at,outcome_kind,request_id,http_status,
               prompt_tokens,completion_tokens,total_tokens,
               dropped_rounds,summarized_rounds,estimated_input_tokens,
               draft_id,has_reason,config_summary_json
             ) values(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19,?20,?21)",
            params![
                a.call_id,
                a.turn,
                a.attempt,
                a.role.as_str(),
                a.provider_id,
                a.model,
                a.input_watermark,
                a.started_at,
                a.finished_at,
                a.outcome_kind,
                a.meta.request_id,
                a.meta.http_status.map(i64::from),
                a.meta.usage.prompt_tokens.map(|v| v as i64),
                a.meta.usage.completion_tokens.map(|v| v as i64),
                a.meta.usage.total_tokens.map(|v| v as i64),
                a.meta.dropped_rounds as i64,
                a.meta.summarized_rounds as i64,
                i64::from(a.meta.estimated_input_tokens),
                a.draft_id,
                has_reason,
                a.config_summary_json
            ],
        ))?;
        if let Some(reason) = &a.review_reason {
            db(tx.execute(
                "insert or ignore into review_reasons(call_id,turn,conversation,reason,created_at)
                 values(?1,?2,?3,?4,?5)",
                params![a.call_id, a.turn, a.conversation, reason, a.finished_at],
            ))?;
        }
    }
    Ok(())
}

#[derive(Debug)]
struct PreparedProactiveJob {
    candidate_id: String,
    peer_id: String,
    conversation: String,
    trigger_kind: ProactiveTriggerKind,
    shadow_only: bool,
    draft_req: ProactiveDraftRequest,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProactiveStepOutcome {
    pub processed: bool,
    pub candidate_id: Option<String>,
    pub state: Option<String>,
    pub action_id: Option<String>,
    pub reason: Option<String>,
}

/// Settle a queued proactive companion candidate once its outbound delivery reaches a
/// terminal outcome (`confirmed` -> `sent` + budget/streak accounting; `failed`/`unknown`/`suppressed`
/// -> `canceled` with zero budget/streak charge).
pub(super) fn on_delivery_settled_in_tx(
    tx: &Transaction,
    action_id: &str,
    confirmed: bool,
    reason: &str,
    now_ms: i64,
) -> Result<(), Error> {
    let row: Option<(String, String, String, String)> = db(tx
        .query_row(
            "select candidate_id, peer_id, conversation, trigger_kind
             from proactive_candidates
             where action_id=?1 and state='pending'",
            [action_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .optional())?;
    let Some((candidate_id, peer_id, conversation, trigger_kind)) = row else {
        return Ok(());
    };
    if confirmed {
        let tz = tz_offset_in_tx(tx)?;
        let today = local_day(now_ms, tz);
        db(tx.execute(
            "update proactive_candidates
             set state='sent', outcome_reason='sent', updated_at_ms=?1
             where candidate_id=?2 and state='pending'",
            params![now_ms, candidate_id],
        ))?;
        db(tx.execute(
            "insert into proactive_peer_state(
               peer_id,conversation,unreplied_streak,last_proactive_at_ms,last_inbound_at_ms,
               sent_day,sent_count,shadow_day,shadow_count,updated_at_ms
             ) values(?1,?2,1,?3,null,?4,1,null,0,?3)
             on conflict(peer_id) do update set
               unreplied_streak=unreplied_streak+1,
               last_proactive_at_ms=?3,
               sent_day=?4,
               sent_count=case when sent_day=?4 then sent_count+1 else 1 end,
               updated_at_ms=?3",
            params![peer_id, conversation, now_ms, today],
        ))?;
        decision::append(
            tx,
            json!({
                "proactive_companion_sent": candidate_id,
                "peer_id": peer_id,
                "action_id": action_id,
                "trigger": trigger_kind,
            }),
        )?;
        super::world_life::apply_proactive_hold_in_tx(tx, now_ms)?;
    } else {
        db(tx.execute(
            "update proactive_candidates
             set state='canceled', outcome_reason=?1, updated_at_ms=?2
             where candidate_id=?3 and state='pending'",
            params![reason, now_ms, candidate_id],
        ))?;
        decision::append(
            tx,
            json!({
                "proactive_companion_canceled": candidate_id,
                "peer_id": peer_id,
                "action_id": action_id,
                "reason": reason,
            }),
        )?;
    }
    Ok(())
}

impl Store {
    pub fn sync_proactive_companion_from_config(
        &self,
        cfg: &ProactiveCompanionConfig,
        now_ms: i64,
    ) -> Result<(), Error> {
        cfg.validate().map_err(|_| Error::Invalid)?;
        self.write(|tx| {
            let existing: Option<String> = db(tx
                .query_row(
                    "select updated_by from proactive_companion_config where id=1",
                    [],
                    |r| r.get(0),
                )
                .optional())?;
            if existing.as_deref() == Some("admin") {
                return Ok(());
            }
            let raw = serde_json::to_string(cfg).map_err(|_| Error::Invalid)?;
            db(tx.execute(
                "insert into proactive_companion_config(id,config_json,updated_at,updated_by)
                 values(1,?1,?2,'config')
                 on conflict(id) do update set
                   config_json=excluded.config_json,
                   updated_at=excluded.updated_at,
                   updated_by='config'",
                params![raw, now_ms],
            ))?;
            Ok(())
        })
    }

    pub fn scan_proactive_sources(&self, now_ms: i64) -> Result<usize, Error> {
        self.write(|tx| scan_proactive_sources_in_tx(tx, now_ms))
    }

    /// Execute one due proactive companion candidate through gating -> out-of-tx Express+Review
    /// -> rechecked atomic commit (Shadow log OR Send with segmented delivery).
    pub fn step_proactive_companion_once(
        &self,
        gateway: &dyn RoleGateway,
        now_ms: i64,
    ) -> Result<ProactiveStepOutcome, Error> {
        // Snapshot active typing status BEFORE entering the SQLite write transaction.
        let typing_snapshot = self.snapshot_active_typing();

        // Phase A: Short write transaction to select highest-priority due candidate, evaluate
        // deterministic gates, and prepare out-of-transaction draft context (or defer/expire/suppress).
        let prep: Result<Option<PreparedProactiveJob>, ProactiveStepOutcome> = self.write(|tx| {
            let (cfg, _, _) = load_proactive_companion_config_in_tx(tx)?;
            struct CandidateRow {
                cid: String,
                peer_id: String,
                conv: String,
                tk_raw: String,
                topic: String,
                context_fact: String,
                src_ref: Option<String>,
                due_at_ms: i64,
                expires_at: i64,
            }
            let mut c_stmt = db(tx.prepare(
                "select candidate_id, peer_id, conversation, trigger_kind, topic,
                        context_fact, source_ref, due_at_ms, expires_at_ms
                 from proactive_candidates
                 where state='pending' and action_id is null and due_at_ms <= ?1
                 order by due_at_ms asc, rowid asc limit 16",
            ))?;
            let rows: Vec<CandidateRow> = db(db(c_stmt.query_map([now_ms], |r| {
                Ok(CandidateRow {
                    cid: r.get(0)?,
                    peer_id: r.get(1)?,
                    conv: r.get(2)?,
                    tk_raw: r.get(3)?,
                    topic: r.get(4)?,
                    context_fact: r.get(5)?,
                    src_ref: r.get(6)?,
                    due_at_ms: r.get(7)?,
                    expires_at: r.get(8)?,
                })
            }))?
            .collect())?;
            drop(c_stmt);
            if rows.is_empty() {
                return Ok(Ok(None));
            }
            let world_life_state = super::world_life::load_saved_life_state_in_tx(tx)?;
            let urgency_bp = compute_physiological_urgency_bp(world_life_state.as_ref());
            let Some((_, chosen)) = rows.into_iter().enumerate().min_by_key(|(idx, r)| {
                let kind = ProactiveTriggerKind::parse(&r.tk_raw)
                    .unwrap_or(ProactiveTriggerKind::LifeSpillover);
                let prio = proactive_candidate_priority(kind, r.src_ref.as_deref(), urgency_bp);
                (std::cmp::Reverse(prio), r.due_at_ms, *idx)
            }) else {
                return Ok(Ok(None));
            };
            let CandidateRow {
                cid,
                peer_id,
                conv,
                tk_raw,
                topic,
                context_fact,
                expires_at,
                ..
            } = chosen;
            let trigger_kind =
                ProactiveTriggerKind::parse(&tk_raw).unwrap_or(ProactiveTriggerKind::LifeSpillover);
            let tz = tz_offset_in_tx(tx)?;
            let today = local_day(now_ms, tz);
            let target_authorized = is_peer_authorized_in_tx(tx, &peer_id, &conv, now_ms)?;
            let has_concurrent_inbound: bool = db(tx.query_row(
                "select exists(select 1 from inbox where conversation=?1 and disposition in ('pending','presented','deferred'))",
                [&conv],
                |r| r.get(0),
            ))?;
            let typing_ttl = self
                .batching_for_conversation_in_tx(tx, &conv)?
                .private_typing_extend_ms
                .max(10_000);
            let is_peer_typing = typing_snapshot
                .get(&conv)
                .is_some_and(|&ts| ts <= now_ms && now_ms.saturating_sub(ts) < typing_ttl);
            let has_inflight_proactive: bool = db(tx.query_row(
                "select exists(select 1 from proactive_candidates where peer_id=?1 and state='pending' and action_id is not null)",
                [&peer_id],
                |r| r.get(0),
            ))?;
            if has_inflight_proactive {
                let next_due = now_ms.saturating_add(60_000);
                db(tx.execute(
                    "update proactive_candidates set due_at_ms=?1, outcome_reason='inflight_delivery', updated_at_ms=?2
                     where candidate_id=?3",
                    params![next_due, now_ms, cid],
                ))?;
                return Ok(Err(ProactiveStepOutcome {
                    processed: true,
                    candidate_id: Some(cid),
                    state: Some("deferred".into()),
                    action_id: None,
                    reason: Some("inflight_delivery".into()),
                }));
            }
            type PeerStateRow = (i64, Option<i64>, Option<i64>, Option<i64>, i64);
            let peer_row: Option<PeerStateRow> = db(tx
                .query_row(
                    "select unreplied_streak, last_proactive_at_ms, last_inbound_at_ms, sent_day, sent_count
                     from proactive_peer_state where peer_id=?1",
                    [&peer_id],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
                )
                .optional())?;
            let (unreplied_streak, last_proactive_at_ms, last_inbound_at_ms, sent_today) =
                match peer_row {
                    Some((st, lp, li, sd, sc)) => (
                        st.max(0) as u32,
                        lp,
                        li,
                        if sd == Some(today) { sc } else { 0 },
                    ),
                    None => (0, None, None, 0),
                };

            let peer_actor: String = {
                let route_info: Option<(String, String)> = db(tx
                    .query_row(
                        "select route_instance, self_id from conversation_routes
                         where conversation=?1 and peer_kind='private' limit 1",
                        [&conv],
                        |r| Ok((r.get(0)?, r.get(1)?)),
                    )
                    .optional())?;
                match route_info {
                    Some((inst, sid)) => silian_protocol::Route {
                        instance: inst,
                        self_id: sid,
                    }
                    .actor_id(&peer_id)
                    .0,
                    None => peer_id.clone(),
                }
            };
            let peer_person_id = super::world::resolve_person_id_in_tx(tx, &peer_actor)?;
            let stored_social =
                super::world::load_decayed_global_social_state_in_tx(tx, &peer_person_id, now_ms)?;
            let social_state = stored_social.unwrap_or(silian_world::SocialState {
                familiarity: 6500,
                trust: 7000,
                warmth: 6500,
                tension: 0,
                caution_habit: false,
            });
            let protection_gate = super::mood_protection::load_protection_gate_in_tx(
                tx,
                &peer_person_id,
                now_ms,
            )?;
            let persisted_mood =
                super::mood_protection::load_or_init_persistent_mood_in_tx(tx, now_ms)?;
            let phys_for_eval = match world_life_state.as_ref() {
                Some(st) => silian_world::MoodPhysiologyInput::from_world_life(st, false, false),
                None => {
                    silian_world::MoodPhysiologyInput::neutral(silian_world::Presence::Idle, false, false)
                }
            };
            let decayed_mood = silian_world::decay_mood(
                &persisted_mood,
                &silian_world::physiology_equilibrium(&phys_for_eval),
                now_ms,
            );
            let tier = silian_world::relationship_tier(&social_state);
            let policy_decision = silian_world::evaluate_policy_decision(
                tier,
                "private",
                &decayed_mood,
                protection_gate,
            );
            let map_prof = super::world_life::load_active_world_map_and_profile_in_tx(tx)?;
            let is_at_home = match (world_life_state.as_ref(), map_prof.as_ref()) {
                (Some(st), Some((map, prof))) => {
                    st.current_location_id == prof.home_location_id
                        || st.current_location_id == prof.sleep_location_id
                        || silian_world::find_location(map, &st.current_location_id)
                            .is_some_and(|l| l.zone == "home")
                }
                _ => true,
            };
            let verdict = evaluate_proactive_companion(
                &cfg,
                &ProactiveCompanionEvalInput {
                    now_ms,
                    tz_offset_ms: tz,
                    peer_id: &peer_id,
                    trigger_kind,
                    expires_at_ms: expires_at,
                    target_authorized,
                    evidence_valid: !context_fact.trim().is_empty(),
                    has_concurrent_inbound,
                    is_peer_typing,
                    last_inbound_at_ms,
                    last_proactive_at_ms,
                    unreplied_streak,
                    sent_today,
                    world_life_state: world_life_state.as_ref(),
                    is_at_home,
                    policy_decision: Some(&policy_decision),
                },
            );

            match verdict {
                ProactiveCompanionVerdict::DeferUntil { until_ms, reason } => {
                    db(tx.execute(
                        "update proactive_candidates set due_at_ms=?1, outcome_reason=?2, updated_at_ms=?3
                         where candidate_id=?4",
                        params![until_ms, reason, now_ms, cid],
                    ))?;
                    Ok(Err(ProactiveStepOutcome {
                        processed: true,
                        candidate_id: Some(cid),
                        state: Some("deferred".into()),
                        action_id: None,
                        reason: Some(reason.into()),
                    }))
                }
                ProactiveCompanionVerdict::SuppressConcurrent => {
                    db(tx.execute(
                        "update proactive_candidates set state='suppressed_concurrent',
                         outcome_reason='concurrent_inbound', updated_at_ms=?1 where candidate_id=?2",
                        params![now_ms, cid],
                    ))?;
                    Ok(Err(ProactiveStepOutcome {
                        processed: true,
                        candidate_id: Some(cid),
                        state: Some("suppressed_concurrent".into()),
                        action_id: None,
                        reason: Some("concurrent_inbound".into()),
                    }))
                }
                ProactiveCompanionVerdict::Expire(reason) => {
                    db(tx.execute(
                        "update proactive_candidates set state='expired',
                         outcome_reason=?1, updated_at_ms=?2 where candidate_id=?3",
                        params![reason, now_ms, cid],
                    ))?;
                    Ok(Err(ProactiveStepOutcome {
                        processed: true,
                        candidate_id: Some(cid),
                        state: Some("expired".into()),
                        action_id: None,
                        reason: Some(reason.into()),
                    }))
                }
                ProactiveCompanionVerdict::ShadowOnly | ProactiveCompanionVerdict::Fire => {
                    let shadow_only = matches!(verdict, ProactiveCompanionVerdict::ShadowOnly);
                    // Build PersonaContext via unified post-WorldLife mood & policy projection.
                    let (mut persona, persona_guard_snippets, effective_policy) =
                        match super::admin_store::build_unified_persona_context_in_tx(
                            tx,
                            None,
                            Some(&peer_person_id),
                            &social_state,
                            "private",
                            &[],
                            false,
                            now_ms,
                        )? {
                            Some((p, g, pol)) => (Some(p), g, pol),
                            None => (None, Vec::new(), policy_decision.clone()),
                        };
                    let mut permitted_claims = vec![context_fact.clone()];
                    if let Some(ref mut p_ctx) = persona
                        && let Some(ref w) = p_ctx.weather_label
                    {
                        permitted_claims.push(format!("当前天气：{w}"));
                    }
                    let history = load_recent_private_history_in_tx(tx, &conv, now_ms, tz)?;
                    let working_memory = super::memory_infra::load_working_memory_in_tx(
                        tx,
                        &conv,
                        "private",
                        Some(&peer_person_id),
                        now_ms,
                        tz,
                        6,
                    )?;
                    let watermark: i64 = db(tx.query_row(
                        "select coalesce(max(seq), 0) from events where conversation=?1",
                        [&conv],
                        |r| r.get(0),
                    ))?;
                    let tone = effective_policy.effective_tone.as_str().to_owned();
                    Ok(Ok(Some(PreparedProactiveJob {
                        candidate_id: cid.clone(),
                        peer_id,
                        conversation: conv.clone(),
                        trigger_kind,
                        shadow_only,
                        draft_req: ProactiveDraftRequest {
                            candidate_id: cid,
                            conversation: conv,
                            trigger_kind: trigger_kind.as_str().into(),
                            topic,
                            permitted_claims,
                            tone,
                            persona,
                            persona_guard_snippets,
                            history,
                            working_memory,
                            input_watermark: watermark,
                        },
                    })))
                }
            }
        })?;

        let job = match prep {
            Ok(Some(j)) => j,
            Ok(None) => {
                return Ok(ProactiveStepOutcome {
                    processed: false,
                    candidate_id: None,
                    state: None,
                    action_id: None,
                    reason: None,
                });
            }
            Err(early) => return Ok(early),
        };

        // Phase B: Out-of-transaction Express + OutputLeakGuard + Review!
        let outcome = draft_and_review_proactive(gateway, &job.draft_req, || now_ms);

        // Phase C: Short write transaction to record audits, re-check concurrency & gates, and commit.
        self.write(|tx| {
            record_proactive_audits_in_tx(tx, &outcome.audits)?;
            let draft_text = match &outcome.draft {
                Ok(text) => text.clone(),
                Err("skipped_by_model") => {
                    db(tx.execute(
                        "update proactive_candidates
                         set state='canceled', outcome_reason='skipped_by_model', updated_at_ms=?1
                         where candidate_id=?2 and state='pending'",
                        params![now_ms, job.candidate_id],
                    ))?;
                    decision::append(
                        tx,
                        json!({
                            "proactive_companion_skipped": job.candidate_id,
                            "peer_id": job.peer_id,
                            "trigger": job.trigger_kind.as_str(),
                            "reason": "skipped_by_model",
                        }),
                    )?;
                    return Ok(ProactiveStepOutcome {
                        processed: true,
                        candidate_id: Some(job.candidate_id),
                        state: Some("canceled".into()),
                        action_id: None,
                        reason: Some("skipped_by_model".into()),
                    });
                }
                Err(reason) => {
                    db(tx.execute(
                        "update proactive_candidates
                         set state='blocked_review', outcome_reason=?1, updated_at_ms=?2
                         where candidate_id=?3 and state='pending'",
                        params![reason, now_ms, job.candidate_id],
                    ))?;
                    return Ok(ProactiveStepOutcome {
                        processed: true,
                        candidate_id: Some(job.candidate_id),
                        state: Some("blocked_review".into()),
                        action_id: None,
                        reason: Some((*reason).into()),
                    });
                }
            };

            // Re-check candidate is still pending & no concurrent inbound arrived during LLM I/O!
            let still_pending: bool = db(tx.query_row(
                "select exists(select 1 from proactive_candidates where candidate_id=?1 and state='pending')",
                [&job.candidate_id],
                |r| r.get(0),
            ))?;
            if !still_pending {
                return Ok(ProactiveStepOutcome {
                    processed: true,
                    candidate_id: Some(job.candidate_id),
                    state: Some("suppressed_concurrent".into()),
                    action_id: None,
                    reason: Some("state_changed_inflight".into()),
                });
            }
            let has_concurrent_inbound: bool = db(tx.query_row(
                "select exists(select 1 from inbox where conversation=?1 and disposition in ('pending','presented','deferred'))",
                [&job.conversation],
                |r| r.get(0),
            ))?;
            if has_concurrent_inbound {
                db(tx.execute(
                    "update proactive_candidates
                     set state='suppressed_concurrent', draft_text=?1,
                         outcome_reason='concurrent_inbound_inflight', updated_at_ms=?2
                     where candidate_id=?3",
                    params![draft_text, now_ms, job.candidate_id],
                ))?;
                return Ok(ProactiveStepOutcome {
                    processed: true,
                    candidate_id: Some(job.candidate_id),
                    state: Some("suppressed_concurrent".into()),
                    action_id: None,
                    reason: Some("concurrent_inbound_inflight".into()),
                });
            }

            let tz = tz_offset_in_tx(tx)?;
            let today = local_day(now_ms, tz);

            if job.shadow_only {
                db(tx.execute(
                    "update proactive_candidates
                     set state='shadowed', draft_text=?1, outcome_reason='shadow_mode', updated_at_ms=?2
                     where candidate_id=?3",
                    params![draft_text, now_ms, job.candidate_id],
                ))?;
                db(tx.execute(
                    "insert into proactive_peer_state(
                       peer_id,conversation,unreplied_streak,last_proactive_at_ms,last_inbound_at_ms,
                       sent_day,sent_count,shadow_day,shadow_count,updated_at_ms
                     ) values(?1,?2,0,null,null,null,0,?3,1,?4)
                     on conflict(peer_id) do update set
                       shadow_day=?3,
                       shadow_count=case when shadow_day=?3 then shadow_count+1 else 1 end,
                       updated_at_ms=?4",
                    params![job.peer_id, job.conversation, today, now_ms],
                ))?;
                decision::append(
                    tx,
                    json!({
                        "proactive_companion_shadowed": job.candidate_id,
                        "peer_id": job.peer_id,
                        "trigger": job.trigger_kind.as_str(),
                    }),
                )?;
                return Ok(ProactiveStepOutcome {
                    processed: true,
                    candidate_id: Some(job.candidate_id),
                    state: Some("shadowed".into()),
                    action_id: None,
                    reason: Some("shadow_mode".into()),
                });
            }

            // Re-verify config & authorization before real outbound commit!
            let (cfg, _, _) = load_proactive_companion_config_in_tx(tx)?;
            if !cfg.enabled
                || cfg.mode != "send"
                || !cfg
                    .allowed_private_peers
                    .iter()
                    .any(|p| p.trim() == job.peer_id.trim())
                || !is_peer_authorized_in_tx(tx, &job.peer_id, &job.conversation, now_ms)?
            {
                db(tx.execute(
                    "update proactive_candidates
                     set state='expired', outcome_reason='policy_changed_inflight', updated_at_ms=?1
                     where candidate_id=?2",
                    params![now_ms, job.candidate_id],
                ))?;
                return Ok(ProactiveStepOutcome {
                    processed: true,
                    candidate_id: Some(job.candidate_id),
                    state: Some("expired".into()),
                    action_id: None,
                    reason: Some("policy_changed_inflight".into()),
                });
            }

            let mid = uid();
            let aid = uid();
            db(tx.execute(
                "update conversations set head=head+1 where id=?1",
                [&job.conversation],
            ))?;
            db(tx.execute(
                "insert into events(message_id,conversation,seq,input_id,kind,body,occurred_at,audience_version)
                 select ?1,id,head,null,'assistant_message',?2,?3,audience_version
                 from conversations where id=?4",
                params![mid, draft_text, now_ms, job.conversation],
            ))?;
            super::decision::record_event_origin_in_tx(
                tx,
                &mid,
                None,
                ReplyOrigin::Proactive,
                now_ms,
            )?;
            db(tx.execute(
                "insert into event_readers
                 select distinct ?1,actor from members
                 where conversation=?2 and since<=?3 and (until is null or until>?3)",
                params![mid, job.conversation, now_ms],
            ))?;
            db(tx.execute(
                "insert into delivery(action,message,state) values(?1,?2,'pending')",
                params![aid, mid],
            ))?;
            super::onebot::record_delivery_route(tx, &aid, &job.conversation)?;
            let (route_ck, _, _, _, _) =
                super::onebot::lookup_conversation_route(tx, &job.conversation)?;
            if route_ck == "onebot" {
                let (seg_cfg, _, _) =
                    super::admin_store::load_segmented_reply_config_in_tx(tx)?;
                let parts = plan_segmented_reply(
                    &seg_cfg,
                    ReplyOrigin::Proactive,
                    "private",
                    &draft_text,
                    &aid,
                );
                if parts.len() >= 2 {
                    let part_total = i64::try_from(parts.len()).unwrap_or(1);
                    for part in &parts {
                        let not_before_ms = if part.index == 0 { now_ms } else { 0 };
                        db(tx.execute(
                            "insert into delivery_parts(
                               action,part_index,part_total,text,delay_ms,not_before_ms,state,number
                             ) values(?1,?2,?3,?4,?5,?6,'pending',0)",
                            params![
                                aid,
                                i64::from(part.index),
                                part_total,
                                part.text,
                                part.delay_ms,
                                not_before_ms
                            ],
                        ))?;
                    }
                }
            }
            db(tx.execute(
                "insert into memory_action_policy values(?1,coalesce((select rev from memory_policy_epoch),0),null)",
                [&aid],
            ))?;
            super::world_life::apply_proactive_hold_in_tx(tx, now_ms)?;
            if route_ck == "onebot" {
                // Defer `sent` state and peer budget accounting until OneBot delivery is confirmed.
                db(tx.execute(
                    "update proactive_candidates
                     set draft_text=?1, action_id=?2, outcome_reason='queued', updated_at_ms=?3
                     where candidate_id=?4",
                    params![draft_text, aid, now_ms, job.candidate_id],
                ))?;
                decision::append(
                    tx,
                    json!({
                        "proactive_companion_queued": job.candidate_id,
                        "peer_id": job.peer_id,
                        "action_id": aid,
                        "trigger": job.trigger_kind.as_str(),
                    }),
                )?;
                Ok(ProactiveStepOutcome {
                    processed: true,
                    candidate_id: Some(job.candidate_id),
                    state: Some("queued".into()),
                    action_id: Some(aid),
                    reason: Some("queued".into()),
                })
            } else {
                db(tx.execute(
                    "update proactive_candidates
                     set state='sent', draft_text=?1, action_id=?2, outcome_reason='sent', updated_at_ms=?3
                     where candidate_id=?4",
                    params![draft_text, aid, now_ms, job.candidate_id],
                ))?;
                db(tx.execute(
                    "insert into proactive_peer_state(
                       peer_id,conversation,unreplied_streak,last_proactive_at_ms,last_inbound_at_ms,
                       sent_day,sent_count,shadow_day,shadow_count,updated_at_ms
                     ) values(?1,?2,1,?3,null,?4,1,null,0,?3)
                     on conflict(peer_id) do update set
                       unreplied_streak=unreplied_streak+1,
                       last_proactive_at_ms=?3,
                       sent_day=?4,
                       sent_count=case when sent_day=?4 then sent_count+1 else 1 end,
                       updated_at_ms=?3",
                    params![job.peer_id, job.conversation, now_ms, today],
                ))?;
                decision::append(
                    tx,
                    json!({
                        "proactive_companion_sent": job.candidate_id,
                        "peer_id": job.peer_id,
                        "action_id": aid,
                        "trigger": job.trigger_kind.as_str(),
                    }),
                )?;
                Ok(ProactiveStepOutcome {
                    processed: true,
                    candidate_id: Some(job.candidate_id),
                    state: Some("sent".into()),
                    action_id: Some(aid),
                    reason: Some("sent".into()),
                })
            }
        })
    }

    pub fn admin_proactive_companion_overview(&self, now_ms: i64) -> Result<Value, Error> {
        self.write(|tx| {
            let (cfg, updated_at, updated_by) = load_proactive_companion_config_in_tx(tx)?;
            let mut ps_stmt = db(tx.prepare(
                "select peer_id, conversation, unreplied_streak, last_proactive_at_ms,
                        last_inbound_at_ms, sent_day, sent_count, shadow_day, shadow_count, updated_at_ms
                 from proactive_peer_state order by updated_at_ms desc limit 64",
            ))?;
            let peers: Vec<Value> = db(db(ps_stmt.query_map([], |r| {
                Ok(json!({
                    "peer_id": r.get::<_, String>(0)?,
                    "conversation": r.get::<_, String>(1)?,
                    "unreplied_streak": r.get::<_, i64>(2)?,
                    "last_proactive_at_ms": r.get::<_, Option<i64>>(3)?,
                    "last_inbound_at_ms": r.get::<_, Option<i64>>(4)?,
                    "sent_day": r.get::<_, Option<i64>>(5)?,
                    "sent_count": r.get::<_, i64>(6)?,
                    "shadow_day": r.get::<_, Option<i64>>(7)?,
                    "shadow_count": r.get::<_, i64>(8)?,
                    "updated_at_ms": r.get::<_, i64>(9)?,
                }))
            }))?
            .collect())?;

            let mut c_stmt = db(tx.prepare(
                "select candidate_id, dedup_key, peer_id, conversation, trigger_kind, topic,
                        context_fact, source_ref, due_at_ms, expires_at_ms, state, draft_text,
                        action_id, outcome_reason, created_at_ms, updated_at_ms
                 from proactive_candidates order by updated_at_ms desc, rowid desc limit 60",
            ))?;
            let candidates: Vec<Value> = db(db(c_stmt.query_map([], |r| {
                Ok(json!({
                    "candidate_id": r.get::<_, String>(0)?,
                    "dedup_key": r.get::<_, String>(1)?,
                    "peer_id": r.get::<_, String>(2)?,
                    "conversation": r.get::<_, String>(3)?,
                    "trigger_kind": r.get::<_, String>(4)?,
                    "topic": r.get::<_, String>(5)?,
                    "context_fact": r.get::<_, String>(6)?,
                    "source_ref": r.get::<_, Option<String>>(7)?,
                    "due_at_ms": r.get::<_, i64>(8)?,
                    "expires_at_ms": r.get::<_, i64>(9)?,
                    "state": r.get::<_, String>(10)?,
                    "draft_text": r.get::<_, Option<String>>(11)?,
                    "action_id": r.get::<_, Option<String>>(12)?,
                    "outcome_reason": r.get::<_, Option<String>>(13)?,
                    "created_at_ms": r.get::<_, i64>(14)?,
                    "updated_at_ms": r.get::<_, i64>(15)?,
                }))
            }))?
            .collect())?;

            Ok(json!({
                "config": cfg,
                "config_updated_at": updated_at,
                "config_updated_by": updated_by,
                "peers": peers,
                "candidates": candidates,
                "now_ms": now_ms,
            }))
        })
    }

    pub fn admin_update_proactive_companion_config(
        &self,
        cfg: &ProactiveCompanionConfig,
        now_ms: i64,
    ) -> Result<Value, Error> {
        cfg.validate().map_err(|_| Error::Invalid)?;
        self.write(|tx| {
            let raw = serde_json::to_string(cfg).map_err(|_| Error::Invalid)?;
            db(tx.execute(
                "insert into proactive_companion_config(id,config_json,updated_at,updated_by)
                 values(1,?1,?2,'admin')
                 on conflict(id) do update set
                   config_json=excluded.config_json,
                   updated_at=excluded.updated_at,
                   updated_by='admin'",
                params![raw, now_ms],
            ))?;
            decision::append(
                tx,
                json!({
                    "admin_proactive_companion_config_updated": true,
                    "enabled": cfg.enabled,
                    "mode": cfg.mode,
                    "peer_count": cfg.allowed_private_peers.len(),
                    "at": now_ms
                }),
            )?;
            Ok(json!({
                "config": cfg,
                "updated_at": now_ms,
                "updated_by": "admin",
            }))
        })
    }

    pub fn admin_create_proactive_candidate(
        &self,
        req: &ProactiveCandidateCreateReq,
        now_ms: i64,
    ) -> Result<Value, Error> {
        req.validate().map_err(|_| Error::Invalid)?;
        let trigger_kind = ProactiveTriggerKind::parse(&req.trigger_kind).ok_or(Error::Invalid)?;
        self.write(|tx| {
            let peer_id = req.peer_id.trim();
            let conv =
                resolve_private_conversation_for_peer_in_tx(tx, peer_id)?.ok_or(Error::Missing)?;
            let dedup = format!(
                "manual:{peer_id}:{}:{now_ms}:{}",
                trigger_kind.as_str(),
                uid()
            );
            let cid = insert_candidate_idempotent_in_tx(
                tx,
                &dedup,
                peer_id,
                &conv,
                trigger_kind,
                req.topic.trim(),
                req.context_fact.trim(),
                req.source_ref.as_deref(),
                req.due_at_ms,
                req.expires_at_ms,
                now_ms,
            )?
            .ok_or(Error::Conflict)?;
            decision::append(
                tx,
                json!({"admin_proactive_candidate_created": cid, "peer_id": peer_id, "at": now_ms}),
            )?;
            Ok(json!({
                "candidate_id": cid,
                "peer_id": peer_id,
                "conversation": conv,
                "state": "pending",
            }))
        })
    }

    pub fn admin_cancel_proactive_candidate(
        &self,
        candidate_id: &str,
        now_ms: i64,
    ) -> Result<Value, Error> {
        let cid = candidate_id.trim();
        if cid.is_empty() {
            return Err(Error::Invalid);
        }
        self.write(|tx| {
            let changed = db(tx.execute(
                "update proactive_candidates
                 set state='canceled', outcome_reason='admin_canceled', updated_at_ms=?1
                 where candidate_id=?2 and state='pending'",
                params![now_ms, cid],
            ))?;
            if changed == 0 {
                return Err(Error::Missing);
            }
            decision::append(
                tx,
                json!({"admin_proactive_candidate_canceled": cid, "at": now_ms}),
            )?;
            Ok(json!({ "candidate_id": cid, "state": "canceled" }))
        })
    }
}
