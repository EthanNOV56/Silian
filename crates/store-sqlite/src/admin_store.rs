//! Dynamic access control, persona persistence, per-actor safety, and Admin WebUI queries/mutations.
use super::*;
use serde_json::{Value, json};
use silian_world::{
    ActivitySpec, AdversarialKind, GoalState, MoodPhysiologyInput, PersistentMoodState,
    PersonaContext, PersonaProfile, Phase, PolicyDecision, Presence, ProactiveMode,
    ProtectionGateLevel, SocialBaseline, SocialState, ToneRange, WorldbookEntry, decay_mood,
    evaluate_policy_decision, format_local_time_label, local_hour, physiology_equilibrium,
    project_dynamic_style, project_mood_and_guidance, relationship_tier, validate_persona_profile,
    validate_worldbook_entry,
};
use std::collections::{BTreeMap, BTreeSet};

fn validate_positive_id_str(raw: &str) -> Result<String, Error> {
    if raw.is_empty() || raw.starts_with('0') || !raw.bytes().all(|b| b.is_ascii_digit()) {
        return Err(Error::Invalid);
    }
    let val: u64 = raw.parse().map_err(|_| Error::Invalid)?;
    if val == 0 {
        return Err(Error::Invalid);
    }
    Ok(val.to_string())
}

fn validate_feature_name(feat: &str) -> Result<&str, Error> {
    match feat {
        "chat" | "search" | "divination" | "proactive" => Ok(feat),
        _ => Err(Error::Invalid),
    }
}

pub(super) struct PrivateAllowWrite<'a> {
    pub user_id: &'a str,
    pub feature: &'a str,
    pub enabled: bool,
    pub note: &'a str,
    pub updated_by: &'a str,
}

pub(super) fn upsert_private_allow_in_tx(
    tx: &Transaction,
    route: &Route,
    spec: &PrivateAllowWrite<'_>,
    now: i64,
) -> Result<(), Error> {
    let uid = validate_positive_id_str(spec.user_id)?;
    let feat = validate_feature_name(spec.feature)?;
    if uid == route.self_id {
        return Err(Error::Invalid);
    }
    db(tx.execute(
        "insert into private_allowlist(route_instance,self_id,user_id,feature,enabled,note,updated_at,updated_by)
         values(?1,?2,?3,?4,?5,?6,?7,?8)
         on conflict(route_instance,self_id,user_id,feature) do update set
           enabled=excluded.enabled,
           note=case when excluded.note='' then private_allowlist.note else excluded.note end,
           updated_at=excluded.updated_at,
           updated_by=excluded.updated_by",
        params![
            route.instance,
            route.self_id,
            uid,
            feat,
            i64::from(spec.enabled),
            spec.note,
            now,
            spec.updated_by
        ],
    ))?;
    if feat == "chat" && spec.enabled {
        let actor = route.actor_id(&uid).0;
        let conv = route.conversation_id(&Peer::Private(uid.clone())).0;
        db(tx.execute("insert or ignore into actors(id) values(?1)", [&actor]))?;
        db(tx.execute(
            "insert or ignore into conversations(id,kind) values(?1,'private')",
            [&conv],
        ))?;
        db(tx.execute(
            "insert or ignore into conversation_routes values(?1,'onebot',?2,?3,'private',?4)",
            params![conv, route.instance, route.self_id, uid],
        ))?;
        db(tx.execute(
            "insert or ignore into members values(?1,?2,0,null)",
            params![conv, actor],
        ))?;
        db(tx.execute(
            "update access_requests set status='approved'
             where route_instance=?1 and self_id=?2 and peer_kind='private' and peer_id=?3",
            params![route.instance, route.self_id, uid],
        ))?;
    } else if feat == "chat" && !spec.enabled {
        let conv = route.conversation_id(&Peer::Private(uid.clone())).0;
        db(tx.execute(
            "update conversations set audience_version=audience_version+1 where id=?1",
            [&conv],
        ))?;
    }
    db(tx.execute("update memory_policy_epoch set rev=rev+1 where id=1", []))?;
    decision::append(
        tx,
        json!({
            "admin_access_private": {
                "route": route.namespace(),
                "user_id": uid,
                "feature": feat,
                "enabled": spec.enabled,
                "by": spec.updated_by,
                "at": now,
            }
        }),
    )?;
    Ok(())
}

pub(super) fn remove_private_allow_in_tx(
    tx: &Transaction,
    route: &Route,
    user_id: &str,
    feature: &str,
    updated_by: &str,
    now: i64,
) -> Result<(), Error> {
    let uid = validate_positive_id_str(user_id)?;
    let feat = validate_feature_name(feature)?;
    db(tx.execute(
        "update private_allowlist set enabled=0, updated_at=?1, updated_by=?2
         where route_instance=?3 and self_id=?4 and user_id=?5 and feature=?6",
        params![now, updated_by, route.instance, route.self_id, uid, feat],
    ))?;
    if feat == "chat" {
        let conv = route.conversation_id(&Peer::Private(uid.clone())).0;
        db(tx.execute(
            "update conversations set audience_version=audience_version+1 where id=?1",
            [&conv],
        ))?;
    }
    db(tx.execute("update memory_policy_epoch set rev=rev+1 where id=1", []))?;
    decision::append(
        tx,
        json!({
            "admin_access_private_revoked": {
                "route": route.namespace(),
                "user_id": uid,
                "feature": feat,
                "by": updated_by,
                "at": now,
            }
        }),
    )?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub(super) fn upsert_group_allow_in_tx(
    tx: &Transaction,
    route: &Route,
    group_id: &str,
    enabled: bool,
    require_mention: bool,
    natural_join: bool,
    cooldown_ms: i64,
    note: &str,
    updated_by: &str,
    now: i64,
) -> Result<(), Error> {
    let gid = validate_positive_id_str(group_id)?;
    if cooldown_ms < 0 {
        return Err(Error::Invalid);
    }
    db(tx.execute(
        "insert into group_allowlist(route_instance,self_id,group_id,enabled,require_mention,natural_join,cooldown_ms,note,updated_at,updated_by)
         values(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10)
         on conflict(route_instance,self_id,group_id) do update set
           enabled=excluded.enabled,
           require_mention=excluded.require_mention,
           natural_join=excluded.natural_join,
           cooldown_ms=excluded.cooldown_ms,
           note=case when excluded.note='' then group_allowlist.note else excluded.note end,
           updated_at=excluded.updated_at,
           updated_by=excluded.updated_by",
        params![
            route.instance,
            route.self_id,
            gid,
            i64::from(enabled),
            i64::from(require_mention),
            i64::from(natural_join),
            cooldown_ms,
            note,
            now,
            updated_by
        ],
    ))?;
    let conv = route.conversation_id(&Peer::Group(gid.clone())).0;
    db(tx.execute(
        "insert or ignore into conversations(id,kind) values(?1,'group')",
        [&conv],
    ))?;
    db(tx.execute(
        "insert or ignore into conversation_routes values(?1,'onebot',?2,?3,'group',?4)",
        params![conv, route.instance, route.self_id, gid],
    ))?;
    db(tx.execute(
        "insert into group_policies(conversation,enabled,require_mention,cooldown_ms,last_reply_at)
         values(?1,?2,?3,?4,coalesce((select last_reply_at from group_policies where conversation=?1),null))
         on conflict(conversation) do update set
           enabled=excluded.enabled,
           require_mention=excluded.require_mention,
           cooldown_ms=excluded.cooldown_ms",
        params![
            conv,
            i64::from(enabled),
            i64::from(require_mention),
            cooldown_ms
        ],
    ))?;
    if enabled {
        db(tx.execute(
            "update access_requests set status='approved'
             where route_instance=?1 and self_id=?2 and peer_kind='group' and peer_id=?3",
            params![route.instance, route.self_id, gid],
        ))?;
    } else {
        db(tx.execute(
            "update conversations set audience_version=audience_version+1 where id=?1",
            [&conv],
        ))?;
    }
    db(tx.execute("update memory_policy_epoch set rev=rev+1 where id=1", []))?;
    decision::append(
        tx,
        json!({
            "admin_access_group": {
                "route": route.namespace(),
                "group_id": gid,
                "enabled": enabled,
                "require_mention": require_mention,
                "natural_join": natural_join,
                "cooldown_ms": cooldown_ms,
                "by": updated_by,
                "at": now,
            }
        }),
    )?;
    Ok(())
}

pub(super) fn disable_group_allow_in_tx(
    tx: &Transaction,
    route: &Route,
    group_id: &str,
    updated_by: &str,
    now: i64,
) -> Result<(), Error> {
    let gid = validate_positive_id_str(group_id)?;
    let conv = route.conversation_id(&Peer::Group(gid.clone())).0;
    db(tx.execute(
        "update group_allowlist set enabled=0, updated_at=?1, updated_by=?2
         where route_instance=?3 and self_id=?4 and group_id=?5",
        params![now, updated_by, route.instance, route.self_id, gid],
    ))?;
    db(tx.execute(
        "update group_policies set enabled=0 where conversation=?1",
        [&conv],
    ))?;
    db(tx.execute(
        "update conversations set audience_version=audience_version+1 where id=?1",
        [&conv],
    ))?;
    db(tx.execute("update memory_policy_epoch set rev=rev+1 where id=1", []))?;
    decision::append(
        tx,
        json!({
            "admin_access_group_revoked": {
                "route": route.namespace(),
                "group_id": gid,
                "by": updated_by,
                "at": now,
            }
        }),
    )?;
    Ok(())
}

/// Record a metadata-only unauthorized peer visit (STRICTLY zero message text stored!).
pub(super) fn record_unauthorized_access_request(
    tx: &Transaction,
    route: &Route,
    peer: &Peer,
    sender: &str,
    now: i64,
) -> Result<(), Error> {
    let auto_record: i64 = db(tx
        .query_row(
            "select auto_record_pending from access_policy where id=1",
            [],
            |r| r.get(0),
        )
        .optional())?
    .unwrap_or(1);
    if auto_record == 0 {
        return Ok(());
    }
    let pk = peer.kind_str();
    let pid = peer.id();
    let existing_status: Option<String> = db(tx
        .query_row(
            "select status from access_requests
             where route_instance=?1 and self_id=?2 and peer_kind=?3 and peer_id=?4",
            params![route.instance, route.self_id, pk, pid],
            |r| r.get(0),
        )
        .optional())?;
    if existing_status.as_deref() == Some("ignored") {
        return Ok(());
    }
    db(tx.execute(
        "insert into access_requests(route_instance,self_id,peer_kind,peer_id,last_sender_id,first_seen_at,last_seen_at,hit_count,status)
         values(?1,?2,?3,?4,?5,?6,?6,1,'pending')
         on conflict(route_instance,self_id,peer_kind,peer_id) do update set
           last_sender_id=excluded.last_sender_id,
           last_seen_at=excluded.last_seen_at,
           hit_count=access_requests.hit_count+1,
           status=case when access_requests.status='ignored' then 'ignored' else 'pending' end",
        params![route.instance, route.self_id, pk, pid, sender, now],
    ))?;
    // Enforce cap of 200 rows per route (evict oldest by last_seen_at).
    db(tx.execute(
        "delete from access_requests
         where route_instance=?1 and self_id=?2
           and rowid not in (
               select rowid from access_requests
               where route_instance=?1 and self_id=?2
               order by last_seen_at desc, rowid desc limit 200
           )",
        params![route.instance, route.self_id],
    ))?;
    Ok(())
}

/// Check whether a non-owner actor is currently blocked or in an active cooldown.
pub(super) fn is_actor_safety_silenced_in_tx(
    tx: &Transaction,
    route_instance: &str,
    self_id: &str,
    actor_id: &str,
    now: i64,
) -> Result<bool, Error> {
    let row: Option<(i64, Option<i64>)> = db(tx
        .query_row(
            "select blocked, cooldown_until from actor_safety
             where route_instance=?1 and self_id=?2 and actor_id=?3",
            params![route_instance, self_id, actor_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional())?;
    Ok(match row {
        Some((blocked, until)) => blocked != 0 || until.is_some_and(|u| u > now),
        None => false,
    })
}

/// Record a severe abuse strike for a non-owner actor and escalate cooldown according to spec 7.1:
/// 1st strike -> warning count (no automatic cooldown yet);
/// 2nd strike within 10m -> 30 minutes; 3rd -> 2 hours; >=4th -> 24 hours.
/// Returns `Some(cooldown_until)` when a cooldown is applied.
pub(super) fn record_abuse_strike_in_tx(
    tx: &Transaction,
    route_instance: &str,
    self_id: &str,
    actor_id: &str,
    reason: &str,
    now: i64,
) -> Result<Option<i64>, Error> {
    let existing: Option<(i64, Option<i64>, Option<i64>)> = db(tx
        .query_row(
            "select strike_count, last_strike_at, cooldown_until from actor_safety
             where route_instance=?1 and self_id=?2 and actor_id=?3",
            params![route_instance, self_id, actor_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional())?;
    let (prev_count, prev_at, prev_until) = existing.unwrap_or((0, None, None));
    let within_window = prev_at.is_some_and(|ts| now >= ts && now.saturating_sub(ts) <= 600_000);
    let next_count = if within_window { prev_count + 1 } else { 1 };
    let added_cooldown: Option<i64> = match next_count {
        0 | 1 => None,
        2 => Some(now.saturating_add(30 * 60_000)),
        3 => Some(now.saturating_add(2 * 3_600_000)),
        _ => Some(now.saturating_add(24 * 3_600_000)),
    };
    let final_until = match (prev_until.filter(|&u| u > now), added_cooldown) {
        (Some(a), Some(b)) => Some(a.max(b)),
        (Some(a), None) => Some(a),
        (None, b) => b,
    };
    db(tx.execute(
        "insert into actor_safety(route_instance,self_id,actor_id,blocked,cooldown_until,strike_count,last_strike_at,last_reason,note,updated_at)
         values(?1,?2,?3,0,?4,?5,?6,?7,'',?6)
         on conflict(route_instance,self_id,actor_id) do update set
           cooldown_until=excluded.cooldown_until,
           strike_count=excluded.strike_count,
           last_strike_at=excluded.last_strike_at,
           last_reason=excluded.last_reason,
           updated_at=excluded.updated_at",
        params![
            route_instance,
            self_id,
            actor_id,
            final_until,
            next_count,
            now,
            reason
        ],
    ))?;
    Ok(added_cooldown)
}

/// Apply a short rate-limit cooldown (5 minutes) for an actor spamming `@self`.
pub(super) fn apply_rate_limit_cooldown_in_tx(
    tx: &Transaction,
    route_instance: &str,
    self_id: &str,
    actor_id: &str,
    now: i64,
) -> Result<i64, Error> {
    let until = now.saturating_add(5 * 60_000);
    db(tx.execute(
        "insert into actor_safety(route_instance,self_id,actor_id,blocked,cooldown_until,strike_count,last_strike_at,last_reason,note,updated_at)
         values(?1,?2,?3,0,?4,0,null,'rate_limit','',?5)
         on conflict(route_instance,self_id,actor_id) do update set
           cooldown_until=max(coalesce(actor_safety.cooldown_until,0), excluded.cooldown_until),
           last_reason='rate_limit',
           updated_at=excluded.updated_at",
        params![route_instance, self_id, actor_id, until, now],
    ))?;
    Ok(until)
}

/// Unified post-`WorldLifeState` persona, persistent mood, and `PolicyDecision` projection.
/// Removes legacy `!(7..23).contains(&hour)` hardcoding and computes `persona.mood`,
/// `persona.mood_guidance`, `persona.tone`, `persona.effective_tone`, `persona.tone_range`,
/// `persona.protection_gate`, and `persona.priority_boundary_directive` AFTER `WorldLifeState`
/// enrichment. Returns `None` when no persona profile is persisted (P1-P7 zero regression).
#[allow(clippy::too_many_arguments)]
pub(super) fn build_unified_persona_context_in_tx(
    tx: &Transaction,
    turn_id: Option<&str>,
    person_id: Option<&str>,
    social_state: &SocialState,
    audience_kind: &str,
    adversarial_flags: &[AdversarialKind],
    touch_last_chat: bool,
    now: i64,
) -> Result<Option<(PersonaContext, Vec<String>, PolicyDecision)>, Error> {
    let raw_profile: Option<String> = db(tx
        .query_row(
            "select profile_json from persona_profiles where id=1",
            [],
            |r| r.get(0),
        )
        .optional())?;
    let Some(profile_json) = raw_profile else {
        return Ok(None);
    };
    let profile: PersonaProfile =
        serde_json::from_str(&profile_json).map_err(|_| Error::Invalid)?;

    // Read timezone offset and compute local hour.
    let tz_offset_ms: i64 = db(tx
        .query_row("select tz_offset_ms from world_head where id=1", [], |r| {
            r.get(0)
        })
        .optional())?
    .unwrap_or(silian_world::SHANGHAI_OFFSET_MS);
    let hour = local_hour(now, tz_offset_ms);

    // Determine legacy Presence fallback (no hardcoded 7..23 clock override), recent 15-minute
    // activity transitions, and neutral activity cue.
    let running_activity: Option<(String, i64, String)> = db(tx
        .query_row(
            "select title, step, share from world_activities where phase='running' order by rowid desc limit 1",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional())?;
    let has_running = running_activity.is_some();
    let recent_cutoff = now.saturating_sub(15 * 60_000);
    let recent_interrupted: bool = db(tx.query_row(
        "select exists(select 1 from world_life_events where kind='activity_paused' and occurred_at>=?1 and occurred_at<=?2)",
        params![recent_cutoff, now],
        |r| r.get(0),
    ))?;
    let recent_completed: bool = db(tx.query_row(
        "select exists(select 1 from world_life_events where kind='activity_completed' and occurred_at>=?1 and occurred_at<=?2)",
        params![recent_cutoff, now],
        |r| r.get(0),
    ))?;
    let presence = if has_running {
        Presence::Focused
    } else {
        Presence::Idle
    };

    let current_activity: Option<String> = if let Some((title, step, share)) = running_activity {
        if audience_kind == "private" || share == "public" {
            let trimmed = title.trim();
            if !trimmed.is_empty() {
                Some(format!("正在处理「{trimmed}」（已推进到第 {step} 步）"))
            } else {
                None
            }
        } else {
            Some("手头有正在处理的私事".into())
        }
    } else if recent_interrupted {
        let paused: Option<(String, String)> = db(tx
            .query_row(
                "select title, share from world_activities where phase='paused' order by rowid desc limit 1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional())?;
        paused.and_then(|(title, share)| {
            if audience_kind == "private" || share == "public" {
                let t = title.trim();
                (!t.is_empty()).then(|| format!("刚把手头的「{t}」暂时放下"))
            } else {
                Some("刚把手头的私事暂时放下".into())
            }
        })
    } else if recent_completed {
        let done: Option<(String, String)> = db(tx
            .query_row(
                "select title, share from world_activities where phase='completed' order by rowid desc limit 1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional())?;
        done.and_then(|(title, share)| {
            if audience_kind == "private" || share == "public" {
                let t = title.trim();
                (!t.is_empty()).then(|| format!("刚把「{t}」收尾"))
            } else {
                Some("刚忙完手头一件事".into())
            }
        })
    } else {
        None
    };

    // Load up to 8 enabled static worldbook entries.
    let mut wb_stmt = db(tx.prepare(
        "select payload from world_materials
         where kind='worldbook' and state='active'
         order by rowid asc limit 32",
    ))?;
    let wb_rows: Vec<String> = db(db(wb_stmt.query_map([], |r| r.get(0)))?.collect())?;
    let mut worldbook_snippets = Vec::new();
    for raw in wb_rows {
        if worldbook_snippets.len() >= 8 {
            break;
        }
        if let Ok(entry) = serde_json::from_str::<WorldbookEntry>(&raw)
            && entry.enabled
        {
            worldbook_snippets.push(entry.content);
        }
    }

    let mut guard_snippets = Vec::new();
    if !profile.continuity.is_empty() {
        guard_snippets.push(profile.continuity.clone());
    }
    if !profile.silicon_nature.is_empty() {
        guard_snippets.push(profile.silicon_nature.clone());
    }
    guard_snippets.extend(profile.core_traits.iter().cloned());
    guard_snippets.extend(profile.speech_rules.iter().cloned());
    guard_snippets.extend(profile.origin_memories.iter().cloned());
    guard_snippets.extend(profile.negative_canon.iter().cloned());
    guard_snippets.extend(profile.daily_texture.iter().cloned());
    guard_snippets.extend(profile.voice_cues.iter().cloned());

    let mut ctx = project_dynamic_style(
        &profile,
        social_state,
        presence,
        recent_interrupted,
        recent_completed,
        hour,
        audience_kind,
        adversarial_flags,
        worldbook_snippets,
    );
    ctx.local_time_label = Some(format_local_time_label(now, tz_offset_ms));
    ctx.current_activity = current_activity;

    // 1. Enrich from real WorldLifeState FIRST (before mood & policy projection!).
    let wl_state = super::world_life::enrich_persona_context_from_world_life_inner_in_tx(
        tx,
        turn_id,
        touch_last_chat,
        now,
        &mut ctx,
    )?;
    if ctx.calendar_kind_label.is_none() && now >= silian_world::MIN_CALENDAR_TS_MS {
        let (wl_cfg, _, _) = super::world_life::load_world_life_config_in_tx(tx)?;
        let calendar = silian_world::classify_calendar_day(
            now,
            tz_offset_ms,
            &wl_cfg.external_anchor.holiday_dates,
            &wl_cfg.external_anchor.workday_override_dates,
        );
        ctx.calendar_kind_label = Some(calendar.label_zh().to_owned());
    }

    // 2. Compute persistent global mood decayed toward real physiological equilibrium.
    let phys = match wl_state.as_ref() {
        Some(st) => MoodPhysiologyInput::from_world_life(st, recent_interrupted, recent_completed),
        None => MoodPhysiologyInput::neutral(ctx.presence, recent_interrupted, recent_completed),
    };
    let persisted_mood = super::mood_protection::load_or_init_persistent_mood_in_tx(tx, now)?;
    let eq = physiology_equilibrium(&phys);
    let decayed_mood = decay_mood(&persisted_mood, &eq, now);

    // 3. Evaluate independent protection gate & unified PolicyDecision.
    let protection_gate = match person_id {
        Some(pid) => super::mood_protection::load_protection_gate_in_tx(tx, pid, now)?,
        None => ProtectionGateLevel::None,
    };
    let tier = relationship_tier(social_state);
    let policy = evaluate_policy_decision(tier, audience_kind, &decayed_mood, protection_gate);

    // 4. Project mood & natural guidance from real post-WorldLife physiology + decayed mood + policy.
    let (mood, mood_guidance) =
        project_mood_and_guidance(&decayed_mood, Some(&phys), social_state, &policy, &profile);
    ctx.mood = mood;
    ctx.mood_guidance = mood_guidance;
    ctx.tone = policy.effective_tone.as_str().to_owned();
    ctx.effective_tone = Some(policy.effective_tone);
    ctx.tone_range = Some(ToneRange {
        floor: policy.tone_floor,
        ceiling: policy.tone_ceiling,
    });
    ctx.protection_gate = Some(policy.protection_gate);
    ctx.priority_boundary_directive = policy.priority_boundary_directive.clone();

    // 5. Load active Living Self state for L4 injection (zero impact on L1–L3 static prefix).
    let (living_self, living_self_updated_at_ms) =
        super::living_self::load_active_living_self_with_ts_in_tx(tx)?;
    ctx.living_self_context =
        silian_world::render_living_self_l4_at(&living_self, now, living_self_updated_at_ms);

    Ok(Some((ctx, guard_snippets, policy)))
}

impl Store {
    /// Resolve the active OneBot route (or local fallback if none configured).
    pub fn primary_onebot_route(&self) -> Option<Route> {
        if let Ok(routes) = self.onebot_routes.lock()
            && let Some(r) = routes.keys().next()
        {
            return Some(r.clone());
        }
        let c = self.db.lock().ok()?;
        c.query_row(
            "select instance, self_id from channel_routes order by (state='ready') desc, rowid desc limit 1",
            [],
            |r| {
                Ok(Route {
                    instance: r.get(0)?,
                    self_id: r.get(1)?,
                })
            },
        )
        .optional()
        .ok()
        .flatten()
    }

    /// Synchronize in-memory `onebot_routes` hot mirror from authoritative SQLite tables.
    pub fn sync_onebot_route_mirror(&self, route: &Route) -> Result<(), Error> {
        let (private_chat_enabled, owners, private_peers, enabled_groups, group_overrides) = {
            let c = self.db.lock().map_err(|_| Error::Unavailable)?;
            let priv_en: i64 = db(c
                .query_row(
                    "select private_chat_enabled from access_policy where id=1",
                    [],
                    |r| r.get(0),
                )
                .optional())?
            .unwrap_or(1);
            let prefix = format!("{}:user:", route.namespace());
            let mut o_stmt = db(c.prepare("select actor from owner_actors"))?;
            let owner_actors: Vec<String> = db(db(o_stmt.query_map([], |r| r.get(0)))?.collect())?;
            let mut owners = BTreeSet::new();
            for a in owner_actors {
                if let Some(uid) = a.strip_prefix(&prefix) {
                    owners.insert(uid.to_owned());
                }
            }
            let mut p_stmt = db(c.prepare(
                "select user_id from private_allowlist
                 where route_instance=?1 and self_id=?2 and feature='chat' and enabled=1",
            ))?;
            let peers: BTreeSet<String> = db(db(
                p_stmt.query_map(params![route.instance, route.self_id], |r| r.get(0))
            )?
            .collect())?;
            let mut g_stmt = db(c.prepare(
                "select group_id, enabled, require_mention, natural_join, cooldown_ms
                 from group_allowlist
                 where route_instance=?1 and self_id=?2",
            ))?;
            let group_rows: Vec<(String, i64, i64, i64, i64)> = db(db(g_stmt
                .query_map(params![route.instance, route.self_id], |r| {
                    Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
                }))?
            .collect())?;
            let mut enabled_groups = BTreeSet::new();
            let mut overrides = BTreeMap::new();
            for (gid, en, req_m, nat_j, cd) in group_rows {
                if en != 0 {
                    enabled_groups.insert(gid.clone());
                }
                overrides.insert(gid, (req_m != 0, nat_j != 0, cd));
            }
            (priv_en != 0, owners, peers, enabled_groups, overrides)
        };

        if let Ok(mut routes) = self.onebot_routes.lock() {
            let entry = routes.entry(route.clone()).or_default();
            entry.private_chat_enabled = private_chat_enabled;
            entry.owner_ids = owners;
            entry.private_peers = private_peers;
            entry.enabled_groups = enabled_groups;
            entry.group_overrides = group_overrides;
        }
        self.invalidate_cache();
        Ok(())
    }

    /// Idempotently seed persona profile + static worldbook from configured TOML files.
    pub fn sync_persona_from_files(
        &self,
        profile: &PersonaProfile,
        source_digest: &str,
        worldbook: &[WorldbookEntry],
        now: i64,
    ) -> Result<(), Error> {
        validate_persona_profile(profile)?;
        for entry in worldbook {
            validate_worldbook_entry(entry)?;
        }
        let profile_json = serde_json::to_string(profile).map_err(|_| Error::Invalid)?;
        self.write(|tx| {
            let existing: Option<(String, String)> = db(tx
                .query_row(
                    "select source_digest, updated_by from persona_profiles where id=1",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional())?;
            let should_write_profile = match existing {
                None => true,
                Some((dig, by)) => !(by == "admin" && dig == source_digest),
            };
            if should_write_profile {
                db(tx.execute(
                    "insert into persona_profiles(id,persona_id,display_name,profile_json,source_digest,updated_at,updated_by)
                     values(1,?1,?2,?3,?4,?5,'file')
                     on conflict(id) do update set
                       persona_id=excluded.persona_id,
                       display_name=excluded.display_name,
                       profile_json=excluded.profile_json,
                       source_digest=excluded.source_digest,
                       updated_at=excluded.updated_at,
                       updated_by='file'",
                    params![
                        profile.persona_id,
                        profile.display_name,
                        profile_json,
                        source_digest,
                        now
                    ],
                ))?;
                db(tx.execute(
                    "update world_head set persona_id=?1, display_name=?2, origin_version=?3, world_kind=?4, world_rev=world_rev+1 where id=1",
                    params![
                        profile.persona_id,
                        profile.display_name,
                        i64::from(profile.origin_version),
                        profile.world_kind,
                    ],
                ))?;
                db(tx.execute(
                    "insert into world_materials(instance,kind,id,rev,scope,state,payload,digest,imported_at)
                     values('persona','origin',?1,1,'global','active',?2,?3,?4)
                     on conflict(instance,kind,id) do update set
                       rev=world_materials.rev+1,
                       state='active',
                       payload=excluded.payload,
                       digest=excluded.digest,
                       imported_at=excluded.imported_at",
                    params![profile.persona_id, profile_json, source_digest, now],
                ))?;
            }
            let mut file_wb_ids: BTreeSet<&str> = BTreeSet::new();
            for entry in worldbook {
                file_wb_ids.insert(entry.id.as_str());
                let payload = serde_json::to_string(entry).map_err(|_| Error::Invalid)?;
                let dig = silian_memory::sha256_hex(payload.as_bytes());
                let existing_wb: Option<(String, String, String)> = db(tx
                    .query_row(
                        "select state, payload, digest from world_materials
                         where instance='persona' and kind='worldbook' and id=?1",
                        params![entry.id],
                        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                    )
                    .optional())?;
                match existing_wb {
                    None => {
                        db(tx.execute(
                            "insert into world_materials(instance,kind,id,rev,scope,state,payload,digest,imported_at)
                             values('persona','worldbook',?1,1,'global','active',?2,?3,?4)",
                            params![entry.id, payload, dig, now],
                        ))?;
                    }
                    Some((cur_state, cur_payload, cur_digest)) => {
                        let is_admin_owned = serde_json::from_str::<WorldbookEntry>(&cur_payload)
                            .is_ok_and(|e| e.source == "admin");
                        if !is_admin_owned && (cur_digest != dig || cur_state != "active") {
                            db(tx.execute(
                                "update world_materials
                                 set rev=rev+1, state='active', payload=?1, digest=?2, imported_at=?3
                                 where instance='persona' and kind='worldbook' and id=?4",
                                params![payload, dig, now, entry.id],
                            ))?;
                        }
                    }
                }
            }
            if should_write_profile && !worldbook.is_empty() {
                let mut active_wb_stmt = db(tx.prepare(
                    "select id, payload from world_materials
                     where instance='persona' and kind='worldbook' and state='active'",
                ))?;
                let active_rows: Vec<(String, String)> =
                    db(db(active_wb_stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?))))?.collect())?;
                drop(active_wb_stmt);
                for (id, raw_payload) in active_rows {
                    if !file_wb_ids.contains(id.as_str())
                        && serde_json::from_str::<WorldbookEntry>(&raw_payload)
                            .is_ok_and(|e| e.source == "canon_origin")
                    {
                        db(tx.execute(
                            "update world_materials
                             set rev=rev+1, state='retracted', imported_at=?1
                             where instance='persona' and kind='worldbook' and id=?2",
                            params![now, id],
                        ))?;
                    }
                }
            }
            Ok(())
        })?;
        self.invalidate_cache();
        Ok(())
    }

    // ---------- Admin WebUI Read & Write Methods ----------

    pub fn admin_overview_data(&self) -> Result<Value, Error> {
        type RouteOverviewRow = (String, String, i64, String, Option<i64>, Option<i64>);
        let c = self.db.lock().map_err(|_| Error::Unavailable)?;
        let head: Option<(String, String, i64, String, i64)> = db(c
            .query_row(
                "select persona_id, display_name, origin_version, timezone, world_rev from world_head where id=1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
            )
            .optional())?;
        let route_row: Option<RouteOverviewRow> = db(c
            .query_row(
                "select instance, self_id, active_generation, state, connected_at, last_seen_at
                 from channel_routes order by (state='ready') desc, rowid desc limit 1",
                [],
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
        let active_memories: i64 = db(c.query_row(
            "select count(*) from memory_sources where state='active'",
            [],
            |r| r.get(0),
        ))?;
        let vector_count: i64 =
            db(c.query_row("select count(*) from memory_vectors", [], |r| r.get(0)))?;
        let pending_requests: i64 = db(c.query_row(
            "select count(*) from access_requests where status='pending'",
            [],
            |r| r.get(0),
        ))?;
        let active_safety: i64 = db(c.query_row(
            "select count(*) from actor_safety where blocked=1 or cooldown_until is not null",
            [],
            |r| r.get(0),
        ))?;
        let total_turns: i64 = db(c.query_row("select count(*) from turns", [], |r| r.get(0)))?;
        let total_deliveries: i64 =
            db(c.query_row("select count(*) from delivery", [], |r| r.get(0)))?;
        let pending_deliveries: i64 = db(c.query_row(
            "select count(*) from delivery where state in ('pending','claimed','sending','unknown')",
            [],
            |r| r.get(0),
        ))?;
        let social_count: i64 =
            db(c.query_row("select count(*) from social_states", [], |r| r.get(0)))?;

        Ok(json!({
            "persona": head.map(|(pid, name, ver, tz, wrev)| json!({
                "persona_id": pid,
                "display_name": name,
                "origin_version": ver,
                "timezone": tz,
                "world_rev": wrev,
            })),
            "channel_route": route_row.map(|(inst, sid, gen_id, state, conn_at, seen_at)| json!({
                "instance": inst,
                "self_id": sid,
                "generation": gen_id,
                "state": state,
                "connected_at": conn_at,
                "last_seen_at": seen_at,
            })),
            "counts": {
                "active_memories": active_memories,
                "memory_vectors": vector_count,
                "pending_access_requests": pending_requests,
                "actor_safety_entries": active_safety,
                "total_turns": total_turns,
                "total_deliveries": total_deliveries,
                "pending_deliveries": pending_deliveries,
                "social_states": social_count,
            }
        }))
    }

    pub fn admin_list_audits(&self, query: &AdminAuditQuery) -> Result<Value, Error> {
        let c = self.db.lock().map_err(|_| Error::Unavailable)?;
        let limit = i64::try_from(query.limit.unwrap_or(100).clamp(1, 500)).unwrap_or(100);
        let mut stmt = db(c.prepare(
            "select a.call_id,a.turn,a.attempt,a.role,a.provider_id,a.model,a.started_at,a.finished_at,
                    a.outcome_kind,a.request_id,a.http_status,a.prompt_tokens,a.completion_tokens,a.total_tokens,
                    a.dropped_rounds,a.summarized_rounds,a.estimated_input_tokens,a.draft_id,a.has_reason,
                    rr.reason
             from call_audits a
             left join review_reasons rr on rr.call_id = a.call_id
             where (?1 is null or a.role=?1)
               and (?2 is null or a.turn=?2)
             order by a.started_at desc, a.rowid desc limit ?3",
        ))?;
        let items: Vec<Value> = db(db(stmt.query_map(
            params![query.role.as_deref(), query.turn.as_deref(), limit],
            |r| {
                let started: i64 = r.get(6)?;
                let finished: i64 = r.get(7)?;
                Ok(json!({
                    "call_id": r.get::<_, String>(0)?,
                    "turn": r.get::<_, String>(1)?,
                    "attempt": r.get::<_, i64>(2)?,
                    "role": r.get::<_, String>(3)?,
                    "provider_id": r.get::<_, String>(4)?,
                    "model": r.get::<_, String>(5)?,
                    "started_at": started,
                    "finished_at": finished,
                    "latency_ms": finished.saturating_sub(started),
                    "outcome_kind": r.get::<_, String>(8)?,
                    "request_id": r.get::<_, Option<String>>(9)?,
                    "http_status": r.get::<_, Option<i64>>(10)?,
                    "prompt_tokens": r.get::<_, Option<i64>>(11)?,
                    "completion_tokens": r.get::<_, Option<i64>>(12)?,
                    "total_tokens": r.get::<_, Option<i64>>(13)?,
                    "dropped_rounds": r.get::<_, i64>(14)?,
                    "summarized_rounds": r.get::<_, i64>(15)?,
                    "estimated_input_tokens": r.get::<_, i64>(16)?,
                    "draft_id": r.get::<_, Option<String>>(17)?,
                    "has_reason": r.get::<_, i64>(18)? != 0,
                    "review_reason": r.get::<_, Option<String>>(19)?,
                }))
            },
        ))?
        .collect())?;
        Ok(json!({ "audits": items }))
    }

    pub fn admin_list_anomalies(&self, limit: usize) -> Result<Value, Error> {
        let c = self.db.lock().map_err(|_| Error::Unavailable)?;
        let lim = i64::try_from(limit.clamp(1, 500)).unwrap_or(100);
        let mut stmt = db(c.prepare(
            "select id,route_instance,self_id,generation,kind,detail,at_ms
             from channel_anomalies order by at_ms desc, id desc limit ?1",
        ))?;
        let anomalies: Vec<Value> = db(db(stmt.query_map([lim], |r| {
            Ok(json!({
                "id": r.get::<_, i64>(0)?,
                "route_instance": r.get::<_, String>(1)?,
                "self_id": r.get::<_, String>(2)?,
                "generation": r.get::<_, i64>(3)?,
                "kind": r.get::<_, String>(4)?,
                "detail": r.get::<_, String>(5)?,
                "at_ms": r.get::<_, i64>(6)?,
            }))
        }))?
        .collect())?;
        let mut g_stmt = db(c.prepare(
            "select id,route_instance,self_id,generation,kind,last_ready_at,detected_at,reconnected_at,coverage,detail
             from connection_gaps order by detected_at desc, id desc limit ?1",
        ))?;
        let gaps: Vec<Value> = db(db(g_stmt.query_map([lim.min(100)], |r| {
            Ok(json!({
                "id": r.get::<_, i64>(0)?,
                "route_instance": r.get::<_, String>(1)?,
                "self_id": r.get::<_, String>(2)?,
                "generation": r.get::<_, i64>(3)?,
                "kind": r.get::<_, String>(4)?,
                "last_ready_at": r.get::<_, Option<i64>>(5)?,
                "detected_at": r.get::<_, i64>(6)?,
                "reconnected_at": r.get::<_, Option<i64>>(7)?,
                "coverage": r.get::<_, String>(8)?,
                "detail": r.get::<_, String>(9)?,
            }))
        }))?
        .collect())?;
        Ok(json!({ "anomalies": anomalies, "connection_gaps": gaps }))
    }

    pub fn admin_list_deliveries(&self, state: Option<&str>, limit: usize) -> Result<Value, Error> {
        let c = self.db.lock().map_err(|_| Error::Unavailable)?;
        let lim = i64::try_from(limit.clamp(1, 500)).unwrap_or(100);
        let mut stmt = db(c.prepare(
            "select d.action, d.message, d.state, d.receipt,
                    dr.channel_kind, dr.route_instance, dr.peer_kind, dr.peer_id, dr.last_echo, dr.error_detail,
                    e.conversation, e.occurred_at,
                    (select count(*) from delivery_parts dp where dp.action=d.action) as part_total,
                    (select count(*) from delivery_parts dp where dp.action=d.action and dp.state='confirmed') as part_confirmed,
                    (select count(*) from delivery_parts dp where dp.action=d.action and dp.state='pending') as part_pending,
                    (select count(*) from delivery_parts dp where dp.action=d.action and dp.state in ('claimed','sending')) as part_sending,
                    (select count(*) from delivery_parts dp where dp.action=d.action and dp.state='failed') as part_failed,
                    (select count(*) from delivery_parts dp where dp.action=d.action and dp.state='unknown') as part_unknown,
                    (select count(*) from delivery_parts dp where dp.action=d.action and dp.state='suppressed') as part_suppressed
             from delivery d
             left join delivery_routes dr on dr.action=d.action
             left join events e on e.message_id=d.message
             where (?1 is null or d.state=?1)
             order by d.rowid desc limit ?2",
        ))?;
        let items: Vec<Value> = db(db(stmt.query_map(params![state, lim], |r| {
            let p_total: i64 = r.get(12)?;
            let parts_summary = if p_total > 0 {
                json!({
                    "total": p_total,
                    "confirmed": r.get::<_, i64>(13)?,
                    "pending": r.get::<_, i64>(14)?,
                    "sending": r.get::<_, i64>(15)?,
                    "failed": r.get::<_, i64>(16)?,
                    "unknown": r.get::<_, i64>(17)?,
                    "suppressed": r.get::<_, i64>(18)?,
                })
            } else {
                Value::Null
            };
            Ok(json!({
                "action": r.get::<_, String>(0)?,
                "message": r.get::<_, String>(1)?,
                "state": r.get::<_, String>(2)?,
                "receipt": r.get::<_, Option<String>>(3)?,
                "channel_kind": r.get::<_, Option<String>>(4)?,
                "route_instance": r.get::<_, Option<String>>(5)?,
                "peer_kind": r.get::<_, Option<String>>(6)?,
                "peer_id": r.get::<_, Option<String>>(7)?,
                "last_echo": r.get::<_, Option<String>>(8)?,
                "error_detail": r.get::<_, Option<String>>(9)?,
                "conversation": r.get::<_, Option<String>>(10)?,
                "occurred_at": r.get::<_, Option<i64>>(11)?,
                "parts_summary": parts_summary,
            }))
        }))?
        .collect())?;
        Ok(json!({ "deliveries": items }))
    }

    pub fn admin_access_snapshot(&self, now: i64) -> Result<Value, Error> {
        let route = self.primary_onebot_route();
        let sync_snap = self.list_group_sync_snapshot();
        let c = self.db.lock().map_err(|_| Error::Unavailable)?;
        let policy_row: Option<(i64, i64, i64, String)> = db(c
            .query_row(
                "select private_chat_enabled, auto_record_pending, updated_at, updated_by
                 from access_policy where id=1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .optional())?;
        let policy = match policy_row {
            Some((p_en, auto_rec, upd_at, upd_by)) => json!({
                "private_chat_enabled": p_en != 0,
                "auto_record_pending": auto_rec != 0,
                "updated_at": upd_at,
                "updated_by": upd_by,
            }),
            None => json!({
                "private_chat_enabled": true,
                "auto_record_pending": true,
                "updated_at": 0,
                "updated_by": "default",
            }),
        };
        let mut o_stmt = db(c.prepare("select actor from owner_actors order by actor"))?;
        let owners: Vec<String> = db(db(o_stmt.query_map([], |r| r.get(0)))?.collect())?;
        let mut p_stmt = db(c.prepare(
            "select route_instance, self_id, user_id, feature, enabled, note, updated_at, updated_by
             from private_allowlist order by user_id, feature",
        ))?;
        let private_allowlist: Vec<Value> = db(db(p_stmt.query_map([], |r| {
            Ok(json!({
                "route_instance": r.get::<_, String>(0)?,
                "self_id": r.get::<_, String>(1)?,
                "user_id": r.get::<_, String>(2)?,
                "feature": r.get::<_, String>(3)?,
                "enabled": r.get::<_, i64>(4)? != 0,
                "note": r.get::<_, String>(5)?,
                "updated_at": r.get::<_, i64>(6)?,
                "updated_by": r.get::<_, String>(7)?,
            }))
        }))?
        .collect())?;
        let mut g_stmt = db(c.prepare(
            "select route_instance, self_id, group_id, enabled, require_mention, natural_join, cooldown_ms, note, updated_at, updated_by
             from group_allowlist order by group_id",
        ))?;
        type GroupAllowRow = (
            String,
            String,
            String,
            i64,
            i64,
            i64,
            i64,
            String,
            i64,
            String,
        );
        let mut group_allowlist: Vec<Value> = Vec::new();
        let group_rows: Vec<GroupAllowRow> = db(db(g_stmt.query_map([], |r| {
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
            ))
        }))?
        .collect())?;
        for (ri, sid, gid, en, req_m, nat_j, cd, note, upd_at, upd_by) in group_rows {
            let conv = Route {
                instance: ri.clone(),
                self_id: sid.clone(),
            }
            .conversation_id(&Peer::Group(gid.clone()))
            .0;
            let member_count: i64 = db(c.query_row(
                "select count(distinct actor) from members where conversation=?1 and since<=?2 and (until is null or until>?2)",
                params![conv, now],
                |r| r.get(0),
            ))?;
            let synced = sync_snap.get(&conv).is_some_and(|(_, ok)| *ok);
            group_allowlist.push(json!({
                "route_instance": ri,
                "self_id": sid,
                "group_id": gid,
                "conversation": conv,
                "enabled": en != 0,
                "require_mention": req_m != 0,
                "natural_join": nat_j != 0,
                "cooldown_ms": cd,
                "note": note,
                "member_count": member_count,
                "member_sync_ok": synced,
                "updated_at": upd_at,
                "updated_by": upd_by,
            }));
        }
        let mut r_stmt = db(c.prepare(
            "select route_instance, self_id, peer_kind, peer_id, last_sender_id, first_seen_at, last_seen_at, hit_count, status
             from access_requests order by (status='pending') desc, last_seen_at desc limit 200",
        ))?;
        let requests: Vec<Value> = db(db(r_stmt.query_map([], |r| {
            Ok(json!({
                "route_instance": r.get::<_, String>(0)?,
                "self_id": r.get::<_, String>(1)?,
                "peer_kind": r.get::<_, String>(2)?,
                "peer_id": r.get::<_, String>(3)?,
                "last_sender_id": r.get::<_, String>(4)?,
                "first_seen_at": r.get::<_, i64>(5)?,
                "last_seen_at": r.get::<_, i64>(6)?,
                "hit_count": r.get::<_, i64>(7)?,
                "status": r.get::<_, String>(8)?,
            }))
        }))?
        .collect())?;
        Ok(json!({
            "route": route,
            "policy": policy,
            "owners": owners,
            "private_allowlist": private_allowlist,
            "group_allowlist": group_allowlist,
            "access_requests": requests,
        }))
    }

    pub fn admin_patch_access_policy(
        &self,
        patch: &AccessPolicyPatch,
        now: i64,
    ) -> Result<Value, Error> {
        let route = self.primary_onebot_route();
        self.write(|tx| {
            let (cur_priv, cur_auto): (i64, i64) = db(tx
                .query_row(
                    "select private_chat_enabled, auto_record_pending from access_policy where id=1",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional())?
            .unwrap_or((1, 1));
            let next_priv = patch
                .private_chat_enabled
                .map(i64::from)
                .unwrap_or(cur_priv);
            let next_auto = patch
                .auto_record_pending
                .map(i64::from)
                .unwrap_or(cur_auto);
            db(tx.execute(
                "insert into access_policy(id,private_chat_enabled,auto_record_pending,updated_at,updated_by)
                 values(1,?1,?2,?3,'admin')
                 on conflict(id) do update set
                   private_chat_enabled=excluded.private_chat_enabled,
                   auto_record_pending=excluded.auto_record_pending,
                   updated_at=excluded.updated_at,
                   updated_by='admin'",
                params![next_priv, next_auto, now],
            ))?;
            db(tx.execute("update memory_policy_epoch set rev=rev+1 where id=1", []))?;
            decision::append(
                tx,
                json!({"admin_access_policy": {"private_chat_enabled": next_priv != 0, "auto_record_pending": next_auto != 0, "at": now}}),
            )?;
            Ok(())
        })?;
        if let Some(r) = route {
            self.sync_onebot_route_mirror(&r)?;
        }
        self.admin_access_snapshot(now)
    }

    pub fn admin_add_owner(&self, user_id: &str, now: i64) -> Result<Value, Error> {
        let route = self.primary_onebot_route().ok_or(Error::Unavailable)?;
        let uid = validate_positive_id_str(user_id)?;
        if uid == route.self_id {
            return Err(Error::Invalid);
        }
        let actor = route.actor_id(&uid).0;
        self.write(|tx| {
            db(tx.execute("insert or ignore into actors(id) values(?1)", [&actor]))?;
            db(tx.execute(
                "insert or ignore into owner_actors(actor) values(?1)",
                [&actor],
            ))?;
            // Ensure private conversation exists for owner.
            upsert_private_allow_in_tx(
                tx,
                &route,
                &PrivateAllowWrite {
                    user_id: &uid,
                    feature: "chat",
                    enabled: true,
                    note: "owner",
                    updated_by: "admin",
                },
                now,
            )?;
            Ok(())
        })?;
        self.sync_onebot_route_mirror(&route)?;
        self.admin_access_snapshot(now)
    }

    pub fn admin_remove_owner(&self, user_id: &str, now: i64) -> Result<Value, Error> {
        let route = self.primary_onebot_route().ok_or(Error::Unavailable)?;
        let actor = if user_id.contains(":user:") {
            user_id.to_owned()
        } else {
            let uid = validate_positive_id_str(user_id)?;
            route.actor_id(&uid).0
        };
        self.write(|tx| {
            db(tx.execute("delete from owner_actors where actor=?1", [&actor]))?;
            db(tx.execute("update memory_policy_epoch set rev=rev+1 where id=1", []))?;
            decision::append(tx, json!({"admin_owner_removed": actor, "at": now}))?;
            Ok(())
        })?;
        self.sync_onebot_route_mirror(&route)?;
        self.admin_access_snapshot(now)
    }

    pub fn admin_upsert_private_allow(
        &self,
        req: &PrivateAllowUpsert,
        now: i64,
    ) -> Result<Value, Error> {
        let route = self.primary_onebot_route().ok_or(Error::Unavailable)?;
        self.write(|tx| {
            upsert_private_allow_in_tx(
                tx,
                &route,
                &PrivateAllowWrite {
                    user_id: &req.user_id,
                    feature: &req.feature,
                    enabled: req.enabled,
                    note: &req.note,
                    updated_by: "admin",
                },
                now,
            )
        })?;
        self.sync_onebot_route_mirror(&route)?;
        self.admin_access_snapshot(now)
    }

    pub fn admin_remove_private_allow(
        &self,
        user_id: &str,
        feature: &str,
        now: i64,
    ) -> Result<Value, Error> {
        let route = self.primary_onebot_route().ok_or(Error::Unavailable)?;
        self.write(|tx| remove_private_allow_in_tx(tx, &route, user_id, feature, "admin", now))?;
        self.sync_onebot_route_mirror(&route)?;
        self.admin_access_snapshot(now)
    }

    pub fn admin_upsert_group_allow(
        &self,
        req: &GroupAllowUpsert,
        now: i64,
    ) -> Result<(Value, Option<String>), Error> {
        let route = self.primary_onebot_route().ok_or(Error::Unavailable)?;
        let gid = validate_positive_id_str(&req.group_id)?;
        self.write(|tx| {
            upsert_group_allow_in_tx(
                tx,
                &route,
                &gid,
                req.enabled,
                req.require_mention,
                req.natural_join,
                req.cooldown_ms,
                &req.note,
                "admin",
                now,
            )
        })?;
        if !req.enabled {
            let conv = route.conversation_id(&Peer::Group(gid.clone())).0;
            if let Ok(mut map) = self.group_sync.lock() {
                map.remove(&conv);
            }
        }
        self.sync_onebot_route_mirror(&route)?;
        let snap = self.admin_access_snapshot(now)?;
        Ok((snap, req.enabled.then_some(gid)))
    }

    pub fn admin_patch_group_allow(
        &self,
        group_id: &str,
        patch: &GroupAllowPatch,
        now: i64,
    ) -> Result<(Value, Option<String>), Error> {
        let route = self.primary_onebot_route().ok_or(Error::Unavailable)?;
        let gid = validate_positive_id_str(group_id)?;
        let mut became_enabled = false;
        self.write(|tx| {
            let cur: Option<(i64, i64, i64, i64, String)> = db(tx
                .query_row(
                    "select enabled, require_mention, natural_join, cooldown_ms, note
                     from group_allowlist
                     where route_instance=?1 and self_id=?2 and group_id=?3",
                    params![route.instance, route.self_id, gid],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
                )
                .optional())?;
            let (cur_en, cur_rm, cur_nj, cur_cd, cur_note) = cur.ok_or(Error::Missing)?;
            let next_en = patch.enabled.unwrap_or(cur_en != 0);
            let next_rm = patch.require_mention.unwrap_or(cur_rm != 0);
            let next_nj = patch.natural_join.unwrap_or(cur_nj != 0);
            let next_cd = patch.cooldown_ms.unwrap_or(cur_cd);
            let next_note = patch.note.as_deref().unwrap_or(&cur_note);
            became_enabled = next_en && cur_en == 0;
            upsert_group_allow_in_tx(
                tx, &route, &gid, next_en, next_rm, next_nj, next_cd, next_note, "admin", now,
            )
        })?;
        if patch.enabled == Some(false) {
            let conv = route.conversation_id(&Peer::Group(gid.clone())).0;
            if let Ok(mut map) = self.group_sync.lock() {
                map.remove(&conv);
            }
        }
        self.sync_onebot_route_mirror(&route)?;
        let snap = self.admin_access_snapshot(now)?;
        Ok((snap, became_enabled.then_some(gid)))
    }

    pub fn admin_remove_group_allow(&self, group_id: &str, now: i64) -> Result<Value, Error> {
        let route = self.primary_onebot_route().ok_or(Error::Unavailable)?;
        let gid = validate_positive_id_str(group_id)?;
        self.write(|tx| disable_group_allow_in_tx(tx, &route, &gid, "admin", now))?;
        let conv = route.conversation_id(&Peer::Group(gid)).0;
        if let Ok(mut map) = self.group_sync.lock() {
            map.remove(&conv);
        }
        self.sync_onebot_route_mirror(&route)?;
        self.admin_access_snapshot(now)
    }

    pub fn admin_approve_access_request(
        &self,
        peer_kind: &str,
        peer_id: &str,
        now: i64,
    ) -> Result<(Value, Option<String>), Error> {
        let route = self.primary_onebot_route().ok_or(Error::Unavailable)?;
        let pid = validate_positive_id_str(peer_id)?;
        let mut refresh_gid = None;
        self.write(|tx| {
            match peer_kind {
                "private" => {
                    upsert_private_allow_in_tx(
                        tx,
                        &route,
                        &PrivateAllowWrite {
                            user_id: &pid,
                            feature: "chat",
                            enabled: true,
                            note: "approved",
                            updated_by: "admin",
                        },
                        now,
                    )?;
                }
                "group" => {
                    let existing: Option<(i64, i64, i64)> = db(tx
                        .query_row(
                            "select require_mention, natural_join, cooldown_ms
                             from group_allowlist
                             where route_instance=?1 and self_id=?2 and group_id=?3",
                            params![route.instance, route.self_id, pid],
                            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                        )
                        .optional())?;
                    let (req_m, nat_j, cd_ms) = match existing {
                        Some((rm, nj, cd)) => (rm != 0, nj != 0, cd),
                        None => (false, true, 0),
                    };
                    upsert_group_allow_in_tx(
                        tx, &route, &pid, true, req_m, nat_j, cd_ms, "approved", "admin", now,
                    )?;
                    refresh_gid = Some(pid.clone());
                }
                _ => return Err(Error::Invalid),
            }
            Ok(())
        })?;
        self.sync_onebot_route_mirror(&route)?;
        Ok((self.admin_access_snapshot(now)?, refresh_gid))
    }

    pub fn admin_ignore_access_request(
        &self,
        peer_kind: &str,
        peer_id: &str,
        now: i64,
    ) -> Result<Value, Error> {
        let route = self.primary_onebot_route().ok_or(Error::Unavailable)?;
        if !matches!(peer_kind, "private" | "group") {
            return Err(Error::Invalid);
        }
        self.write(|tx| {
            db(tx.execute(
                "update access_requests set status='ignored'
                 where route_instance=?1 and self_id=?2 and peer_kind=?3 and peer_id=?4",
                params![route.instance, route.self_id, peer_kind, peer_id],
            ))?;
            Ok(())
        })?;
        self.admin_access_snapshot(now)
    }

    pub fn admin_list_safety_actors(&self, now: i64) -> Result<Value, Error> {
        let c = self.db.lock().map_err(|_| Error::Unavailable)?;
        let mut stmt = db(c.prepare(
            "select route_instance, self_id, actor_id, blocked, cooldown_until, strike_count, last_strike_at, last_reason, note, updated_at
             from actor_safety order by blocked desc, coalesce(cooldown_until,0) desc, updated_at desc limit 200",
        ))?;
        let actors: Vec<Value> = db(db(stmt.query_map([], |r| {
            let until: Option<i64> = r.get(4)?;
            let blocked = r.get::<_, i64>(3)? != 0;
            let active_cooldown = until.is_some_and(|u| u > now);
            Ok(json!({
                "route_instance": r.get::<_, String>(0)?,
                "self_id": r.get::<_, String>(1)?,
                "actor_id": r.get::<_, String>(2)?,
                "blocked": blocked,
                "cooldown_until": until,
                "active_cooldown": active_cooldown,
                "strike_count": r.get::<_, i64>(5)?,
                "last_strike_at": r.get::<_, Option<i64>>(6)?,
                "last_reason": r.get::<_, String>(7)?,
                "note": r.get::<_, String>(8)?,
                "updated_at": r.get::<_, i64>(9)?,
            }))
        }))?
        .collect())?;
        let mut a_stmt = db(c.prepare(
            "select id, route_instance, self_id, kind, detail, at_ms
             from channel_anomalies
             where kind in ('impersonation_attempt','prompt_extraction_attempt','severe_abuse','actor_rate_limited','code_leak_guard_block','code_safety_guard_block')
             order by at_ms desc, id desc limit 100",
        ))?;
        let security_events: Vec<Value> = db(db(a_stmt.query_map([], |r| {
            Ok(json!({
                "id": r.get::<_, i64>(0)?,
                "route_instance": r.get::<_, String>(1)?,
                "self_id": r.get::<_, String>(2)?,
                "kind": r.get::<_, String>(3)?,
                "detail": r.get::<_, String>(4)?,
                "at_ms": r.get::<_, i64>(5)?,
            }))
        }))?
        .collect())?;
        Ok(json!({ "actors": actors, "security_events": security_events }))
    }

    pub fn admin_block_safety_actor(
        &self,
        req: &ActorSafetyBlockReq,
        now: i64,
    ) -> Result<Value, Error> {
        let route = self.primary_onebot_route().unwrap_or_else(Route::local);
        let actor_id = if req.actor_id.contains(":user:") || route.is_local() {
            req.actor_id.trim().to_owned()
        } else {
            let uid = validate_positive_id_str(req.actor_id.trim())?;
            route.actor_id(&uid).0
        };
        if actor_id.is_empty() {
            return Err(Error::Invalid);
        }
        let cooldown_until = req
            .cooldown_minutes
            .filter(|&m| m > 0)
            .map(|m| now.saturating_add(m.saturating_mul(60_000)));
        self.write(|tx| {
            db(tx.execute(
                "insert into actor_safety(route_instance,self_id,actor_id,blocked,cooldown_until,strike_count,last_strike_at,last_reason,note,updated_at)
                 values(?1,?2,?3,?4,?5,0,null,'admin_action',?6,?7)
                 on conflict(route_instance,self_id,actor_id) do update set
                   blocked=excluded.blocked,
                   cooldown_until=coalesce(excluded.cooldown_until, actor_safety.cooldown_until),
                   last_reason='admin_action',
                   note=excluded.note,
                   updated_at=excluded.updated_at",
                params![
                    route.instance,
                    route.self_id,
                    actor_id,
                    i64::from(req.blocked),
                    cooldown_until,
                    req.note,
                    now
                ],
            ))?;
            decision::append(
                tx,
                json!({"admin_actor_safety_block": {"actor_id": actor_id, "blocked": req.blocked, "at": now}}),
            )?;
            Ok(())
        })?;
        self.admin_list_safety_actors(now)
    }

    pub fn admin_clear_safety_actor(&self, actor_id: &str, now: i64) -> Result<Value, Error> {
        let route = self.primary_onebot_route().unwrap_or_else(Route::local);
        let full_actor = if actor_id.contains(":user:") || route.is_local() {
            actor_id.to_owned()
        } else {
            route.actor_id(actor_id).0
        };
        self.write(|tx| {
            db(tx.execute(
                "update actor_safety set blocked=0, cooldown_until=null, strike_count=0, last_reason='admin_cleared', updated_at=?1
                 where (actor_id=?2 or actor_id=?3)",
                params![now, actor_id, full_actor],
            ))?;
            let resolved_pid = super::world::resolve_person_id_in_tx(tx, &full_actor)?;
            let fallback_pid = format!("person:{full_actor}");
            db(tx.execute(
                "update social_protection_gates
                 set gate_level='none', strike_points=0, reason='admin_cleared', source='admin', updated_at_ms=?1
                 where person_id in (?2, ?3, ?4)",
                params![now, resolved_pid, fallback_pid, actor_id],
            ))?;
            decision::append(
                tx,
                json!({"admin_actor_safety_cleared": {"actor_id": full_actor, "at": now}}),
            )?;
            Ok(())
        })?;
        self.admin_list_safety_actors(now)
    }

    pub fn admin_get_persona(&self) -> Result<Value, Error> {
        let c = self.db.lock().map_err(|_| Error::Unavailable)?;
        let row: Option<(String, String, i64, String)> = db(c
            .query_row(
                "select profile_json, source_digest, updated_at, updated_by from persona_profiles where id=1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .optional())?;
        if let Some((raw, digest, updated_at, updated_by)) = row {
            let profile: Value = serde_json::from_str(&raw).unwrap_or(Value::Null);
            Ok(json!({
                "configured": true,
                "profile": profile,
                "source_digest": digest,
                "updated_at": updated_at,
                "updated_by": updated_by,
            }))
        } else {
            let head: Option<(String, String)> = db(c
                .query_row(
                    "select persona_id, display_name from world_head where id=1",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional())?;
            Ok(json!({
                "configured": false,
                "profile": head.map(|(pid, name)| json!({
                    "persona_id": pid,
                    "display_name": name,
                    "origin_version": 2,
                    "world_kind": "silicon_if",
                    "aliases": [name],
                })),
            }))
        }
    }

    pub fn admin_update_persona(&self, payload: &Value, now: i64) -> Result<Value, Error> {
        let profile: PersonaProfile =
            serde_json::from_value(payload.clone()).map_err(|_| Error::Invalid)?;
        validate_persona_profile(&profile)?;
        let raw = serde_json::to_string(&profile).map_err(|_| Error::Invalid)?;
        let dig = silian_memory::sha256_hex(raw.as_bytes());
        self.write(|tx| {
            let existing_digest: String = db(tx
                .query_row(
                    "select source_digest from persona_profiles where id=1",
                    [],
                    |r| r.get(0),
                )
                .optional())?
            .unwrap_or(dig);
            db(tx.execute(
                "insert into persona_profiles(id,persona_id,display_name,profile_json,source_digest,updated_at,updated_by)
                 values(1,?1,?2,?3,?4,?5,'admin')
                 on conflict(id) do update set
                   persona_id=excluded.persona_id,
                   display_name=excluded.display_name,
                   profile_json=excluded.profile_json,
                   updated_at=excluded.updated_at,
                   updated_by='admin'",
                params![
                    profile.persona_id,
                    profile.display_name,
                    raw,
                    existing_digest,
                    now
                ],
            ))?;
            db(tx.execute(
                "update world_head set persona_id=?1, display_name=?2, origin_version=?3, world_kind=?4, world_rev=world_rev+1 where id=1",
                params![
                    profile.persona_id,
                    profile.display_name,
                    i64::from(profile.origin_version),
                    profile.world_kind,
                ],
            ))?;
            decision::append(
                tx,
                json!({"admin_persona_updated": {"persona_id": profile.persona_id, "at": now}}),
            )?;
            Ok(())
        })?;
        self.admin_get_persona()
    }

    pub fn admin_preview_persona(&self, payload: &Value, now: i64) -> Result<Value, Error> {
        let familiarity = payload
            .get("familiarity")
            .and_then(Value::as_i64)
            .unwrap_or(1000) as i32;
        let trust = payload.get("trust").and_then(Value::as_i64).unwrap_or(3000) as i32;
        let warmth = payload
            .get("warmth")
            .and_then(Value::as_i64)
            .unwrap_or(3000) as i32;
        let tension = payload.get("tension").and_then(Value::as_i64).unwrap_or(0) as i32;
        let caution_habit = payload
            .get("caution_habit")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let audience_kind = payload
            .get("audience_kind")
            .and_then(Value::as_str)
            .unwrap_or("private");
        let explicit_hour = payload
            .get("local_hour")
            .and_then(Value::as_u64)
            .map(|h| (h % 24) as u8);
        let presence = match payload.get("presence").and_then(Value::as_str) {
            Some("sleeping") => Presence::Sleeping,
            Some("focused") => Presence::Focused,
            Some("interruptible") => Presence::Interruptible,
            _ => Presence::Idle,
        };
        let recent_interrupted = payload
            .get("recent_interrupted")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let recent_completed = payload
            .get("recent_completed")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let flags: Vec<AdversarialKind> = payload
            .get("adversarial_flags")
            .and_then(|v| serde_json::from_value(v.clone()).ok())
            .unwrap_or_default();

        let mut c = self.db.lock().map_err(|_| Error::Unavailable)?;
        let tx = db(c.transaction())?;
        let tz_offset_ms: i64 = db(tx
            .query_row("select tz_offset_ms from world_head where id=1", [], |r| {
                r.get(0)
            })
            .optional())?
        .unwrap_or(silian_world::SHANGHAI_OFFSET_MS);
        let hour = explicit_hour.unwrap_or_else(|| local_hour(now, tz_offset_ms));
        let raw_opt: Option<String> = db(tx
            .query_row(
                "select profile_json from persona_profiles where id=1",
                [],
                |r| r.get(0),
            )
            .optional())?;
        let profile = match raw_opt {
            Some(raw) => {
                serde_json::from_str::<PersonaProfile>(&raw).map_err(|_| Error::Invalid)?
            }
            None => PersonaProfile {
                persona_id: "default".into(),
                display_name: "Silian".into(),
                aliases: vec!["Silian".into()],
                origin_version: 2,
                world_kind: "silicon_if".into(),
                worldline: String::new(),
                continuity: String::new(),
                silicon_nature: String::new(),
                core_traits: Vec::new(),
                speech_rules: Vec::new(),
                expression: None,
                mood_styles: Default::default(),
                relationship_styles: Default::default(),
                boundary_styles: Default::default(),
                origin_memories: Vec::new(),
                negative_canon: Vec::new(),
                daily_texture: Vec::new(),
                voice_cues: Vec::new(),
            },
        };
        let social = SocialState {
            familiarity,
            trust,
            warmth,
            tension,
            caution_habit,
        };
        let mut ctx = project_dynamic_style(
            &profile,
            &social,
            presence,
            recent_interrupted,
            recent_completed,
            hour,
            audience_kind,
            &flags,
            Vec::new(),
        );
        // Enrich from real WorldLifeState (read-only) before mood & policy projection.
        let wl_state = super::world_life::enrich_persona_context_from_world_life_inner_in_tx(
            &tx, None, false, now, &mut ctx,
        )?;
        if ctx.calendar_kind_label.is_none() && now >= silian_world::MIN_CALENDAR_TS_MS {
            let (wl_cfg, _, _) = super::world_life::load_world_life_config_in_tx(&tx)?;
            let calendar = silian_world::classify_calendar_day(
                now,
                tz_offset_ms,
                &wl_cfg.external_anchor.holiday_dates,
                &wl_cfg.external_anchor.workday_override_dates,
            );
            ctx.calendar_kind_label = Some(calendar.label_zh().to_owned());
        }
        if payload.get("presence").and_then(Value::as_str).is_some() {
            ctx.presence = presence;
        }
        let phys = match wl_state.as_ref() {
            Some(st) => {
                let mut p =
                    MoodPhysiologyInput::from_world_life(st, recent_interrupted, recent_completed);
                if payload.get("presence").and_then(Value::as_str).is_some() {
                    p.presence = presence;
                }
                p
            }
            None => {
                MoodPhysiologyInput::neutral(ctx.presence, recent_interrupted, recent_completed)
            }
        };
        let stored_mood: Option<PersistentMoodState> = db(tx
            .query_row(
                "select valence_bp, arousal_bp, stress_carry_bp, last_event_tag, updated_at_ms
                 from persona_mood_state where id=1",
                [],
                |r| {
                    Ok(PersistentMoodState {
                        valence_bp: r.get(0)?,
                        arousal_bp: r.get(1)?,
                        stress_carry_bp: r.get(2)?,
                        last_event_tag: r.get(3)?,
                        updated_at_ms: r.get(4)?,
                    })
                },
            )
            .optional())?;
        let base_mood = stored_mood.unwrap_or(PersistentMoodState {
            updated_at_ms: now,
            ..Default::default()
        });
        let eq = physiology_equilibrium(&phys);
        let mut decayed_mood = decay_mood(&base_mood, &eq, now);
        if let Some(v) = payload.get("valence_bp").and_then(Value::as_i64) {
            decayed_mood.valence_bp = (v as i32).clamp(-10_000, 10_000);
        }
        if let Some(a) = payload.get("arousal_bp").and_then(Value::as_i64) {
            decayed_mood.arousal_bp = (a as i32).clamp(0, 10_000);
        }
        if let Some(sc) = payload.get("stress_carry_bp").and_then(Value::as_i64) {
            decayed_mood.stress_carry_bp = (sc as i32).clamp(0, 10_000);
        }
        let protection_gate = payload
            .get("protection_gate")
            .and_then(Value::as_str)
            .and_then(ProtectionGateLevel::parse)
            .unwrap_or(ProtectionGateLevel::None);
        let tier = relationship_tier(&social);
        let policy = evaluate_policy_decision(tier, audience_kind, &decayed_mood, protection_gate);
        let (mood, mood_guidance) =
            project_mood_and_guidance(&decayed_mood, Some(&phys), &social, &policy, &profile);
        ctx.mood = mood;
        ctx.mood_guidance = mood_guidance;
        ctx.tone = policy.effective_tone.as_str().to_owned();
        ctx.effective_tone = Some(policy.effective_tone);
        ctx.tone_range = Some(ToneRange {
            floor: policy.tone_floor,
            ceiling: policy.tone_ceiling,
        });
        ctx.protection_gate = Some(policy.protection_gate);
        ctx.priority_boundary_directive = policy.priority_boundary_directive;

        let preview_ms = i64::from(hour) * 3_600_000 - tz_offset_ms;
        ctx.local_time_label = Some(format_local_time_label(preview_ms, tz_offset_ms));
        serde_json::to_value(ctx).map_err(|_| Error::Invalid)
    }

    pub fn admin_list_worldbook(&self) -> Result<Value, Error> {
        let c = self.db.lock().map_err(|_| Error::Unavailable)?;
        let mut stmt = db(c.prepare(
            "select instance, id, rev, state, payload, imported_at from world_materials
             where kind='worldbook' order by rowid asc",
        ))?;
        let entries: Vec<Value> = db(db(stmt.query_map([], |r| {
            let payload: String = r.get(4)?;
            let parsed: Value = serde_json::from_str(&payload).unwrap_or(Value::Null);
            Ok(json!({
                "instance": r.get::<_, String>(0)?,
                "id": r.get::<_, String>(1)?,
                "rev": r.get::<_, i64>(2)?,
                "state": r.get::<_, String>(3)?,
                "entry": parsed,
                "imported_at": r.get::<_, i64>(5)?,
            }))
        }))?
        .collect())?;
        Ok(json!({ "entries": entries }))
    }

    pub fn admin_upsert_worldbook(&self, payload: &Value, now: i64) -> Result<Value, Error> {
        let entry: WorldbookEntry =
            serde_json::from_value(payload.clone()).map_err(|_| Error::Invalid)?;
        validate_worldbook_entry(&entry)?;
        let raw = serde_json::to_string(&entry).map_err(|_| Error::Invalid)?;
        let dig = silian_memory::sha256_hex(raw.as_bytes());
        self.write(|tx| {
            db(tx.execute(
                "insert into world_materials(instance,kind,id,rev,scope,state,payload,digest,imported_at)
                 values('persona','worldbook',?1,1,'global','active',?2,?3,?4)
                 on conflict(instance,kind,id) do update set
                   rev=world_materials.rev+1,
                   state='active',
                   payload=excluded.payload,
                   digest=excluded.digest,
                   imported_at=excluded.imported_at",
                params![entry.id, raw, dig, now],
            ))?;
            decision::append(
                tx,
                json!({"admin_worldbook_upserted": {"id": entry.id, "enabled": entry.enabled, "at": now}}),
            )?;
            Ok(())
        })?;
        self.admin_list_worldbook()
    }

    pub fn admin_patch_worldbook(
        &self,
        id: &str,
        payload: &Value,
        now: i64,
    ) -> Result<Value, Error> {
        self.write(|tx| {
            let cur_raw: Option<(String, String)> = db(tx
                .query_row(
                    "select instance, payload from world_materials where kind='worldbook' and id=?1 limit 1",
                    [id],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional())?;
            let Some((inst, raw)) = cur_raw else {
                return Err(Error::Missing);
            };
            let mut entry: WorldbookEntry =
                serde_json::from_str(&raw).map_err(|_| Error::Invalid)?;
            if let Some(en) = payload.get("enabled").and_then(Value::as_bool) {
                entry.enabled = en;
            }
            if let Some(content) = payload.get("content").and_then(Value::as_str) {
                entry.content = content.to_owned();
            }
            if let Some(kind) = payload.get("kind").and_then(Value::as_str) {
                entry.kind = kind.to_owned();
            }
            validate_worldbook_entry(&entry)?;
            let next_raw = serde_json::to_string(&entry).map_err(|_| Error::Invalid)?;
            let dig = silian_memory::sha256_hex(next_raw.as_bytes());
            db(tx.execute(
                "update world_materials set rev=rev+1, payload=?1, digest=?2, imported_at=?3
                 where instance=?4 and kind='worldbook' and id=?5",
                params![next_raw, dig, now, inst, id],
            ))?;
            Ok(())
        })?;
        self.admin_list_worldbook()
    }

    pub fn admin_memory_sources(&self, query: &AdminMemoryQuery) -> Result<Value, Error> {
        let c = self.db.lock().map_err(|_| Error::Unavailable)?;
        let limit = i64::try_from(query.limit.unwrap_or(50).clamp(1, 200)).unwrap_or(50);
        let offset = i64::try_from(query.offset.unwrap_or(0)).unwrap_or(0);
        let q_like = query
            .q
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| format!("%{s}%"));
        let pinned_i = query.pinned.map(i64::from);
        let mut stmt = db(c.prepare(
            "select s.instance, s.kind, s.id, s.rev, s.scope, s.room, s.speaker, s.person, s.known_at, s.state, s.text,
                    exists(select 1 from memory_vectors v where v.instance=s.instance and v.kind=s.kind and v.id=s.id and v.rev=s.rev),
                    coalesce(mm.atom_type, 'unknown'),
                    coalesce(mm.importance_bp, 5000),
                    coalesce(mm.status, case when s.state='active' then 'active' else s.state end),
                    coalesce(mm.pinned, 0),
                    coalesce(mm.reinforcement_count, 0),
                    coalesce(mm.last_accessed_at, s.known_at)
             from memory_sources s
             left join memory_meta mm on mm.instance=s.instance and mm.kind=s.kind and mm.id=s.id
             where (?1 is null or s.text like ?1 or s.id like ?1)
               and (?2 is null or s.scope=?2)
               and (?3 is null or s.state=?3)
               and (?4 is null or s.room=?4)
               and (?5 is null or s.kind=?5)
               and (?6 is null or coalesce(mm.status, case when s.state='active' then 'active' else s.state end)=?6)
               and (?7 is null or coalesce(mm.atom_type, 'unknown')=?7)
               and (?8 is null or coalesce(mm.pinned, 0)=?8)
             order by s.known_at desc, s.rowid desc
             limit ?9 offset ?10",
        ))?;
        let items: Vec<Value> = db(db(stmt.query_map(
            params![
                q_like.as_deref(),
                query.scope.as_deref().filter(|s| !s.is_empty()),
                query.state.as_deref().filter(|s| !s.is_empty()),
                query.room.as_deref().filter(|s| !s.is_empty()),
                query.kind.as_deref().filter(|s| !s.is_empty()),
                query.status.as_deref().filter(|s| !s.is_empty()),
                query.atom_type.as_deref().filter(|s| !s.is_empty()),
                pinned_i,
                limit,
                offset
            ],
            |r| {
                Ok(json!({
                    "instance": r.get::<_, String>(0)?,
                    "kind": r.get::<_, String>(1)?,
                    "id": r.get::<_, String>(2)?,
                    "rev": r.get::<_, i64>(3)?,
                    "scope": r.get::<_, String>(4)?,
                    "room": r.get::<_, String>(5)?,
                    "speaker": r.get::<_, Option<String>>(6)?,
                    "person": r.get::<_, Option<String>>(7)?,
                    "known_at": r.get::<_, i64>(8)?,
                    "state": r.get::<_, String>(9)?,
                    "text": r.get::<_, Option<String>>(10)?,
                    "has_vector": r.get::<_, i64>(11)? != 0,
                    "atom_type": r.get::<_, String>(12)?,
                    "importance_bp": r.get::<_, i64>(13)?,
                    "status": r.get::<_, String>(14)?,
                    "pinned": r.get::<_, i64>(15)? != 0,
                    "reinforcement_count": r.get::<_, i64>(16)?,
                    "last_accessed_at": r.get::<_, i64>(17)?,
                }))
            },
        ))?
        .collect())?;
        Ok(json!({ "sources": items, "limit": limit, "offset": offset }))
    }

    pub fn admin_memory_summaries(&self, room: Option<&str>, limit: usize) -> Result<Value, Error> {
        let c = self.db.lock().map_err(|_| Error::Unavailable)?;
        let lim = i64::try_from(limit.clamp(1, 200)).unwrap_or(50);
        let mut stmt = db(c.prepare(
            "select m.id, m.room, m.first_seq, m.last_seq, m.text,
                    (select count(*) from memory_leaves l where l.summary=m.id)
             from memory_summaries m
             where (?1 is null or m.room=?1)
             order by m.rowid desc limit ?2",
        ))?;
        let items: Vec<Value> = db(db(stmt.query_map(
            params![room.filter(|s| !s.is_empty()), lim],
            |r| {
                Ok(json!({
                    "id": r.get::<_, String>(0)?,
                    "room": r.get::<_, String>(1)?,
                    "first_seq": r.get::<_, Option<i64>>(2)?,
                    "last_seq": r.get::<_, Option<i64>>(3)?,
                    "text": r.get::<_, String>(4)?,
                    "leaf_count": r.get::<_, i64>(5)?,
                }))
            },
        ))?
        .collect())?;
        Ok(json!({ "summaries": items }))
    }

    pub fn admin_memory_relations(&self, q: Option<&str>, limit: usize) -> Result<Value, Error> {
        let c = self.db.lock().map_err(|_| Error::Unavailable)?;
        let lim = i64::try_from(limit.clamp(1, 200)).unwrap_or(100);
        let q_like = q
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| format!("%{s}%"));
        let mut stmt = db(c.prepare(
            "select instance, kind, id, rev, subject, predicate, object, asserted_by, attribution
             from memory_relations
             where (?1 is null or subject like ?1 or predicate like ?1 or object like ?1 or asserted_by like ?1)
             order by rowid desc limit ?2",
        ))?;
        let items: Vec<Value> = db(db(stmt.query_map(params![q_like.as_deref(), lim], |r| {
            Ok(json!({
                "instance": r.get::<_, String>(0)?,
                "kind": r.get::<_, String>(1)?,
                "id": r.get::<_, String>(2)?,
                "rev": r.get::<_, i64>(3)?,
                "subject": r.get::<_, String>(4)?,
                "predicate": r.get::<_, String>(5)?,
                "object": r.get::<_, String>(6)?,
                "asserted_by": r.get::<_, String>(7)?,
                "attribution": r.get::<_, String>(8)?,
            }))
        }))?
        .collect())?;
        Ok(json!({ "relations": items }))
    }

    pub fn admin_memory_stats(&self) -> Result<Value, Error> {
        self.memory_status_report()
    }

    /// Admin-initiated safe memory forget reusing the exact watermark, revision, vector, and quote invalidation path.
    pub fn admin_memory_forget(
        &self,
        req: &AdminMemoryForgetReq,
        now: i64,
    ) -> Result<Value, Error> {
        let res = self.write(|tx| {
            let meta: Option<(i64, String, Option<String>)> = db(tx
                .query_row(
                    "select rev, room, person from memory_sources
                     where instance=?1 and kind=?2 and id=?3 and state='active'",
                    params![req.instance, req.kind, req.id],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .optional())?;
            let Some((cur_rev, room, person)) = meta else {
                return Err(Error::Missing);
            };
            let next_rev = cur_rev + 1;
            db(tx.execute(
                "update memory_sources set rev=?1, state='deleted', text=null
                 where instance=?2 and kind=?3 and id=?4",
                params![next_rev, req.instance, req.kind, req.id],
            ))?;
            super::memory_infra::cleanup_forgotten_source_derived_in_tx(
                tx,
                &req.instance,
                &req.kind,
                &req.id,
            )?;
            db(tx.execute(
                "update memory_revisions set text=null where instance=?1 and kind=?2 and id=?3",
                params![req.instance, req.kind, req.id],
            ))?;
            db(tx.execute(
                "insert or replace into memory_revisions values(?1,?2,?3,?4,null,null,?5)",
                params![req.instance, req.kind, req.id, next_rev, now],
            ))?;
            if req.kind == "message" {
                db(tx.execute(
                    "update platform_messages set segments_json=null where message_id=?1",
                    [&req.id],
                ))?;
                db(tx.execute(
                    "update message_replies set status='unexpandable', target_message_id=null where target_message_id=?1",
                    [&req.id],
                ))?;
            }
            super::vision::cascade_delete_media_for_source_in_tx(
                tx,
                &req.instance,
                &req.kind,
                &req.id,
                now,
            )?;
            db(tx.execute(
                "update review_reasons set reason=null where conversation=?1",
                [&room],
            ))?;
            let mut wm: i64 = db(tx.query_row(
                "insert into memory_delete_watermarks values(?1,1)
                 on conflict(domain) do update set watermark=watermark+1 returning watermark",
                [format!("room:{room}")],
                |r| r.get(0),
            ))?;
            if let Some(p) = person {
                let p_wm: i64 = db(tx.query_row(
                    "insert into memory_delete_watermarks values(?1,1)
                     on conflict(domain) do update set watermark=watermark+1 returning watermark",
                    [p],
                    |r| r.get(0),
                ))?;
                wm = wm.max(p_wm);
            }
            let op_id = format!("admin-forget:{}", uid());
            let op_digest = silian_memory::sha256_hex(format!("admin_forget:{}:{}:{}", req.instance, req.kind, req.id).as_bytes());
            db(tx.execute(
                "insert into memory_operations values(?1,null,'forget',?2,?3,?4,?5)",
                params![op_id, req.id, next_rev, op_digest, wm],
            ))?;
            db(tx.execute("update revisions set basis=basis+1 where id=1", []))?;
            Ok(json!({"ok": true, "rev": next_rev, "watermark": wm}))
        })?;
        self.invalidate_cache();
        Ok(res)
    }

    pub fn admin_memory_correct(
        &self,
        req: &AdminMemoryCorrectReq,
        now: i64,
    ) -> Result<Value, Error> {
        if req.text.trim().is_empty() {
            return Err(Error::Invalid);
        }
        let res = self.write(|tx| {
            let cur_rev: Option<i64> = db(tx
                .query_row(
                    "select rev from memory_sources
                     where instance=?1 and kind=?2 and id=?3 and state='active'",
                    params![req.instance, req.kind, req.id],
                    |r| r.get(0),
                )
                .optional())?;
            let Some(rev) = cur_rev else {
                return Err(Error::Missing);
            };
            let next_rev = rev + 1;
            db(tx.execute(
                "update memory_sources set rev=?1, text=?2
                 where instance=?3 and kind=?4 and id=?5",
                params![next_rev, req.text, req.instance, req.kind, req.id],
            ))?;
            db(tx.execute(
                "delete from memory_vectors where instance=?1 and kind=?2 and id=?3",
                params![req.instance, req.kind, req.id],
            ))?;
            super::memory_infra::sync_memory_fts_in_tx(
                tx,
                &req.instance,
                &req.kind,
                &req.id,
                &req.text,
            )?;
            super::memory_infra::downgrade_disclosure_if_sensitive_in_tx(
                tx,
                &req.instance,
                &req.kind,
                &req.id,
                &req.text,
                now,
            )?;
            db(tx.execute(
                "insert or replace into memory_revisions values(?1,?2,?3,?4,?5,null,?6)",
                params![req.instance, req.kind, req.id, next_rev, req.text, now],
            ))?;
            let op_id = format!("admin-correct:{}", uid());
            let op_digest = silian_memory::sha256_hex(
                format!("admin_correct:{}:{}:{}", req.instance, req.kind, req.id).as_bytes(),
            );
            db(tx.execute(
                "insert into memory_operations values(?1,null,'correct',?2,?3,?4,0)",
                params![op_id, req.id, next_rev, op_digest],
            ))?;
            db(tx.execute("update revisions set basis=basis+1 where id=1", []))?;
            Ok(json!({"ok": true, "rev": next_rev}))
        })?;
        self.invalidate_cache();
        Ok(res)
    }

    pub fn admin_social_states(&self) -> Result<Value, Error> {
        let c = self.db.lock().map_err(|_| Error::Unavailable)?;
        let mut b_stmt = db(c.prepare("select actor, person from memory_bindings order by actor"))?;
        let mut actors_by_person: std::collections::BTreeMap<String, Vec<String>> =
            std::collections::BTreeMap::new();
        for pair in
            db(b_stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))))?
        {
            let (actor, person) = db(pair)?;
            actors_by_person.entry(person).or_default().push(actor);
        }
        drop(b_stmt);

        let mut stmt = db(c.prepare(
            "select gs.person_id, gs.familiarity, gs.trust, gs.warmth, gs.tension, gs.caution_habit,
                    gs.revision, gs.last_observation_at, gs.private_interactions, gs.group_interactions,
                    gs.last_audience, gs.last_group_scope,
                    exists(select 1 from global_social_baselines gb where gb.person_id=gs.person_id)
             from global_social_states gs
             order by gs.person_id",
        ))?;
        let states: Vec<Value> = db(db(stmt.query_map([], |r| {
            let pid: String = r.get(0)?;
            let s = SocialState {
                familiarity: r.get(1)?,
                trust: r.get(2)?,
                warmth: r.get(3)?,
                tension: r.get(4)?,
                caution_habit: r.get::<_, i64>(5)? != 0,
            };
            let priv_proj = silian_world::project_tone("private", &s);
            let group_proj = silian_world::project_tone("group", &s);
            let tier = silian_world::relationship_tier(&s);
            let mut actors = actors_by_person.get(&pid).cloned().unwrap_or_default();
            if actors.is_empty()
                && let Some(raw_actor) = pid.strip_prefix("person:")
            {
                actors.push(raw_actor.to_owned());
            }
            Ok(json!({
                "person_id": pid,
                "actors": actors,
                "audience": "global",
                "group_scope": "",
                "familiarity": s.familiarity,
                "trust": s.trust,
                "warmth": s.warmth,
                "tension": s.tension,
                "caution_habit": s.caution_habit,
                "relationship_tier": tier.as_str(),
                "tone": priv_proj.tone,
                "private_tone": priv_proj.tone,
                "group_tone": group_proj.tone,
                "priority_score": priv_proj.priority_score,
                "private_interactions": r.get::<_, i64>(8)?,
                "group_interactions": r.get::<_, i64>(9)?,
                "last_audience": r.get::<_, Option<String>>(10)?,
                "last_group_scope": r.get::<_, Option<String>>(11)?,
                "revision": r.get::<_, i64>(6)?,
                "last_observation_at": r.get::<_, Option<i64>>(7)?,
                "has_baseline": r.get::<_, i64>(12)? != 0,
            }))
        }))?
        .collect())?;
        Ok(json!({ "states": states }))
    }

    pub fn admin_social_bindings(&self) -> Result<Value, Error> {
        let c = self.db.lock().map_err(|_| Error::Unavailable)?;
        let mut stmt = db(c.prepare("select actor, person from memory_bindings order by actor"))?;
        let bindings: Vec<Value> = db(db(stmt.query_map([], |r| {
            Ok(json!({
                "actor": r.get::<_, String>(0)?,
                "person": r.get::<_, String>(1)?,
            }))
        }))?
        .collect())?;
        Ok(json!({ "bindings": bindings }))
    }

    pub fn admin_upsert_social_binding(
        &self,
        req: &SocialBindingUpsert,
        now: i64,
    ) -> Result<Value, Error> {
        let actor = req.actor.trim();
        let person = req.person.trim();
        if actor.is_empty() || person.is_empty() {
            return Err(Error::Invalid);
        }
        self.write(|tx| {
            let prev_person: Option<String> = db(tx
                .query_row(
                    "select person from memory_bindings where actor=?1",
                    [actor],
                    |r| r.get(0),
                )
                .optional())?;
            db(tx.execute("insert or ignore into actors(id) values(?1)", [actor]))?;
            db(tx.execute(
                "insert into memory_bindings(actor,person) values(?1,?2)
                 on conflict(actor) do update set person=excluded.person",
                params![actor, person],
            ))?;
            db(tx.execute("update memory_policy_epoch set rev=rev+1 where id=1", []))?;
            let _ = super::world::recompute_global_social_state(tx, person, now)?;
            if let Some(old_p) = prev_person
                && old_p != person
            {
                let _ = super::world::recompute_global_social_state(tx, &old_p, now)?;
            }
            decision::append(
                tx,
                json!({"admin_binding_upserted": {"actor": actor, "person": person, "at": now}}),
            )?;
            Ok(())
        })?;
        self.invalidate_cache();
        self.admin_social_bindings()
    }

    pub fn admin_delete_social_binding(&self, actor: &str, now: i64) -> Result<Value, Error> {
        self.write(|tx| {
            let prev_person: Option<String> = db(tx
                .query_row(
                    "select person from memory_bindings where actor=?1",
                    [actor],
                    |r| r.get(0),
                )
                .optional())?;
            db(tx.execute("delete from memory_bindings where actor=?1", [actor]))?;
            db(tx.execute("update memory_policy_epoch set rev=rev+1 where id=1", []))?;
            if let Some(old_p) = prev_person {
                let _ = super::world::recompute_global_social_state(tx, &old_p, now)?;
            }
            let default_pid = format!("person:{actor}");
            let has_default_data: bool = db(tx.query_row(
                "select exists(select 1 from global_social_baselines where person_id=?1)
                     or exists(select 1 from social_observations where person_id=?1)",
                [&default_pid],
                |r| r.get(0),
            ))?;
            if has_default_data {
                let _ = super::world::recompute_global_social_state(tx, &default_pid, now)?;
            }
            decision::append(
                tx,
                json!({"admin_binding_deleted": {"actor": actor, "at": now}}),
            )?;
            Ok(())
        })?;
        self.invalidate_cache();
        self.admin_social_bindings()
    }

    pub fn admin_upsert_social_baseline(
        &self,
        req: &SocialBaselineUpsert,
        now: i64,
    ) -> Result<Value, Error> {
        let person_id = req.person_id.trim();
        if person_id.is_empty() {
            return Err(Error::Invalid);
        }
        if let Some(aud) = req
            .audience
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            && !matches!(aud, "private" | "group" | "global")
        {
            return Err(Error::Invalid);
        }
        let base = SocialBaseline {
            familiarity: req.familiarity.clamp(0, 10000),
            trust: req.trust.clamp(0, 10000),
            warmth: req.warmth.clamp(0, 10000),
            tension: req.tension.clamp(0, 10000),
        };
        let state = self.write(|tx| {
            db(tx.execute(
                "insert into global_social_baselines(person_id,familiarity,trust,warmth,tension,asserted_by,review_state,rev,source_ref,updated_at)
                 values(?1,?2,?3,?4,?5,'admin','approved',1,'admin',?6)
                 on conflict(person_id) do update set
                   familiarity=excluded.familiarity,
                   trust=excluded.trust,
                   warmth=excluded.warmth,
                   tension=excluded.tension,
                   rev=global_social_baselines.rev+1,
                   updated_at=excluded.updated_at",
                params![
                    person_id,
                    base.familiarity,
                    base.trust,
                    base.warmth,
                    base.tension,
                    now
                ],
            ))?;
            super::world::recompute_global_social_state(tx, person_id, now)
        })?;
        serde_json::to_value(state).map_err(|_| Error::Invalid)
    }

    pub fn admin_social_observations(
        &self,
        person_id: Option<&str>,
        limit: usize,
    ) -> Result<Value, Error> {
        self.admin_social_observations_filtered(&SocialObservationsFilter {
            person_id: person_id.map(str::to_owned),
            kind: None,
            retracted: None,
            limit,
            offset: 0,
        })
    }

    pub fn admin_social_observations_filtered(
        &self,
        filter: &SocialObservationsFilter,
    ) -> Result<Value, Error> {
        let c = self.db.lock().map_err(|_| Error::Unavailable)?;
        let person_id = filter
            .person_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let kind = filter
            .kind
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let retracted_flag: Option<i64> = filter.retracted.map(i64::from);
        let eff_limit = if filter.limit == 0 {
            100
        } else {
            filter.limit.clamp(1, 500)
        };
        let lim = i64::try_from(eff_limit).unwrap_or(100);
        let off = i64::try_from(filter.offset).unwrap_or(0).max(0);

        let total: i64 = db(c.query_row(
            "select count(*)
             from social_observations
             where (?1 is null
                    or person_id=?1
                    or person_id in (select 'person:'||actor from memory_bindings where person=?1))
               and (?2 is null or kind=?2)
               and (?3 is null or retracted=?3)",
            params![person_id, kind, retracted_flag],
            |r| r.get(0),
        ))?;

        let mut stmt = db(c.prepare(
            "select id, person_id, audience, group_scope, kind, valence, intensity, judgment,
                    asserted_by, review_state, support_ref, retracted, occurred_at
             from social_observations
             where (?1 is null
                    or person_id=?1
                    or person_id in (select 'person:'||actor from memory_bindings where person=?1))
               and (?2 is null or kind=?2)
               and (?3 is null or retracted=?3)
             order by occurred_at desc, rowid desc limit ?4 offset ?5",
        ))?;
        let items: Vec<Value> = db(db(stmt.query_map(
            params![person_id, kind, retracted_flag, lim, off],
            |r| {
                Ok(json!({
                    "id": r.get::<_, String>(0)?,
                    "person_id": r.get::<_, String>(1)?,
                    "audience": r.get::<_, String>(2)?,
                    "group_scope": r.get::<_, String>(3)?,
                    "kind": r.get::<_, String>(4)?,
                    "valence": r.get::<_, i64>(5)?,
                    "intensity": r.get::<_, i64>(6)?,
                    "judgment": r.get::<_, String>(7)?,
                    "asserted_by": r.get::<_, String>(8)?,
                    "review_state": r.get::<_, String>(9)?,
                    "support_ref": r.get::<_, String>(10)?,
                    "retracted": r.get::<_, i64>(11)? != 0,
                    "occurred_at": r.get::<_, i64>(12)?,
                }))
            },
        ))?
        .collect())?;
        let loaded = i64::try_from(items.len()).unwrap_or(0);
        let has_more = off.saturating_add(loaded) < total;
        Ok(json!({
            "observations": items,
            "total": total,
            "limit": lim,
            "offset": off,
            "has_more": has_more,
        }))
    }

    pub fn admin_retract_social_observation(&self, id: &str, now: i64) -> Result<Value, Error> {
        let state = self.write(|tx| {
            let meta: Option<(String, String, String)> = db(tx
                .query_row(
                    "select person_id, audience, group_scope from social_observations where id=?1",
                    [id],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .optional())?;
            let Some((person_id, audience, group_scope)) = meta else {
                return Err(Error::Missing);
            };
            db(tx.execute(
                "update social_observations set retracted=1 where id=?1",
                [id],
            ))?;
            let mut next = super::world::recompute_global_social_state(tx, &person_id, now)?;
            // If this observation was recorded under default `'person:' || actor` and that actor
            // is now bound to a custom `person`, recompute the bound person as well.
            if let Some(raw_actor) = person_id.strip_prefix("person:")
                && let Some(bound_person) = db(tx
                    .query_row(
                        "select person from memory_bindings where actor=?1",
                        [raw_actor],
                        |r| r.get::<_, String>(0),
                    )
                    .optional())?
                && bound_person != person_id
            {
                next = super::world::recompute_global_social_state(tx, &bound_person, now)?;
            }
            Ok((person_id, audience, group_scope, next))
        })?;
        Ok(json!({
            "ok": true,
            "person_id": state.0,
            "audience": state.1,
            "group_scope": state.2,
            "state": state.3,
        }))
    }

    pub fn admin_world_overview(&self, now: i64) -> Result<Value, Error> {
        let c = self.db.lock().map_err(|_| Error::Unavailable)?;
        let head: Option<(String, String, String, i64, i64, Option<i64>)> = db(c
            .query_row(
                "select persona_id, display_name, timezone, tz_offset_ms, world_rev, virtual_clock
                 from world_head where id=1",
                [],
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
        let mut g_stmt = db(c.prepare(
            "select id, motive_ref, title, state, updated_at from world_goals order by rowid desc limit 100",
        ))?;
        let goals: Vec<Value> = db(db(g_stmt.query_map([], |r| {
            Ok(json!({
                "id": r.get::<_, String>(0)?,
                "motive_ref": r.get::<_, String>(1)?,
                "title": r.get::<_, String>(2)?,
                "state": r.get::<_, String>(3)?,
                "updated_at": r.get::<_, i64>(4)?,
            }))
        }))?
        .collect())?;
        let mut a_stmt = db(c.prepare(
            "select id, goal, kind, title, phase, step, spent_ms, running_since, rule_rev, share
             from world_activities order by rowid desc limit 100",
        ))?;
        let activities: Vec<Value> = db(db(a_stmt.query_map([], |r| {
            Ok(json!({
                "id": r.get::<_, String>(0)?,
                "goal": r.get::<_, String>(1)?,
                "kind": r.get::<_, String>(2)?,
                "title": r.get::<_, String>(3)?,
                "phase": r.get::<_, String>(4)?,
                "step": r.get::<_, i64>(5)?,
                "spent_ms": r.get::<_, i64>(6)?,
                "running_since": r.get::<_, Option<i64>>(7)?,
                "rule_rev": r.get::<_, i64>(8)?,
                "share": r.get::<_, String>(9)?,
            }))
        }))?
        .collect())?;
        let mut w_stmt = db(c.prepare(
            "select wake_key, owner, kind, rev, due_at, deadline_at, state, updated_at
             from world_wakes order by (state='pending') desc, due_at asc limit 100",
        ))?;
        let wakes: Vec<Value> = db(db(w_stmt.query_map([], |r| {
            Ok(json!({
                "wake_key": r.get::<_, String>(0)?,
                "owner": r.get::<_, String>(1)?,
                "kind": r.get::<_, String>(2)?,
                "rev": r.get::<_, i64>(3)?,
                "due_at": r.get::<_, i64>(4)?,
                "deadline_at": r.get::<_, Option<i64>>(5)?,
                "state": r.get::<_, String>(6)?,
                "updated_at": r.get::<_, i64>(7)?,
            }))
        }))?
        .collect())?;
        let proactive_cfg: Option<Value> = db(c
            .query_row(
                "select mode, target_conversation, target_actor, quiet_start_hour, quiet_end_hour,
                        min_interval_ms, daily_budget, last_sent_at, sent_count
                 from proactive_config where id=1",
                [],
                |r| {
                    Ok(json!({
                        "mode": r.get::<_, String>(0)?,
                        "target_conversation": r.get::<_, Option<String>>(1)?,
                        "target_actor": r.get::<_, Option<String>>(2)?,
                        "quiet_start_hour": r.get::<_, i64>(3)?,
                        "quiet_end_hour": r.get::<_, i64>(4)?,
                        "min_interval_ms": r.get::<_, i64>(5)?,
                        "daily_budget": r.get::<_, i64>(6)?,
                        "last_sent_at": r.get::<_, Option<i64>>(7)?,
                        "sent_count": r.get::<_, i64>(8)?,
                    }))
                },
            )
            .optional())?;
        let mut pr_stmt = db(c.prepare(
            "select reason_key, target_conversation, target_actor, topic, text, due_at, expires_at, state, updated_at
             from proactive_reasons order by updated_at desc limit 50",
        ))?;
        let proactive_reasons: Vec<Value> = db(db(pr_stmt.query_map([], |r| {
            Ok(json!({
                "reason_key": r.get::<_, String>(0)?,
                "target_conversation": r.get::<_, String>(1)?,
                "target_actor": r.get::<_, String>(2)?,
                "topic": r.get::<_, String>(3)?,
                "text": r.get::<_, String>(4)?,
                "due_at": r.get::<_, i64>(5)?,
                "expires_at": r.get::<_, i64>(6)?,
                "state": r.get::<_, String>(7)?,
                "updated_at": r.get::<_, i64>(8)?,
            }))
        }))?
        .collect())?;
        Ok(json!({
            "now": now,
            "head": head.map(|(pid, name, tz, off, wrev, vclk)| json!({
                "persona_id": pid,
                "display_name": name,
                "timezone": tz,
                "tz_offset_ms": off,
                "local_hour": local_hour(now, off),
                "world_rev": wrev,
                "virtual_clock": vclk,
            })),
            "goals": goals,
            "activities": activities,
            "wakes": wakes,
            "proactive_config": proactive_cfg,
            "proactive_reasons": proactive_reasons,
        }))
    }

    pub fn admin_create_world_activity(
        &self,
        req: &WorldActivityCreate,
        now: i64,
    ) -> Result<Value, Error> {
        let id = req.id.trim();
        let goal_id = req.goal_id.trim();
        let title = req.title.trim();
        if id.is_empty() || goal_id.is_empty() || title.is_empty() {
            return Err(Error::Invalid);
        }
        let share = if req.share == "private" {
            "private"
        } else {
            "public"
        };
        let step_ms = req
            .step_ms
            .unwrap_or(silian_world::DEFAULT_STEP_MS)
            .max(1_000);
        let total_steps = req
            .total_steps
            .unwrap_or(silian_world::DEFAULT_TOTAL_STEPS)
            .max(1);
        let spec = ActivitySpec {
            step_ms,
            total_steps,
            steps: Vec::new(),
        };
        let spec_json = serde_json::to_string(&spec).map_err(|_| Error::Invalid)?;
        let spec_dig = silian_memory::sha256_hex(spec_json.as_bytes());
        self.write(|tx| {
            db(tx.execute(
                "insert or ignore into world_goals(id,motive_ref,title,state,updated_at)
                 values(?1,'admin',?2,?3,?4)",
                params![goal_id, title, GoalState::Active.as_str(), now],
            ))?;
            db(tx.execute(
                "insert into world_activities(id,goal,kind,title,phase,step,spent_ms,running_since,rule_rev,share,summary_source_id)
                 values(?1,?2,?3,?4,?5,0,0,?6,1,?7,null)",
                params![
                    id,
                    goal_id,
                    req.kind,
                    title,
                    Phase::Running.as_str(),
                    now,
                    share
                ],
            ))?;
            db(tx.execute(
                "insert or replace into world_materials(instance,kind,id,rev,scope,state,payload,digest,imported_at)
                 values('admin','activity_spec',?1,1,'global','active',?2,?3,?4)",
                params![id, spec_json, spec_dig, now],
            ))?;
            let wake_key = format!("{goal_id}:activity_boundary:1");
            let due = now.saturating_add(step_ms);
            db(tx.execute(
                "insert or replace into world_wakes(wake_key,owner,kind,rev,due_at,deadline_at,state,updated_at)
                 values(?1,?2,'activity_boundary',1,?3,?4,'pending',?5)",
                params![wake_key, goal_id, due, due.saturating_add(step_ms), now],
            ))?;
            Ok(())
        })?;
        self.admin_world_overview(now)
    }

    pub fn admin_pause_world_activity(&self, id: &str, now: i64) -> Result<Value, Error> {
        self.write(|tx| {
            let Some(act) = super::world::load_activity(tx, id)? else {
                return Err(Error::Missing);
            };
            let spec = super::world::load_activity_spec(tx, &act.id)?;
            let delta = silian_world::pause_with_spec(&act, &spec, now)?;
            db(tx.execute(
                "update world_activities set phase=?1, step=?2, spent_ms=?3, running_since=?4 where id=?5",
                params![
                    delta.next_activity.phase.as_str(),
                    i64::from(delta.next_activity.step),
                    delta.next_activity.spent_ms,
                    delta.next_activity.running_since,
                    act.id
                ],
            ))?;
            db(tx.execute(
                "update world_wakes set state='canceled', updated_at=?1 where owner=?2 and kind='activity_boundary' and state='pending'",
                params![now, act.goal],
            ))?;
            Ok(())
        })?;
        self.admin_world_overview(now)
    }

    pub fn admin_resume_world_activity(&self, id: &str, now: i64) -> Result<Value, Error> {
        self.write(|tx| {
            let Some(act) = super::world::load_activity(tx, id)? else {
                return Err(Error::Missing);
            };
            let spec = super::world::load_activity_spec(tx, &act.id)?;
            let delta = silian_world::resume_with_spec(&act, &spec, now)?;
            db(tx.execute(
                "update world_activities set phase=?1, step=?2, spent_ms=?3, running_since=?4 where id=?5",
                params![
                    delta.next_activity.phase.as_str(),
                    i64::from(delta.next_activity.step),
                    delta.next_activity.spent_ms,
                    delta.next_activity.running_since,
                    act.id
                ],
            ))?;
            if let Some(due) = delta.next_boundary {
                let next_rev: i64 = db(tx.query_row(
                    "select coalesce(max(rev),0)+1 from world_wakes where owner=?1",
                    [&act.goal],
                    |r| r.get(0),
                ))?;
                let wake_key = format!("{}:activity_boundary:{next_rev}", act.goal);
                db(tx.execute(
                    "insert into world_wakes(wake_key,owner,kind,rev,due_at,deadline_at,state,updated_at)
                     values(?1,?2,'activity_boundary',?3,?4,?5,'pending',?6)",
                    params![
                        wake_key,
                        act.goal,
                        next_rev,
                        due,
                        due.saturating_add(spec.step_ms),
                        now
                    ],
                ))?;
            }
            Ok(())
        })?;
        self.admin_world_overview(now)
    }

    pub fn admin_world_commitments(&self) -> Result<Value, Error> {
        let c = self.db.lock().map_err(|_| Error::Unavailable)?;
        let mut stmt = db(c.prepare(
            "select id, turn, beneficiary, conversation, resource, start, end, condition_text, state, updated_at
             from world_commitments order by start desc limit 200",
        ))?;
        let items: Vec<Value> = db(db(stmt.query_map([], |r| {
            Ok(json!({
                "id": r.get::<_, String>(0)?,
                "turn": r.get::<_, Option<String>>(1)?,
                "beneficiary": r.get::<_, String>(2)?,
                "conversation": r.get::<_, String>(3)?,
                "resource": r.get::<_, String>(4)?,
                "start": r.get::<_, i64>(5)?,
                "end": r.get::<_, i64>(6)?,
                "condition_text": r.get::<_, String>(7)?,
                "state": r.get::<_, String>(8)?,
                "updated_at": r.get::<_, i64>(9)?,
            }))
        }))?
        .collect())?;
        Ok(json!({ "commitments": items }))
    }

    pub fn admin_world_events(&self, limit: usize) -> Result<Value, Error> {
        let c = self.db.lock().map_err(|_| Error::Unavailable)?;
        let lim = i64::try_from(limit.clamp(1, 500)).unwrap_or(100);
        let mut stmt = db(c.prepare(
            "select id, cause_key, kind, occurred_at, scope, result_json
             from world_life_events order by occurred_at desc, rowid desc limit ?1",
        ))?;
        let items: Vec<Value> = db(db(stmt.query_map([lim], |r| {
            let raw: String = r.get(5)?;
            let detail: Value = serde_json::from_str(&raw).unwrap_or(Value::String(raw));
            Ok(json!({
                "id": r.get::<_, String>(0)?,
                "cause_key": r.get::<_, String>(1)?,
                "kind": r.get::<_, String>(2)?,
                "occurred_at": r.get::<_, i64>(3)?,
                "scope": r.get::<_, String>(4)?,
                "detail": detail,
            }))
        }))?
        .collect())?;
        Ok(json!({ "events": items }))
    }

    pub fn admin_update_proactive(
        &self,
        req: &ProactiveConfigUpdate,
        now: i64,
    ) -> Result<Value, Error> {
        let Some(mode) = ProactiveMode::parse(&req.mode) else {
            return Err(Error::Invalid);
        };
        if req.quiet_start_hour > 23
            || req.quiet_end_hour > 23
            || req.min_interval_ms < 0
            || req.daily_budget < 0
        {
            return Err(Error::Invalid);
        }
        self.write(|tx| {
            db(tx.execute(
                "insert into proactive_config(id,mode,target_conversation,target_actor,quiet_start_hour,quiet_end_hour,min_interval_ms,daily_budget)
                 values(1,?1,?2,?3,?4,?5,?6,?7)
                 on conflict(id) do update set
                   mode=excluded.mode,
                   target_conversation=excluded.target_conversation,
                   target_actor=excluded.target_actor,
                   quiet_start_hour=excluded.quiet_start_hour,
                   quiet_end_hour=excluded.quiet_end_hour,
                   min_interval_ms=excluded.min_interval_ms,
                   daily_budget=excluded.daily_budget",
                params![
                    mode.as_str(),
                    req.target_conversation,
                    req.target_actor,
                    i64::from(req.quiet_start_hour),
                    i64::from(req.quiet_end_hour),
                    req.min_interval_ms,
                    req.daily_budget,
                ],
            ))?;
            decision::append(
                tx,
                json!({"admin_proactive_updated": {"mode": mode.as_str(), "at": now}}),
            )?;
            Ok(())
        })?;
        self.admin_world_overview(now)
    }

    /// Seed or refresh `[segmented_reply]` from startup TOML config while preserving any
    /// Admin WebUI override (`updated_by = 'admin'`) across restarts.
    pub fn sync_segmented_reply_from_config(
        &self,
        cfg: &SegmentedReplyConfig,
        now: i64,
    ) -> Result<(), Error> {
        cfg.validate().map_err(|_| Error::Invalid)?;
        let config_json = serde_json::to_string(cfg).map_err(|_| Error::Invalid)?;
        self.write(|tx| {
            let existing_by: Option<String> = db(tx
                .query_row(
                    "select updated_by from segmented_reply_config where id=1",
                    [],
                    |r| r.get(0),
                )
                .optional())?;
            if existing_by.is_none() || existing_by.as_deref() == Some("config") {
                db(tx.execute(
                    "insert into segmented_reply_config(id,config_json,updated_at,updated_by)
                     values(1,?1,?2,'config')
                     on conflict(id) do update set
                       config_json=excluded.config_json,
                       updated_at=excluded.updated_at,
                       updated_by='config'",
                    params![config_json, now],
                ))?;
            }
            Ok(())
        })
    }

    pub fn admin_get_segmented_reply_config(&self) -> Result<Value, Error> {
        let c = self.db.lock().map_err(|_| Error::Unavailable)?;
        let (cfg, updated_at, updated_by) = load_segmented_reply_config_from_conn(&c)?;
        Ok(json!({
            "config": cfg,
            "updated_at": updated_at,
            "updated_by": updated_by,
        }))
    }

    pub fn admin_update_segmented_reply_config(
        &self,
        cfg: &SegmentedReplyConfig,
        now: i64,
    ) -> Result<Value, Error> {
        cfg.validate().map_err(|_| Error::Invalid)?;
        let config_json = serde_json::to_string(cfg).map_err(|_| Error::Invalid)?;
        self.write(|tx| {
            db(tx.execute(
                "insert into segmented_reply_config(id,config_json,updated_at,updated_by)
                 values(1,?1,?2,'admin')
                 on conflict(id) do update set
                   config_json=excluded.config_json,
                   updated_at=excluded.updated_at,
                   updated_by='admin'",
                params![config_json, now],
            ))?;
            decision::append(
                tx,
                json!({
                    "admin_segmented_reply_updated": {
                        "enabled": cfg.enabled,
                        "max_segments": cfg.max_segments,
                        "at": now,
                    }
                }),
            )?;
            Ok(())
        })?;
        Ok(json!({
            "config": cfg,
            "updated_at": now,
            "updated_by": "admin",
        }))
    }

    pub fn admin_preview_segmented_reply(
        &self,
        req: &SegmentedReplyPreviewReq,
    ) -> Result<Value, Error> {
        if req.text.trim().is_empty() || !matches!(req.audience_kind.as_str(), "private" | "group")
        {
            return Err(Error::Invalid);
        }
        let cfg = match &req.config {
            Some(c) => {
                c.validate().map_err(|_| Error::Invalid)?;
                c.clone()
            }
            None => {
                let c = self.db.lock().map_err(|_| Error::Unavailable)?;
                load_segmented_reply_config_from_conn(&c)?.0
            }
        };
        let parts = plan_segmented_reply(
            &cfg,
            ReplyOrigin::LlmChat,
            &req.audience_kind,
            &req.text,
            "preview",
        );
        Ok(json!({
            "segmented": parts.len() > 1,
            "part_count": parts.len(),
            "parts": parts,
        }))
    }

    /// Seed or refresh `[global_social]` from startup TOML config while preserving any
    /// Admin WebUI override (`updated_by = 'admin'`) across restarts.
    pub fn sync_global_social_from_config(
        &self,
        cfg: &GlobalSocialConfig,
        now: i64,
    ) -> Result<(), Error> {
        cfg.validate().map_err(|_| Error::Invalid)?;
        let config_json = serde_json::to_string(cfg).map_err(|_| Error::Invalid)?;
        self.write(|tx| {
            let existing_by: Option<String> = db(tx
                .query_row(
                    "select updated_by from global_social_config where id=1",
                    [],
                    |r| r.get(0),
                )
                .optional())?;
            if existing_by.is_none() || existing_by.as_deref() == Some("config") {
                db(tx.execute(
                    "insert into global_social_config(id,config_json,updated_at,updated_by)
                     values(1,?1,?2,'config')
                     on conflict(id) do update set
                       config_json=excluded.config_json,
                       updated_at=excluded.updated_at,
                       updated_by='config'",
                    params![config_json, now],
                ))?;
            }
            Ok(())
        })
    }

    pub fn admin_get_global_social_config(&self) -> Result<Value, Error> {
        let c = self.db.lock().map_err(|_| Error::Unavailable)?;
        let (cfg, updated_at, updated_by) = load_global_social_config_from_conn(&c)?;
        Ok(json!({
            "config": cfg,
            "updated_at": updated_at,
            "updated_by": updated_by,
        }))
    }

    pub fn admin_update_global_social_config(
        &self,
        cfg: &GlobalSocialConfig,
        now: i64,
    ) -> Result<Value, Error> {
        cfg.validate().map_err(|_| Error::Invalid)?;
        let config_json = serde_json::to_string(cfg).map_err(|_| Error::Invalid)?;
        self.write(|tx| {
            db(tx.execute(
                "insert into global_social_config(id,config_json,updated_at,updated_by)
                 values(1,?1,?2,'admin')
                 on conflict(id) do update set
                   config_json=excluded.config_json,
                   updated_at=excluded.updated_at,
                   updated_by='admin'",
                params![config_json, now],
            ))?;
            decision::append(
                tx,
                json!({
                    "admin_global_social_config_updated": {
                        "group_to_private_enabled": cfg.group_to_private_enabled,
                        "private_to_group_deliberate_enabled": cfg.private_to_group_deliberate_enabled,
                        "shareable_profile_in_group_enabled": cfg.shareable_profile_in_group_enabled,
                        "at": now,
                    }
                }),
            )?;
            Ok(())
        })?;
        Ok(json!({
            "config": cfg,
            "updated_at": now,
            "updated_by": "admin",
        }))
    }

    pub fn admin_social_disclosures(&self, query: &AdminDisclosureQuery) -> Result<Value, Error> {
        let c = self.db.lock().map_err(|_| Error::Unavailable)?;
        let lim = i64::try_from(query.limit.unwrap_or(100).clamp(1, 500)).unwrap_or(100);
        let pid = query
            .person_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let lvl = query
            .disclosure_level
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        if let Some(l) = lvl
            && DisclosureLevel::parse(l).is_none()
        {
            return Err(Error::Invalid);
        }
        let mut stmt = db(c.prepare(
            "select md.instance, md.kind, md.id, md.person_id, md.disclosure_level,
                    md.category, md.classified_by, md.updated_at,
                    s.scope, s.text, coalesce(mm.atom_type, 'unknown')
             from memory_disclosure md
             join memory_sources s
               on s.instance=md.instance and s.kind=md.kind and s.id=md.id
             left join memory_meta mm
               on mm.instance=s.instance and mm.kind=s.kind and mm.id=s.id
             where s.state='active' and s.text is not null
               and (mm.status is null or mm.status='active')
               and (?1 is null or md.person_id=?1)
               and (?2 is null or md.disclosure_level=?2)
             order by (md.disclosure_level='shareable_profile') desc, md.updated_at desc
             limit ?3",
        ))?;
        let items: Vec<Value> = db(db(stmt.query_map(params![pid, lvl, lim], |r| {
            Ok(json!({
                "instance": r.get::<_, String>(0)?,
                "kind": r.get::<_, String>(1)?,
                "id": r.get::<_, String>(2)?,
                "person_id": r.get::<_, String>(3)?,
                "disclosure_level": r.get::<_, String>(4)?,
                "category": r.get::<_, String>(5)?,
                "classified_by": r.get::<_, String>(6)?,
                "updated_at": r.get::<_, i64>(7)?,
                "scope": r.get::<_, String>(8)?,
                "text": r.get::<_, String>(9)?,
                "atom_type": r.get::<_, String>(10)?,
            }))
        }))?
        .collect())?;
        Ok(json!({ "disclosures": items }))
    }

    pub fn admin_upsert_memory_disclosure(
        &self,
        req: &MemoryDisclosureUpsert,
        now: i64,
    ) -> Result<Value, Error> {
        let inst = req.instance.trim();
        let kind = req.kind.trim();
        let id = req.id.trim();
        if inst.is_empty() || kind.is_empty() || id.is_empty() {
            return Err(Error::Invalid);
        }
        let result = self.write(|tx| {
            let src: Option<(String, Option<String>, Option<String>)> = db(tx
                .query_row(
                    "select scope, person, text from memory_sources
                     where instance=?1 and kind=?2 and id=?3 and state='active'",
                    params![inst, kind, id],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .optional())?;
            let Some((scope_str, person_opt, text_opt)) = src else {
                return Err(Error::Missing);
            };
            let text = text_opt.ok_or(Error::Missing)?;
            let person_id = person_opt
                .filter(|p| !p.trim().is_empty())
                .ok_or(Error::Invalid)?;

            if req.disclosure_level == DisclosureLevel::ShareableProfile {
                if scope_str != "private" {
                    return Err(Error::Invalid);
                }
                if silian_policy::is_sensitive_for_group_share(&text) {
                    return Err(Error::Invalid);
                }
            } else if req.disclosure_level == DisclosureLevel::PublicRoom && scope_str != "group" {
                return Err(Error::Invalid);
            }

            let prev_level: Option<String> = db(tx
                .query_row(
                    "select disclosure_level from memory_disclosure
                     where instance=?1 and kind=?2 and id=?3",
                    params![inst, kind, id],
                    |r| r.get(0),
                )
                .optional())?;

            db(tx.execute(
                "insert into memory_disclosure(
                    instance,kind,id,person_id,disclosure_level,category,classified_by,updated_at
                 ) values(?1,?2,?3,?4,?5,?6,'admin',?7)
                 on conflict(instance,kind,id) do update set
                   person_id=excluded.person_id,
                   disclosure_level=excluded.disclosure_level,
                   category=excluded.category,
                   classified_by='admin',
                   updated_at=excluded.updated_at",
                params![
                    inst,
                    kind,
                    id,
                    person_id,
                    req.disclosure_level.as_str(),
                    req.category.as_str(),
                    now
                ],
            ))?;

            // Downgrading from shareable_profile -> private_strict bumps memory_sources.rev so any
            // in-flight turn (`sources_valid`) or pending/segmented group delivery (`memory_dependencies`)
            // is immediately invalidated/suppressed!
            if prev_level.as_deref() == Some("shareable_profile")
                && req.disclosure_level == DisclosureLevel::PrivateStrict
            {
                db(tx.execute(
                    "update memory_sources set rev=rev+1 where instance=?1 and kind=?2 and id=?3 and state='active'",
                    params![inst, kind, id],
                ))?;
            }
            db(tx.execute("update revisions set basis=basis+1 where id=1", []))?;
            db(tx.execute("update memory_policy_epoch set rev=rev+1 where id=1", []))?;
            decision::append(
                tx,
                json!({
                    "admin_disclosure_updated": {
                        "instance": inst,
                        "kind": kind,
                        "id": id,
                        "person_id": person_id,
                        "disclosure_level": req.disclosure_level.as_str(),
                        "category": req.category.as_str(),
                        "at": now,
                    }
                }),
            )?;
            Ok(json!({
                "ok": true,
                "instance": inst,
                "kind": kind,
                "id": id,
                "person_id": person_id,
                "disclosure_level": req.disclosure_level.as_str(),
                "category": req.category.as_str(),
                "classified_by": "admin",
                "updated_at": now,
            }))
        })?;
        self.invalidate_cache();
        Ok(result)
    }

    /// Seed or refresh `[tools]` from startup TOML config.
    /// When `updated_by = 'admin'`, preserves runtime hot-tuned knobs across restarts while
    /// ALWAYS enforcing startup-fixed `web_search.endpoint` and `web_search.api_key_env`
    /// to prevent SSRF or arbitrary environment-variable probing via Admin WebUI.
    pub fn sync_tools_config_from_config(&self, cfg: &ToolConfig, now: i64) -> Result<(), Error> {
        cfg.validate().map_err(|_| Error::Invalid)?;
        self.write(|tx| {
            let existing: Option<(String, i64, String)> = db(tx
                .query_row(
                    "select config_json, updated_at, updated_by from tools_config where id=1",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .optional())?;
            match existing {
                Some((raw, prev_at, by)) if by == "admin" => {
                    if let Ok(mut merged) = serde_json::from_str::<ToolConfig>(&raw) {
                        merged.web_search.endpoint = cfg.web_search.endpoint.clone();
                        merged.web_search.api_key_env = cfg.web_search.api_key_env.clone();
                        if merged.validate().is_ok() {
                            let merged_json =
                                serde_json::to_string(&merged).map_err(|_| Error::Invalid)?;
                            db(tx.execute(
                                "update tools_config set config_json=?1, updated_at=?2 where id=1",
                                params![merged_json, prev_at],
                            ))?;
                            return Ok(());
                        }
                    }
                    let config_json = serde_json::to_string(cfg).map_err(|_| Error::Invalid)?;
                    db(tx.execute(
                        "update tools_config set config_json=?1, updated_at=?2, updated_by='config' where id=1",
                        params![config_json, now],
                    ))?;
                }
                _ => {
                    let config_json = serde_json::to_string(cfg).map_err(|_| Error::Invalid)?;
                    db(tx.execute(
                        "insert into tools_config(id,config_json,updated_at,updated_by)
                         values(1,?1,?2,'config')
                         on conflict(id) do update set
                           config_json=excluded.config_json,
                           updated_at=excluded.updated_at,
                           updated_by='config'",
                        params![config_json, now],
                    ))?;
                }
            }
            Ok(())
        })
    }

    pub fn load_tools_config_public(&self) -> Result<(ToolConfig, i64, String), Error> {
        let c = self.db.lock().map_err(|_| Error::Unavailable)?;
        load_tools_config_from_conn(&c)
    }

    /// Update runtime tool parameters from Admin WebUI (`updated_by = 'admin'`).
    /// Rejects any attempt to alter startup-locked `endpoint` or `api_key_env` (Error::Invalid -> 400).
    pub fn admin_update_tools_config(
        &self,
        req: &ToolConfig,
        locked_endpoint: Option<&str>,
        locked_api_key_env: Option<&str>,
        now: i64,
    ) -> Result<Value, Error> {
        req.validate().map_err(|_| Error::Invalid)?;
        self.write(|tx| {
            let (current, _, _) = load_tools_config_in_tx(tx)?;
            let expected_endpoint = locked_endpoint.unwrap_or(&current.web_search.endpoint);
            let expected_env = locked_api_key_env.unwrap_or(&current.web_search.api_key_env);
            if req.web_search.endpoint != expected_endpoint
                || req.web_search.api_key_env != expected_env
            {
                return Err(Error::Invalid);
            }
            let config_json = serde_json::to_string(req).map_err(|_| Error::Invalid)?;
            db(tx.execute(
                "insert into tools_config(id,config_json,updated_at,updated_by)
                 values(1,?1,?2,'admin')
                 on conflict(id) do update set
                   config_json=excluded.config_json,
                   updated_at=excluded.updated_at,
                   updated_by='admin'",
                params![config_json, now],
            ))?;
            decision::append(
                tx,
                json!({
                    "admin_tools_config_updated": {
                        "enabled": req.enabled,
                        "web_search_enabled": req.web_search.enabled,
                        "max_tool_steps_per_turn": req.max_tool_steps_per_turn,
                        "global_hourly_limit": req.web_search.global_hourly_limit,
                        "at": now,
                    }
                }),
            )?;
            Ok(())
        })?;
        Ok(json!({
            "config": req,
            "updated_at": now,
            "updated_by": "admin",
        }))
    }

    /// Paginated, body-free query over `tool_audits`.
    pub fn admin_tool_audits(&self, query: &ToolAuditQuery) -> Result<Value, Error> {
        let limit = query.limit.unwrap_or(50).clamp(1, 200) as i64;
        let tool_name = query
            .tool_name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let status = query
            .status
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let via = query
            .via
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        if let Some(v) = via
            && !matches!(v, "tool" | "command")
        {
            return Err(Error::Invalid);
        }
        let c = self.db.lock().map_err(|_| Error::Unavailable)?;
        let mut stmt = db(c.prepare(
            "select audit_id,turn,attempt,conversation,audience_kind,person_id,
                    tool_name,side_effect,via,status,provider,endpoint,http_status,
                    attempts,result_count,elapsed_ms,input_len,input_sha256,
                    result_hosts_json,reason,created_at
             from tool_audits
             where (?1 is null or tool_name=?1)
               and (?2 is null or status=?2)
               and (?3 is null or via=?3)
             order by created_at desc, rowid desc
             limit ?4",
        ))?;
        let rows = db(stmt.query_map(params![tool_name, status, via, limit], |r| {
            let hosts_raw: String = r.get(18)?;
            let hosts: Value = serde_json::from_str(&hosts_raw).unwrap_or_else(|_| json!([]));
            Ok(json!({
                "audit_id": r.get::<_, String>(0)?,
                "turn": r.get::<_, String>(1)?,
                "attempt": r.get::<_, i64>(2)?,
                "conversation": r.get::<_, String>(3)?,
                "audience_kind": r.get::<_, String>(4)?,
                "person_id": r.get::<_, String>(5)?,
                "tool_name": r.get::<_, String>(6)?,
                "side_effect": r.get::<_, String>(7)?,
                "via": r.get::<_, String>(8)?,
                "status": r.get::<_, String>(9)?,
                "provider": r.get::<_, Option<String>>(10)?,
                "endpoint": r.get::<_, Option<String>>(11)?,
                "http_status": r.get::<_, Option<i64>>(12)?,
                "attempts": r.get::<_, i64>(13)?,
                "result_count": r.get::<_, i64>(14)?,
                "elapsed_ms": r.get::<_, i64>(15)?,
                "input_len": r.get::<_, i64>(16)?,
                "input_sha256": r.get::<_, String>(17)?,
                "result_hosts": hosts,
                "reason": r.get::<_, Option<String>>(19)?,
                "created_at": r.get::<_, i64>(20)?,
            }))
        }))?;
        let mut items = Vec::new();
        for row in rows {
            items.push(db(row)?);
        }
        Ok(json!({ "audits": items }))
    }
}

fn load_tools_config_from_conn(c: &Connection) -> Result<(ToolConfig, i64, String), Error> {
    let row: Option<(String, i64, String)> = db(c
        .query_row(
            "select config_json, updated_at, updated_by from tools_config where id=1",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional())?;
    if let Some((raw, updated_at, updated_by)) = row
        && let Ok(cfg) = serde_json::from_str::<ToolConfig>(&raw)
        && cfg.validate().is_ok()
    {
        return Ok((cfg, updated_at, updated_by));
    }
    Ok((ToolConfig::default(), 0, "default".to_owned()))
}

pub(super) fn load_tools_config_in_tx(
    tx: &Transaction,
) -> Result<(ToolConfig, i64, String), Error> {
    load_tools_config_from_conn(tx)
}

fn load_global_social_config_from_conn(
    c: &Connection,
) -> Result<(GlobalSocialConfig, i64, String), Error> {
    let row: Option<(String, i64, String)> = db(c
        .query_row(
            "select config_json, updated_at, updated_by from global_social_config where id=1",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional())?;
    if let Some((raw, updated_at, updated_by)) = row
        && let Ok(cfg) = serde_json::from_str::<GlobalSocialConfig>(&raw)
    {
        return Ok((cfg, updated_at, updated_by));
    }
    Ok((GlobalSocialConfig::default(), 0, "default".to_owned()))
}

pub(super) fn load_global_social_config_in_tx(
    tx: &Transaction,
) -> Result<(GlobalSocialConfig, i64, String), Error> {
    load_global_social_config_from_conn(tx)
}

fn load_segmented_reply_config_from_conn(
    c: &Connection,
) -> Result<(SegmentedReplyConfig, i64, String), Error> {
    let row: Option<(String, i64, String)> = db(c
        .query_row(
            "select config_json, updated_at, updated_by from segmented_reply_config where id=1",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional())?;
    if let Some((raw, updated_at, updated_by)) = row
        && let Ok(cfg) = serde_json::from_str::<SegmentedReplyConfig>(&raw)
    {
        return Ok((cfg, updated_at, updated_by));
    }
    Ok((SegmentedReplyConfig::default(), 0, "default".to_owned()))
}

pub(super) fn load_segmented_reply_config_in_tx(
    tx: &Transaction,
) -> Result<(SegmentedReplyConfig, i64, String), Error> {
    load_segmented_reply_config_from_conn(tx)
}
