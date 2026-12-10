use super::*;
use serde_json::json;
use silian_kernel::DeliveryStore;
use std::collections::{BTreeMap, BTreeSet};

pub(crate) const UNAUTH_ANOMALY_THROTTLE_MS: i64 = 300_000;
pub(crate) const UNAUTH_ACCESS_REQ_THROTTLE_MS: i64 = 1_800_000;

type UnauthSuppressedKey = (std::path::PathBuf, i64, String, String, String, String);

fn unauth_suppressed_map() -> &'static Mutex<BTreeMap<UnauthSuppressedKey, u64>> {
    static MAP: std::sync::OnceLock<Mutex<BTreeMap<UnauthSuppressedKey, u64>>> =
        std::sync::OnceLock::new();
    MAP.get_or_init(|| Mutex::new(BTreeMap::new()))
}

#[derive(Clone, Debug)]
pub(crate) struct GroupSyncState {
    pub generation: u64,
    pub ok: bool,
}

#[derive(Clone, Debug)]
pub(crate) struct OneBotRoutePolicy {
    pub owner_ids: BTreeSet<String>,
    pub private_chat_enabled: bool,
    pub private_peers: BTreeSet<String>,
    pub enabled_groups: BTreeSet<String>,
    pub group_overrides: BTreeMap<String, (bool, bool, i64)>,
    pub group_require_mention: bool,
    pub group_cooldown_ms: i64,
    pub batching: ChatBatchingConfig,
}

impl Default for OneBotRoutePolicy {
    fn default() -> Self {
        Self {
            owner_ids: BTreeSet::new(),
            private_chat_enabled: true,
            private_peers: BTreeSet::new(),
            enabled_groups: BTreeSet::new(),
            group_overrides: BTreeMap::new(),
            group_require_mention: false,
            group_cooldown_ms: 0,
            batching: ChatBatchingConfig::default(),
        }
    }
}

pub(super) fn is_private_immediate_bypass(text: &str) -> bool {
    text.trim().starts_with('/')
}

pub(super) fn classify_group_addressing_in_tx(
    tx: &Transaction,
    route: &Route,
    group_id: &str,
    conv: &str,
    segments: &[Segment],
    reply_to_pid: Option<&str>,
) -> Result<silian_world::GroupAddressing, Error> {
    if segments
        .iter()
        .any(|s| matches!(s, Segment::At(target) if target == &route.self_id))
    {
        return Ok(silian_world::GroupAddressing::DirectMentionSelf);
    }
    if let Some(ref_pid) = reply_to_pid {
        let is_reply_to_self: bool = db(tx.query_row(
            "select exists(select 1 from platform_receipts
             where channel_kind='onebot' and route_instance=?1 and self_id=?2
               and peer_kind='group' and peer_id=?3 and platform_msg_id=?4
               and conversation=?5)",
            params![route.instance, route.self_id, group_id, ref_pid, conv],
            |r| r.get(0),
        ))?;
        if is_reply_to_self {
            return Ok(silian_world::GroupAddressing::ReplyToSelf);
        }
        let target_actor: Option<String> = db(tx
            .query_row(
                "select actor from platform_messages
                 where channel_kind='onebot' and route_instance=?1 and self_id=?2
                   and peer_kind='group' and peer_id=?3 and platform_msg_id=?4
                   and conversation=?5 and recalled_at is null",
                params![route.instance, route.self_id, group_id, ref_pid, conv],
                |r| r.get(0),
            )
            .optional())?;
        let self_actor = route.actor_id(&route.self_id).0;
        if let Some(actor) = target_actor {
            if actor != self_actor {
                return Ok(silian_world::GroupAddressing::DirectToOther);
            }
        } else {
            // Unknown historical reply target (neither in platform_receipts nor platform_messages)
            // without @self: conservatively treat as DirectToOther to avoid intruding on others.
            return Ok(silian_world::GroupAddressing::DirectToOther);
        }
    }
    if segments
        .iter()
        .any(|s| matches!(s, Segment::At(other) if other != "all" && other != &route.self_id))
    {
        return Ok(silian_world::GroupAddressing::DirectToOther);
    }
    Ok(silian_world::GroupAddressing::OpenFloor)
}

pub(super) fn load_group_heat_in_tx(
    tx: &Transaction,
    conv: &str,
    now: i64,
    batching: &ChatBatchingConfig,
) -> Result<silian_world::GroupConversationHeat, Error> {
    let lookback = batching
        .group_density_window_ms
        .max(batching.group_fatigue_halflife_ms.saturating_mul(10))
        .max(batching.group_followup_window_ms);
    let since = now.saturating_sub(lookback);
    let mut stmt = db(tx.prepare(
        "select e.occurred_at, i.actor
         from events e
         join delivery d on d.message = e.message_id
         left join inbox i on i.input_id = e.input_id
         where e.conversation = ?1
           and e.kind = 'assistant_message'
           and e.occurred_at >= ?2
           and e.occurred_at <= ?3
         order by e.occurred_at asc, e.seq asc",
    ))?;
    let rows: Vec<(i64, Option<String>)> = db(db(
        stmt.query_map(params![conv, since, now], |r| Ok((r.get(0)?, r.get(1)?)))
    )?
    .collect())?;
    Ok(silian_world::GroupConversationHeat::from_reply_history(
        &rows,
        now,
        batching.group_density_window_ms,
        batching.group_fatigue_halflife_ms,
    ))
}

pub(super) fn load_persona_aliases_in_tx(tx: &Transaction) -> Result<Vec<String>, Error> {
    let mut aliases: Vec<String> = Vec::new();
    let profile_raw: Option<String> = db(tx
        .query_row(
            "select profile_json from persona_profiles where id=1",
            [],
            |r| r.get(0),
        )
        .optional())?;
    if let Some(raw) = profile_raw
        && let Ok(profile) = serde_json::from_str::<silian_world::PersonaProfile>(&raw)
    {
        if !profile.display_name.trim().is_empty() {
            aliases.push(profile.display_name.trim().to_owned());
        }
        for a in profile.aliases {
            let t = a.trim();
            if !t.is_empty() && !aliases.iter().any(|x| x.eq_ignore_ascii_case(t)) {
                aliases.push(t.to_owned());
            }
        }
    }
    let display: Option<String> = db(tx
        .query_row("select display_name from world_head where id=1", [], |r| {
            r.get(0)
        })
        .optional())?;
    if let Some(name) = display {
        let t = name.trim();
        if !t.is_empty() && !aliases.iter().any(|x| x.eq_ignore_ascii_case(t)) {
            aliases.push(t.to_owned());
        }
    }
    if !aliases.iter().any(|a| a.eq_ignore_ascii_case("silian")) {
        aliases.push("Silian".into());
    }
    Ok(aliases)
}

pub(super) fn detect_recent_two_party_exchange_in_tx(
    tx: &Transaction,
    conv: &str,
    current_input_id: &str,
    current_actor: &str,
    window_ms: i64,
    now: i64,
) -> Result<bool, Error> {
    let lookback = window_ms.max(60_000);
    let since = now.saturating_sub(lookback);
    let (_, ri, sid, _, _) = lookup_conversation_route(tx, conv)?;
    let route = Route {
        instance: ri,
        self_id: sid.clone(),
    };
    let mut stmt = db(tx.prepare(
        "select e.kind, coalesce(i.actor, ''), coalesce(e.input_id, ''), pm.segments_json, mr.target_message_id
         from events e
         left join inbox i on i.input_id = e.input_id
         left join memory_sources s
                on s.instance = coalesce(i.instance, '')
               and s.kind = 'message'
               and s.id = e.message_id
         left join platform_messages pm on pm.message_id = e.message_id
         left join message_replies mr on mr.message_id = e.message_id
         where e.conversation = ?1
           and e.kind in ('user_message', 'assistant_message')
           and (s.state is null or s.state = 'active')
           and (i.disposition is null or i.disposition not in ('skipped', 'filtered'))
           and e.body not like '[debug] %'
           and coalesce(i.received_at, e.occurred_at) >= ?2
         order by e.seq desc limit 12",
    ))?;
    type TwoPartyRow = (String, String, String, Option<String>, Option<String>);
    let mut rows: Vec<TwoPartyRow> = db(db(stmt.query_map(params![conv, since], |r| {
        Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
    }))?
    .collect())?;
    rows.reverse();
    if !rows.iter().any(|(_, _, inp, _, _)| inp == current_input_id) {
        rows.push((
            "user_message".into(),
            current_actor.to_owned(),
            current_input_id.to_owned(),
            None,
            None,
        ));
    }
    // Consider only user turns after the most recent assistant message, collapsing consecutive
    // double-texts by the same speaker so patterns like A, B, A, B, B still register as two-party.
    let mut speaker_turns: Vec<String> = Vec::new();
    let mut explicit_pairs: Vec<(String, BTreeSet<String>)> = Vec::new();
    for (kind, actor, _, segs_json, reply_mid) in rows {
        if kind == "assistant_message" {
            speaker_turns.clear();
            explicit_pairs.clear();
            continue;
        }
        if actor.is_empty() {
            continue;
        }
        let mut targeted_actors: BTreeSet<String> = BTreeSet::new();
        if let Some(raw_segs) = segs_json.as_deref()
            && let Ok(parsed) = serde_json::from_str::<Vec<Segment>>(raw_segs)
        {
            for seg in parsed {
                if let Segment::At(uid) = seg
                    && uid != "all"
                    && uid != sid
                {
                    targeted_actors.insert(route.actor_id(&uid).0);
                }
            }
        }
        if let Some(tmid) = reply_mid {
            let tinfo: Option<(String, Option<String>)> = db(tx
                .query_row(
                    "select e.kind, i.actor from events e left join inbox i on i.input_id = e.input_id where e.message_id = ?1",
                    [&tmid],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional())?;
            if let Some((tkind, Some(ta))) = tinfo
                && tkind == "user_message"
                && !ta.is_empty()
                && ta != actor
            {
                targeted_actors.insert(ta);
            }
        }
        explicit_pairs.push((actor.clone(), targeted_actors));
        if speaker_turns.last().map(String::as_str) != Some(actor.as_str()) {
            speaker_turns.push(actor);
        }
    }
    // Fast 2-round explicit mutual @/reply exchange between two non-self speakers (A -> B and B -> A).
    if explicit_pairs.len() >= 2 {
        let len = explicit_pairs.len();
        if let (Some((a1, t1)), Some((a2, t2))) =
            (explicit_pairs.get(len - 2), explicit_pairs.get(len - 1))
            && a1 != a2
            && t1.contains(a2)
            && t2.contains(a1)
        {
            return Ok(true);
        }
    }
    let Some(tail) = speaker_turns
        .len()
        .checked_sub(4)
        .and_then(|start| speaker_turns.get(start..))
    else {
        return Ok(false);
    };
    Ok(matches!(tail, [a, b, c, d] if a != b && a == c && b == d))
}

pub(super) fn short_actor_label(actor: &str) -> &str {
    actor.rsplit(":user:").next().unwrap_or(actor)
}

/// Resolve unified display label `展示名(u:<短ID>)` with strict priority:
/// bound person name > group card > QQ nick > in-memory private nick > `u:<短ID>`.
pub(super) fn resolve_actor_display_label_in_tx(
    tx: &Connection,
    conv_opt: Option<&str>,
    actor: &str,
    private_nick: Option<&str>,
) -> Result<String, Error> {
    let short_id = short_actor_label(actor);
    let bound_name: Option<String> = db(tx
        .query_row(
            "select person from memory_bindings where actor=?1",
            [actor],
            |r| r.get::<_, String>(0),
        )
        .optional())?
    .filter(|p| !p.starts_with("person:") && !p.trim().is_empty());
    if let Some(name) = bound_name {
        let trimmed = name.trim();
        if trimmed == short_id {
            return Ok(format!("u:{short_id}"));
        }
        return Ok(format!("{trimmed}(u:{short_id})"));
    }

    let mut card_opt: Option<String> = None;
    let mut nick_opt: Option<String> = None;
    if let Some(conv) = conv_opt {
        let row: Option<(String, String)> = db(tx
            .query_row(
                "select card, nick from group_member_roles where conversation=?1 and user_id=?2",
                params![conv, short_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional())?;
        if let Some((card, nick)) = row {
            if !card.trim().is_empty() {
                card_opt = Some(card.trim().to_owned());
            }
            if !nick.trim().is_empty() {
                nick_opt = Some(nick.trim().to_owned());
            }
        }
    }
    if card_opt.is_none() && nick_opt.is_none() {
        let any_nick: Option<String> = db(tx
            .query_row(
                "select nick from group_member_roles
                 where user_id=?1 and length(trim(nick))>0
                 order by updated_at desc limit 1",
                [short_id],
                |r| r.get(0),
            )
            .optional())?;
        if let Some(n) = any_nick
            && !n.trim().is_empty()
        {
            nick_opt = Some(n.trim().to_owned());
        }
    }
    let chosen = card_opt.or(nick_opt).or_else(|| {
        private_nick
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
    });
    match chosen {
        Some(name) if name != short_id => Ok(format!("{name}(u:{short_id})")),
        _ => Ok(format!("u:{short_id}")),
    }
}

/// Collect non-empty display aliases (bound name, group card, QQ nick, private nick, short ID)
/// for an actor to assist pronoun/name grounding in `Role::Reflect`.
pub(super) fn resolve_actor_aliases_in_tx(
    tx: &Connection,
    conv_opt: Option<&str>,
    actor: &str,
    private_nick: Option<&str>,
) -> Result<Vec<String>, Error> {
    let short_id = short_actor_label(actor);
    let mut aliases: Vec<String> = Vec::new();
    let mut push_unique = |val: &str| {
        let t = val.trim();
        if !t.is_empty() && !aliases.iter().any(|a| a == t) {
            aliases.push(t.to_owned());
        }
    };
    if let Some(bound) = db(tx
        .query_row(
            "select person from memory_bindings where actor=?1",
            [actor],
            |r| r.get::<_, String>(0),
        )
        .optional())?
        && !bound.starts_with("person:")
    {
        push_unique(&bound);
    }
    if let Some(conv) = conv_opt {
        if let Some((card, nick)) = db(tx
            .query_row(
                "select card, nick from group_member_roles where conversation=?1 and user_id=?2",
                params![conv, short_id],
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
            )
            .optional())?
        {
            push_unique(&card);
            push_unique(&nick);
        }
    } else if let Some(nick) = db(tx
        .query_row(
            "select nick from group_member_roles
             where user_id=?1 and length(trim(nick))>0
             order by updated_at desc limit 1",
            [short_id],
            |r| r.get::<_, String>(0),
        )
        .optional())?
    {
        push_unique(&nick);
    }
    if let Some(pn) = private_nick {
        push_unique(pn);
    }
    push_unique(short_id);
    Ok(aliases)
}

/// Extract ALL `@` mentions AND optional `reply(author)` target without dropping one for the other.
pub(super) fn extract_message_targets_in_tx(
    tx: &Transaction,
    conv: &str,
    route: &Route,
    segs_json: Option<&str>,
    reply_target_mid: Option<&str>,
) -> Result<(Vec<String>, Option<String>), Error> {
    let mut mentions: Vec<String> = Vec::new();
    let parsed_segs: Vec<Segment> = segs_json
        .and_then(|s| serde_json::from_str(s).ok())
        .unwrap_or_default();
    for seg in &parsed_segs {
        if let Segment::At(t) = seg {
            let tag = if t == &route.self_id {
                "@self".to_owned()
            } else if t == "all" {
                "@all".to_owned()
            } else {
                let target_actor = route.actor_id(t).0;
                let label = resolve_actor_display_label_in_tx(tx, Some(conv), &target_actor, None)?;
                format!("@{label}")
            };
            if !mentions.contains(&tag) {
                mentions.push(tag);
            }
        }
    }
    let mut reply_target: Option<String> = None;
    if let Some(tmid) = reply_target_mid {
        let tinfo: Option<(String, Option<String>)> = db(tx
            .query_row(
                "select e.kind, i.actor from events e left join inbox i on i.input_id = e.input_id where e.message_id = ?1",
                [tmid],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional())?;
        if let Some((tkind, tactor)) = tinfo {
            if tkind == "assistant_message" {
                reply_target = Some("reply(self)".into());
            } else if let Some(ta) = tactor {
                let label = resolve_actor_display_label_in_tx(tx, Some(conv), &ta, None)?;
                reply_target = Some(format!("reply({label})"));
            }
        }
    }
    Ok((mentions, reply_target))
}

pub(super) fn build_group_thread_context_in_tx(
    tx: &Transaction,
    conv: &str,
    now: i64,
) -> Result<Vec<String>, Error> {
    let (_, ri, sid, _, _) = lookup_conversation_route(tx, conv)?;
    let route = Route {
        instance: ri,
        self_id: sid,
    };
    let vision_enabled = super::vision::load_vision_config_in_tx(tx)?.0.enabled;
    let mut stmt = db(tx.prepare(
        "select e.kind,
                e.body,
                e.message_id,
                coalesce(i.actor, ''),
                pm.segments_json,
                mr.target_message_id
         from events e
         left join inbox i on i.input_id = e.input_id
         left join memory_sources s
                on s.instance = coalesce(i.instance, '')
               and s.kind = 'message'
               and s.id = e.message_id
         left join platform_messages pm on pm.message_id = e.message_id
         left join message_replies mr on mr.message_id = e.message_id
         where e.conversation = ?1
           and e.kind in ('user_message', 'assistant_message')
           and (s.state is null or s.state = 'active')
           and (
               i.disposition is null
               or i.disposition not in ('skipped', 'filtered')
               or (
                   coalesce(i.disposition, '') != 'filtered'
                   and length(trim(e.body)) = 0
                   and exists(
                       select 1 from message_media mm
                       where mm.message_id = e.message_id
                         and mm.status != 'deleted'
                   )
               )
           )
           and (pm.recalled_at is null)
           and e.body not like '[debug] %'
           and not exists(
               select 1 from inbox di
               where di.input_id = e.input_id
                 and (trim(di.payload) = '/debug' or ltrim(di.payload) like '/debug %')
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
         order by e.seq desc limit 10",
    ))?;
    struct ThreadEventRow {
        kind: String,
        body: String,
        mid: String,
        actor: String,
        segs_json: Option<String>,
        reply_target_mid: Option<String>,
    }
    let mut rows: Vec<ThreadEventRow> = db(db(stmt.query_map(params![conv, now], |r| {
        Ok(ThreadEventRow {
            kind: r.get(0)?,
            body: r.get(1)?,
            mid: r.get(2)?,
            actor: r.get(3)?,
            segs_json: r.get(4)?,
            reply_target_mid: r.get(5)?,
        })
    }))?
    .collect())?;
    rows.reverse();

    let mut out = Vec::with_capacity(rows.len());
    for ThreadEventRow {
        kind,
        body,
        mid,
        actor,
        segs_json,
        reply_target_mid,
    } in rows
    {
        let body = if kind == "user_message" {
            let media_label =
                super::vision::resolve_message_media_label_in_tx(tx, &mid, vision_enabled)?;
            super::vision::combine_body_and_media_label(&body, media_label.as_deref())
        } else {
            body
        };
        if body.trim().is_empty() {
            continue;
        }
        if kind == "assistant_message" {
            let target_label = if !actor.is_empty() {
                resolve_actor_display_label_in_tx(tx, Some(conv), &actor, None)?
            } else {
                "group".into()
            };
            out.push(format!("self -> {target_label}: {body}"));
            continue;
        }
        let sender = resolve_actor_display_label_in_tx(tx, Some(conv), &actor, None)?;
        let (mentions, reply_target) = extract_message_targets_in_tx(
            tx,
            conv,
            &route,
            segs_json.as_deref(),
            reply_target_mid.as_deref(),
        )?;
        let mut target_parts = mentions;
        if let Some(rt) = reply_target {
            target_parts.push(rt);
        }
        let target = if target_parts.is_empty() {
            "open".to_owned()
        } else {
            target_parts.join("+")
        };
        out.push(format!("{sender} -> {target}: {body}"));
    }
    Ok(out)
}

fn payload_digest(sender: &str, segments: &[Segment], reply_to: Option<&str>) -> String {
    let canonical = json!({
        "sender": sender,
        "segments": segments,
        "reply_to": reply_to,
    })
    .to_string();
    silian_memory::sha256_hex(canonical.as_bytes())
}

fn check_active_generation(tx: &Transaction, origin: &Origin) -> Result<(), Error> {
    let active: Option<i64> = db(tx
        .query_row(
            "select active_generation from channel_routes where instance=?1 and self_id=?2",
            params![origin.route.instance, origin.route.self_id],
            |r| r.get(0),
        )
        .optional())?;
    let expected = i64::try_from(origin.generation).map_err(|_| Error::Invalid)?;
    match active {
        Some(gen_id) if gen_id == expected && expected > 0 => Ok(()),
        _ => Err(Error::Conflict),
    }
}

#[derive(Clone, Debug)]
pub(super) struct ResolvedReply {
    pub author_label: Option<String>,
    pub body: String,
    pub unexpandable: bool,
    pub source_ref: Option<silian_memory::SourceRef>,
}

pub(super) fn resolve_reply_structured_in_tx(
    tx: &Transaction,
    conversation: &str,
    message_id: &str,
    now: i64,
) -> Result<Option<ResolvedReply>, Error> {
    let unexpandable = || ResolvedReply {
        author_label: None,
        body: "[引用不可展开]".into(),
        unexpandable: true,
        source_ref: None,
    };
    let row: Option<(Option<String>, Option<String>, String)> = db(tx
        .query_row(
            "select target_message_id,target_platform_id,status from message_replies where message_id=?1",
            [message_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional())?;
    let Some((target_mid_opt, target_pid_opt, status)) = row else {
        return Ok(None);
    };
    if status == "unexpandable" {
        return Ok(Some(unexpandable()));
    }

    // Check if the referenced platform message has been recalled.
    if let Some(pid) = &target_pid_opt {
        let route_info: Option<(String, String, String, String, String)> = db(tx
            .query_row(
                "select channel_kind,route_instance,self_id,peer_kind,peer_id from conversation_routes where conversation=?1",
                [conversation],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
            )
            .optional())?;
        if let Some((ck, ri, sid, pk, pid_peer)) = route_info {
            let recalled: bool = db(tx.query_row(
                "select exists(select 1 from platform_recalls
                 where channel_kind=?1 and route_instance=?2 and self_id=?3
                   and peer_kind=?4 and peer_id=?5 and platform_msg_id=?6)",
                params![ck, ri, sid, pk, pid_peer, pid],
                |r| r.get(0),
            ))?;
            if recalled {
                return Ok(Some(unexpandable()));
            }
        }
    }

    let Some(target_mid) = target_mid_opt else {
        return Ok(Some(unexpandable()));
    };

    type TargetEventRow = (String, String, String, Option<String>, Option<String>);
    // Target must belong to the EXACT SAME conversation and satisfy original-reader authorization.
    let target_event: Option<TargetEventRow> = db(tx
        .query_row(
            "select e.conversation,e.kind,e.body,i.instance,i.actor from events e
             left join inbox i on i.input_id=e.input_id
             where e.message_id=?1 and e.conversation=?2
               and not exists(
                   select m.actor from members m
                   where m.conversation=?2 and m.since<=?3 and (m.until is null or m.until>?3)
                   except select r.actor from event_readers r where r.message_id=e.message_id
               )",
            params![target_mid, conversation, now],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
        )
        .optional())?;
    let Some((_, target_kind, raw_event_body, inst_opt, target_actor_opt)) = target_event else {
        return Ok(Some(unexpandable()));
    };

    let author_label = if target_kind == "assistant_message" {
        Some("self".to_owned())
    } else if let Some(ta) = target_actor_opt.as_deref() {
        Some(resolve_actor_display_label_in_tx(
            tx,
            Some(conversation),
            ta,
            None,
        )?)
    } else {
        None
    };

    // Augment quoted message body with resolved image captions (or unresolved marker when enabled).
    let vision_enabled = super::vision::load_vision_config_in_tx(tx)?.0.enabled;
    let media_label =
        super::vision::resolve_message_media_label_in_tx(tx, &target_mid, vision_enabled)?;
    let event_body =
        super::vision::combine_body_and_media_label(&raw_event_body, media_label.as_deref());

    // Check if the target has a memory_sources row (which may be corrected or deleted/forgotten).
    let src_row: Option<(String, i64, String, Option<String>)> = db(tx
        .query_row(
            "select instance,rev,state,text from memory_sources
             where kind='message' and id=?1 and room=?2
               and (?3 is null or instance=?3)
             order by rev desc limit 1",
            params![target_mid, conversation, inst_opt],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .optional())?;

    if let Some((inst, rev, state, text_opt)) = src_row {
        if state != "active" {
            return Ok(Some(unexpandable()));
        }
        let expired: bool = db(tx.query_row(
            "select exists(select 1 from memory_times where instance=?1 and kind='message' and id=?2 and (valid_from>?3 or valid_until<=?3))",
            params![inst, target_mid, now],
            |r| r.get(0),
        ))?;
        if expired {
            return Ok(Some(unexpandable()));
        }
        let base_body = text_opt
            .filter(|t| !t.trim().is_empty())
            .unwrap_or(raw_event_body);
        let body = super::vision::combine_body_and_media_label(&base_body, media_label.as_deref());
        let sref = silian_memory::SourceRef {
            key: silian_memory::SourceKey {
                instance: inst,
                kind: "message".into(),
                id: target_mid,
            },
            rev: rev.max(0) as u64,
        };
        return Ok(Some(ResolvedReply {
            author_label,
            body,
            unexpandable: false,
            source_ref: Some(sref),
        }));
    }

    // Fallback: check if target was a platform_message marked recalled even before adoption.
    let pm_recalled: bool = db(tx.query_row(
        "select exists(select 1 from platform_messages where message_id=?1 and recalled_at is not null)",
        [&target_mid],
        |r| r.get(0),
    ))?;
    if pm_recalled {
        return Ok(Some(unexpandable()));
    }

    Ok(Some(ResolvedReply {
        author_label,
        body: event_body,
        unexpandable: false,
        source_ref: None,
    }))
}

pub(super) type ConvRoute = (String, String, String, Option<String>, Option<String>);

pub(super) fn lookup_conversation_route(
    tx: &Transaction,
    conversation: &str,
) -> Result<ConvRoute, Error> {
    let row: Option<(String, String, String, String, String)> = db(tx
        .query_row(
            "select channel_kind,route_instance,self_id,peer_kind,peer_id from conversation_routes where conversation=?1",
            [conversation],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
        )
        .optional())?;
    if let Some((ck, ri, sid, pk, pid)) = row {
        Ok((ck, ri, sid, Some(pk), Some(pid)))
    } else {
        Ok((
            "local".into(),
            "local:dev".into(),
            "local".into(),
            None,
            None,
        ))
    }
}

pub(super) fn record_delivery_route(
    tx: &Transaction,
    action: &str,
    conversation: &str,
) -> Result<(), Error> {
    let (ck, ri, sid, pk, pid) = lookup_conversation_route(tx, conversation)?;
    db(tx.execute(
        "insert or replace into delivery_routes(action,channel_kind,route_instance,self_id,peer_kind,peer_id,generation,last_echo,error_detail)
         values(?1,?2,?3,?4,?5,?6,0,null,null)",
        params![action, ck, ri, sid, pk, pid],
    ))?;
    Ok(())
}

impl Store {
    pub(super) fn batching_for_conversation_in_tx(
        &self,
        tx: &Transaction,
        conv: &str,
    ) -> Result<ChatBatchingConfig, Error> {
        let (ck, ri, sid, _, _) = lookup_conversation_route(tx, conv)?;
        if ck != "onebot" {
            return Ok(ChatBatchingConfig::default());
        }
        let route = Route {
            instance: ri,
            self_id: sid,
        };
        let routes = self.onebot_routes.lock().map_err(|_| Error::Unavailable)?;
        let Some(p) = routes.get(&route) else {
            return Ok(ChatBatchingConfig::default());
        };
        let mut cfg = p.batching;
        if let (_, _, _, Some(pk), Some(pid)) = lookup_conversation_route(tx, conv)?
            && pk == "group"
            && let Some((_, nat_j, _)) = p.group_overrides.get(&pid)
        {
            cfg.group_natural_join = *nat_j;
        }
        Ok(cfg)
    }

    pub(super) fn record_group_decline(&self, conv: &str, until_ms: i64) {
        if let Ok(mut map) = self.group_decline_until.lock() {
            let entry = map.entry(conv.to_owned()).or_insert(0);
            if until_ms > *entry {
                *entry = until_ms;
            }
        }
    }

    pub(super) fn group_decline_until_in_tx(
        &self,
        tx: &Transaction,
        conv: &str,
        cooldown_ms: i64,
        now: i64,
    ) -> Result<Option<i64>, Error> {
        let mem = self
            .group_decline_until
            .lock()
            .ok()
            .and_then(|m| m.get(conv).copied())
            .filter(|&u| u > now);
        if mem.is_some() {
            return Ok(mem);
        }
        let decline_window = cooldown_ms.max(120_000);
        let since = now.saturating_sub(decline_window);
        let mut stmt = db(tx.prepare(
            "select i.payload, i.received_at from inbox i
             where i.conversation = ?1 and i.disposition = 'silent' and i.received_at > ?2 and i.received_at <= ?3
             order by i.received_at desc limit 8",
        ))?;
        let rows: Vec<(String, i64)> = db(db(
            stmt.query_map(params![conv, since, now], |r| Ok((r.get(0)?, r.get(1)?)))
        )?
        .collect())?;
        for (payload, ts) in rows {
            if silian_world::is_explicit_decline_text(&payload) {
                let until = ts.saturating_add(decline_window);
                if until > now {
                    return Ok(Some(until));
                }
            }
        }
        Ok(None)
    }

    pub(super) fn resolve_group_addressing_in_tx(
        &self,
        tx: &Transaction,
        input_id: &str,
        conv: &str,
        body: &str,
        mention_flag: bool,
        input_instance: &str,
    ) -> Result<silian_world::GroupAddressing, Error> {
        if let Ok(map) = self.input_addressing.lock()
            && let Some(&addr) = map.get(input_id)
        {
            return Ok(addr);
        }
        if input_instance.starts_with("onebot:") {
            struct PmAddrRow {
                ri: String,
                sid: String,
                gid: String,
                segs_opt: Option<String>,
                reply_pid: Option<String>,
            }
            let row: Option<PmAddrRow> = db(tx
                .query_row(
                    "select route_instance, self_id, peer_id, segments_json, reply_to_platform_id
                     from platform_messages where input_id = ?1",
                    [input_id],
                    |r| {
                        Ok(PmAddrRow {
                            ri: r.get(0)?,
                            sid: r.get(1)?,
                            gid: r.get(2)?,
                            segs_opt: r.get(3)?,
                            reply_pid: r.get(4)?,
                        })
                    },
                )
                .optional())?;
            if let Some(PmAddrRow {
                ri,
                sid,
                gid,
                segs_opt,
                reply_pid,
            }) = row
            {
                let route = Route {
                    instance: ri,
                    self_id: sid,
                };
                if let Some(segs_raw) = segs_opt
                    && let Ok(segs) = serde_json::from_str::<Vec<Segment>>(&segs_raw)
                {
                    return classify_group_addressing_in_tx(
                        tx,
                        &route,
                        &gid,
                        conv,
                        &segs,
                        reply_pid.as_deref(),
                    );
                }
            }
            return Ok(if mention_flag {
                silian_world::GroupAddressing::DirectMentionSelf
            } else {
                silian_world::GroupAddressing::OpenFloor
            });
        }
        let aliases = load_persona_aliases_in_tx(tx)?;
        let lower_body = body.to_lowercase();
        if mention_flag
            || aliases
                .iter()
                .any(|alias| lower_body.contains(&format!("@{}", alias.to_lowercase())))
        {
            return Ok(silian_world::GroupAddressing::DirectMentionSelf);
        }
        let target_kind: Option<String> = db(tx
            .query_row(
                "select te.kind
                 from events e
                 join message_replies mr on mr.message_id = e.message_id
                 join events te on te.message_id = mr.target_message_id
                 where e.input_id = ?1 and e.kind = 'user_message'",
                [input_id],
                |r| r.get(0),
            )
            .optional())?;
        Ok(match target_kind.as_deref() {
            Some("assistant_message") => silian_world::GroupAddressing::ReplyToSelf,
            Some("user_message") => silian_world::GroupAddressing::DirectToOther,
            _ => silian_world::GroupAddressing::OpenFloor,
        })
    }

    pub fn configure_onebot_route(
        &self,
        route: Route,
        private_peers: &[String],
        enabled_groups: &[String],
        group_require_mention: bool,
        group_cooldown_ms: i64,
    ) -> Result<(), Error> {
        self.configure_onebot_route_with_batching(
            route,
            private_peers,
            enabled_groups,
            group_require_mention,
            group_cooldown_ms,
            ChatBatchingConfig::default(),
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn configure_onebot_route_with_batching(
        &self,
        route: Route,
        private_peers: &[String],
        enabled_groups: &[String],
        group_require_mention: bool,
        group_cooldown_ms: i64,
        batching: ChatBatchingConfig,
    ) -> Result<(), Error> {
        self.configure_onebot_route_with_access(
            route,
            &[],
            true,
            private_peers,
            enabled_groups,
            group_require_mention,
            group_cooldown_ms,
            batching,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn configure_onebot_route_with_access(
        &self,
        route: Route,
        owner_ids: &[String],
        private_chat_enabled: bool,
        private_peers: &[String],
        enabled_groups: &[String],
        group_require_mention: bool,
        group_cooldown_ms: i64,
        batching: ChatBatchingConfig,
    ) -> Result<(), Error> {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0);
        // Install base batching/default parameters in memory before syncing authoritative SQLite tables.
        {
            let mut routes = self.onebot_routes.lock().map_err(|_| Error::Unavailable)?;
            let entry = routes.entry(route.clone()).or_default();
            entry.group_require_mention = group_require_mention;
            entry.group_cooldown_ms = group_cooldown_ms;
            entry.batching = batching;
        }
        self.write(|tx| {
            db(tx.execute(
                "insert or ignore into channel_routes(instance,self_id,active_generation,state)
                 values(?1,?2,0,'disconnected')",
                params![route.instance, route.self_id],
            ))?;
            // Seed global access_policy only when absent (SQLite remains authoritative across restarts).
            db(tx.execute(
                "insert or ignore into access_policy(id,private_chat_enabled,auto_record_pending,updated_at,updated_by)
                 values(1,?1,1,?2,'config_seed')",
                params![i64::from(private_chat_enabled), now],
            ))?;
            // Idempotently ensure configured owner_ids exist in owner_actors & private conversations.
            for owner_uid in owner_ids {
                let actor = route.actor_id(owner_uid).0;
                let conv = route.conversation_id(&Peer::Private(owner_uid.clone())).0;
                db(tx.execute("insert or ignore into actors(id) values(?1)", [&actor]))?;
                db(tx.execute(
                    "insert or ignore into owner_actors(actor) values(?1)",
                    [&actor],
                ))?;
                db(tx.execute(
                    "insert or ignore into conversations(id,kind) values(?1,'private')",
                    [&conv],
                ))?;
                db(tx.execute(
                    "insert or ignore into conversation_routes values(?1,'onebot',?2,?3,'private',?4)",
                    params![conv, route.instance, route.self_id, owner_uid],
                ))?;
                db(tx.execute(
                    "insert or ignore into members values(?1,?2,0,null)",
                    params![conv, actor],
                ))?;
                db(tx.execute(
                    "insert or ignore into private_allowlist(route_instance,self_id,user_id,feature,enabled,note,updated_at,updated_by)
                     values(?1,?2,?3,'chat',1,'owner_seed',?4,'config_seed')",
                    params![route.instance, route.self_id, owner_uid, now],
                ))?;
            }
            // Seed initial private_peers idempotently (existing rows in SQLite are NOT overwritten!).
            for peer_uid in private_peers {
                let inserted = db(tx.execute(
                    "insert or ignore into private_allowlist(route_instance,self_id,user_id,feature,enabled,note,updated_at,updated_by)
                     values(?1,?2,?3,'chat',1,'config_seed',?4,'config_seed')",
                    params![route.instance, route.self_id, peer_uid, now],
                ))?;
                if inserted > 0 {
                    let actor = route.actor_id(peer_uid).0;
                    let conv = route.conversation_id(&Peer::Private(peer_uid.clone())).0;
                    db(tx.execute("insert or ignore into actors(id) values(?1)", [&actor]))?;
                    db(tx.execute(
                        "insert or ignore into conversations(id,kind) values(?1,'private')",
                        [&conv],
                    ))?;
                    db(tx.execute(
                        "insert or ignore into conversation_routes values(?1,'onebot',?2,?3,'private',?4)",
                        params![conv, route.instance, route.self_id, peer_uid],
                    ))?;
                    db(tx.execute(
                        "insert or ignore into members values(?1,?2,0,null)",
                        params![conv, actor],
                    ))?;
                }
            }
            // Seed initial enabled_groups idempotently (existing SQLite enabled/disabled overrides are preserved!).
            for gid in enabled_groups {
                let inserted = db(tx.execute(
                    "insert or ignore into group_allowlist(route_instance,self_id,group_id,enabled,require_mention,natural_join,cooldown_ms,note,updated_at,updated_by)
                     values(?1,?2,?3,1,?4,?5,?6,'config_seed',?7,'config_seed')",
                    params![
                        route.instance,
                        route.self_id,
                        gid,
                        i64::from(group_require_mention),
                        i64::from(batching.group_natural_join),
                        group_cooldown_ms,
                        now
                    ],
                ))?;
                if inserted > 0 {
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
                         values(?1,1,?2,?3,coalesce((select last_reply_at from group_policies where conversation=?1),null))
                         on conflict(conversation) do update set enabled=1,require_mention=excluded.require_mention,cooldown_ms=excluded.cooldown_ms",
                        params![conv, i64::from(group_require_mention), group_cooldown_ms],
                    ))?;
                }
            }
            Ok(())
        })?;
        self.sync_onebot_route_mirror(&route)
    }

    pub(crate) fn group_sync_valid(&self, conv: &str) -> Option<GroupSyncState> {
        let map = self.group_sync.lock().ok()?;
        let state = map.get(conv)?.clone();
        if state.ok { Some(state) } else { None }
    }

    pub fn is_group_membership_ready(&self, route: &Route, group_id: &str) -> bool {
        let chat_enabled = self
            .onebot_routes
            .lock()
            .ok()
            .and_then(|routes| {
                routes
                    .get(route)
                    .map(|p| p.enabled_groups.contains(group_id))
            })
            .unwrap_or(false);
        if !chat_enabled {
            // Disabled or command-only groups never require a membership proof on ingress.
            return true;
        }
        let conv = route.conversation_id(&Peer::Group(group_id.to_owned())).0;
        self.group_sync_valid(&conv).is_some()
    }

    pub fn current_generation(&self, route: &Route) -> Result<u64, Error> {
        let c = self.db.lock().map_err(|_| Error::Unavailable)?;
        let cur: Option<i64> = db(c
            .query_row(
                "select active_generation from channel_routes where instance=?1 and self_id=?2",
                params![route.instance, route.self_id],
                |r| r.get(0),
            )
            .optional())?;
        Ok(cur.unwrap_or(0).max(0) as u64)
    }

    pub fn enabled_groups(&self, route: &Route) -> Result<Vec<String>, Error> {
        let mut groups: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
        if let Ok(routes) = self.onebot_routes.lock()
            && let Some(policy) = routes.get(route)
        {
            groups.extend(policy.enabled_groups.iter().cloned());
        }
        let c = self.db.lock().map_err(|_| Error::Unavailable)?;
        let mut stmt = db(c.prepare(
            "select group_id from group_allowlist
             where route_instance=?1 and self_id=?2 and enabled=1
             order by group_id",
        ))?;
        let rows: Vec<String> = db(db(
            stmt.query_map(params![route.instance, route.self_id], |r| r.get(0))
        )?
        .collect())?;
        groups.extend(rows);
        // Only include groups with explicit `qqadmin` enabled (which need real bot/member roles);
        // ordinary plugin command-only groups do NOT trigger initial
        // `get_group_member_list` RPCs on connect.
        let prefix = format!("onebot:{}:{}:group:", route.instance, route.self_id);
        let like_pat = format!("{prefix}%");
        let mut fg_stmt = db(c.prepare(
            "select distinct scope from feature_gates
             where enabled=1 and feature='qqadmin' and scope like ?1",
        ))?;
        let fg_scopes: Vec<String> =
            db(db(fg_stmt.query_map([like_pat], |r| r.get(0)))?.collect())?;
        for scope in fg_scopes {
            if let Some(gid) = scope.strip_prefix(&prefix)
                && !gid.is_empty()
            {
                groups.insert(gid.to_owned());
            }
        }
        Ok(groups.into_iter().collect())
    }

    /// Returns true if an explicit per-conversation `feature_gates` row (NOT wildcard `*`)
    /// is enabled for `scope`, allowing decoupled slash-command ingress in chat-disabled groups.
    pub fn has_any_enabled_feature_gate_for_scope(&self, scope: &str) -> bool {
        let Ok(c) = self.db.lock() else {
            return false;
        };
        c.query_row(
            "select exists(select 1 from feature_gates where scope=?1 and enabled=1)",
            [scope],
            |r| r.get::<_, bool>(0),
        )
        .unwrap_or(false)
    }

    /// Returns whether ordinary group chat (`enabled_groups`) is enabled for `conv`.
    /// For non-OneBot conversations (e.g., local test frontend) returns `true`.
    /// Used by `Runtime` to guarantee slash commands in chat-disabled feature-only groups
    /// NEVER fall through into Silian's conversational LLM pipeline.
    pub fn is_group_chat_enabled(&self, conv: &str) -> bool {
        let Some(rest) = conv.strip_prefix("onebot:") else {
            return true;
        };
        let parts: Vec<&str> = rest.splitn(4, ':').collect();
        let [inst, self_id, "group", gid] = parts.as_slice() else {
            return true;
        };
        let route = Route {
            instance: (*inst).to_owned(),
            self_id: (*self_id).to_owned(),
        };
        if let Ok(routes) = self.onebot_routes.lock()
            && let Some(policy) = routes.get(&route)
        {
            return policy.enabled_groups.contains(*gid);
        }
        false
    }

    pub fn on_connection_ready(&self, origin: &Origin, at_ms: i64) -> Result<(), Error> {
        let gen_id = i64::try_from(origin.generation).map_err(|_| Error::Invalid)?;
        if gen_id <= 0 {
            return Err(Error::Invalid);
        }
        self.write(|tx| {
            let current: Option<i64> = db(tx
                .query_row(
                    "select active_generation from channel_routes where instance=?1 and self_id=?2",
                    params![origin.route.instance, origin.route.self_id],
                    |r| r.get(0),
                )
                .optional())?;
            if let Some(cur) = current
                && gen_id < cur
            {
                return Err(Error::Conflict);
            }
            db(tx.execute(
                "insert into channel_routes(instance,self_id,active_generation,state,connected_at,last_seen_at,ready_at)
                 values(?1,?2,?3,'ready',?4,?4,?4)
                 on conflict(instance,self_id) do update set
                     active_generation=excluded.active_generation,
                     state='ready',
                     connected_at=excluded.connected_at,
                     last_seen_at=excluded.last_seen_at,
                     ready_at=excluded.ready_at",
                params![origin.route.instance, origin.route.self_id, gen_id, at_ms],
            ))?;
            // Close any open disconnect gap on this route.
            db(tx.execute(
                "update connection_gaps set reconnected_at=?1
                 where route_instance=?2 and self_id=?3 and kind='disconnect' and reconnected_at is null",
                params![at_ms, origin.route.instance, origin.route.self_id],
            ))?;
            // Release any unsent 'claimed' segmented parts from a prior disconnected/superseded generation.
            db(tx.execute(
                "update delivery_parts set state='pending'
                 where state='claimed' and action in (
                     select action from delivery_routes
                     where route_instance=?1 and self_id=?2
                 )",
                params![origin.route.instance, origin.route.self_id],
            ))?;
            Ok(())
        })?;
        // Force fresh group membership verification on reconnect.
        if let Ok(mut map) = self.group_sync.lock() {
            let prefix = format!("{}:group:", origin.route.namespace());
            map.retain(|k, _| !k.starts_with(&prefix));
        }
        Ok(())
    }

    pub fn on_connection_closed(
        &self,
        origin: &Origin,
        at_ms: i64,
        reason: &str,
    ) -> Result<(), Error> {
        let gen_id = i64::try_from(origin.generation).map_err(|_| Error::Invalid)?;
        self.write(|tx| {
            let row: Option<(i64, Option<i64>)> = db(tx
                .query_row(
                    "select active_generation,ready_at from channel_routes where instance=?1 and self_id=?2",
                    params![origin.route.instance, origin.route.self_id],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional())?;
            let Some((active_gen, ready_at)) = row else {
                return Ok(());
            };
            if active_gen != gen_id {
                // Superseded generation closing; do not disturb newer generation.
                return Ok(());
            }
            db(tx.execute(
                "update channel_routes set state='disconnected',disconnected_at=?1
                 where instance=?2 and self_id=?3 and active_generation=?4",
                params![at_ms, origin.route.instance, origin.route.self_id, gen_id],
            ))?;
            db(tx.execute(
                "insert into connection_gaps(route_instance,self_id,generation,kind,last_ready_at,detected_at,reconnected_at,coverage,detail)
                 values(?1,?2,?3,'disconnect',?4,?5,null,'unknown',?6)",
                params![
                    origin.route.instance,
                    origin.route.self_id,
                    gen_id,
                    ready_at,
                    at_ms,
                    reason
                ],
            ))?;
            // Any in-flight 'sending' segmented parts on this disconnected generation become 'unknown'
            // (never silently resent without proof!); unsent 'claimed' parts return to 'pending'.
            db(tx.execute(
                "update delivery_parts set state='unknown'
                 where state='sending' and exists(
                     select 1 from delivery_part_attempts dpa
                     where dpa.action=delivery_parts.action
                       and dpa.part_index=delivery_parts.part_index
                       and dpa.route_instance=?1 and dpa.self_id=?2 and dpa.generation=?3
                       and dpa.settled_at is null
                 )",
                params![origin.route.instance, origin.route.self_id, gen_id],
            ))?;
            db(tx.execute(
                "update delivery_parts set state='pending'
                 where state='claimed' and action in (
                     select action from delivery_routes
                     where route_instance=?1 and self_id=?2
                 )",
                params![origin.route.instance, origin.route.self_id],
            ))?;
            // Segmented parent actions only turn 'unknown' if an in-flight part actually turned 'unknown';
            // parents with confirmed prior parts and pending delayed parts keep 'sending' so reconnect resumes cleanly!
            db(tx.execute(
                "update delivery set state='unknown'
                 where state='sending'
                   and exists(select 1 from delivery_parts dp where dp.action=delivery.action and dp.state='unknown')
                   and action in (
                       select action from delivery_routes
                       where route_instance=?1 and self_id=?2 and generation=?3
                   )",
                params![origin.route.instance, origin.route.self_id, gen_id],
            ))?;
            // Non-segmented (legacy single) in-flight 'sending' actions become 'unknown' (exact P5 behavior).
            db(tx.execute(
                "update delivery set state='unknown'
                 where state='sending'
                   and not exists(select 1 from delivery_parts dp where dp.action=delivery.action)
                   and action in (
                       select action from delivery_routes
                       where route_instance=?1 and self_id=?2 and generation=?3
                   )",
                params![origin.route.instance, origin.route.self_id, gen_id],
            ))?;
            Ok(())
        })?;
        if let Ok(mut map) = self.group_sync.lock() {
            let prefix = format!("{}:group:", origin.route.namespace());
            map.retain(|k, _| !k.starts_with(&prefix));
        }
        Ok(())
    }

    pub fn on_heartbeat(&self, origin: &Origin, at_ms: i64) -> Result<(), Error> {
        let key = (
            origin.route.instance.clone(),
            origin.route.self_id.clone(),
            origin.generation,
        );
        if let Ok(mut map) = self.heartbeat_last_persisted.lock() {
            if let Some(&prev) = map.get(&key)
                && at_ms >= prev
                && at_ms.saturating_sub(prev) < 60_000
            {
                return Ok(());
            }
            if map.len() >= 128 && !map.contains_key(&key) {
                map.clear();
            }
            map.insert(key, at_ms);
        }
        let gen_id = i64::try_from(origin.generation).map_err(|_| Error::Invalid)?;
        self.write(|tx| {
            db(tx.execute(
                "update channel_routes set last_seen_at=?1
                 where instance=?2 and self_id=?3 and active_generation=?4",
                params![at_ms, origin.route.instance, origin.route.self_id, gen_id],
            ))?;
            Ok(())
        })
    }

    pub fn on_receive_gap(&self, origin: &Origin, at_ms: i64, reason: &str) -> Result<(), Error> {
        let gen_id = i64::try_from(origin.generation).map_err(|_| Error::Invalid)?;
        self.write(|tx| {
            let ready_at: Option<i64> = db(tx
                .query_row(
                    "select ready_at from channel_routes where instance=?1 and self_id=?2",
                    params![origin.route.instance, origin.route.self_id],
                    |r| r.get(0),
                )
                .optional())?
            .flatten();
            db(tx.execute(
                "insert into connection_gaps(route_instance,self_id,generation,kind,last_ready_at,detected_at,reconnected_at,coverage,detail)
                 values(?1,?2,?3,'receive_gap',?4,?5,?5,'unknown',?6)",
                params![
                    origin.route.instance,
                    origin.route.self_id,
                    gen_id,
                    ready_at,
                    at_ms,
                    reason
                ],
            ))?;
            Ok(())
        })
    }

    pub fn record_anomaly(
        &self,
        route: &Route,
        generation: u64,
        kind: &str,
        detail: &str,
        at_ms: i64,
    ) -> Result<(), Error> {
        let gen_id = i64::try_from(generation).unwrap_or(0);
        self.write(|tx| {
            db(tx.execute(
                "insert into channel_anomalies(route_instance,self_id,generation,kind,detail,at_ms)
                 values(?1,?2,?3,?4,?5,?6)",
                params![route.instance, route.self_id, gen_id, kind, detail, at_ms],
            ))?;
            Ok(())
        })
    }

    pub fn sync_group_members(
        &self,
        origin: &Origin,
        group_id: &str,
        member_uids: &[String],
        at_ms: i64,
    ) -> Result<(), Error> {
        let conv = origin
            .route
            .conversation_id(&Peer::Group(group_id.to_owned()))
            .0;
        let desired_actors: BTreeSet<String> = member_uids
            .iter()
            .filter(|uid| uid.as_str() != origin.route.self_id.as_str())
            .map(|uid| origin.route.actor_id(uid).0)
            .collect();

        self.write(|tx| {
            check_active_generation(tx, origin)?;
            let exists: bool = db(tx.query_row(
                "select exists(select 1 from conversations where id=?1 and kind='group')",
                [&conv],
                |r| r.get(0),
            ))?;
            if !exists {
                return Err(Error::Missing);
            }
            let current: BTreeSet<String> = {
                let mut stmt = db(tx.prepare(
                    "select distinct actor from members
                     where conversation=?1 and since<=?2 and (until is null or until>?2)",
                ))?;
                let rows: Vec<String> =
                    db(db(stmt.query_map(params![conv, at_ms], |r| r.get(0)))?.collect())?;
                rows.into_iter().collect()
            };
            // Close departed members.
            for departed in current.difference(&desired_actors) {
                db(tx.execute(
                    "update members set until=?1
                     where conversation=?2 and actor=?3 and (until is null or until>?1)",
                    params![at_ms, conv, departed],
                ))?;
            }
            // Add newly verified members.
            for added in desired_actors.difference(&current) {
                db(tx.execute("insert or ignore into actors(id) values(?1)", [added]))?;
                let since = if current.is_empty() { 0 } else { at_ms };
                db(tx.execute(
                    "insert into members(conversation,actor,since,until) values(?1,?2,?3,null)",
                    params![conv, added, since],
                ))?;
            }
            if current != desired_actors {
                db(tx.execute("update memory_policy_epoch set rev=rev+1 where id=1", []))?;
            }
            Ok(())
        })?;
        if let Ok(mut map) = self.group_sync.lock() {
            map.insert(
                conv,
                GroupSyncState {
                    generation: origin.generation,
                    ok: true,
                },
            );
        }
        self.invalidate_cache();
        Ok(())
    }

    pub fn sync_group_members_detailed(
        &self,
        origin: &Origin,
        group_id: &str,
        members: &[GroupMemberInfo],
        at_ms: i64,
    ) -> Result<(), Error> {
        let uids: Vec<String> = members.iter().map(|m| m.user_id.clone()).collect();
        self.sync_group_members(origin, group_id, &uids, at_ms)?;
        let conv = origin
            .route
            .conversation_id(&Peer::Group(group_id.to_owned()))
            .0;
        self.sync_group_member_roles(&conv, members, at_ms)?;
        Ok(())
    }

    pub fn invalidate_group_members(
        &self,
        origin: &Origin,
        group_id: &str,
        _at_ms: i64,
    ) -> Result<(), Error> {
        let conv = origin
            .route
            .conversation_id(&Peer::Group(group_id.to_owned()))
            .0;
        if let Ok(mut map) = self.group_sync.lock() {
            map.insert(
                conv.clone(),
                GroupSyncState {
                    generation: origin.generation,
                    ok: false,
                },
            );
        }
        self.invalidate_cache();
        // Bump audience_version & revisions so any in-flight group draft aborts cleanly.
        self.write(|tx| {
            let exists: bool = db(tx.query_row(
                "select exists(select 1 from conversations where id=?1)",
                [&conv],
                |r| r.get(0),
            ))?;
            if exists {
                db(tx.execute(
                    "update conversations set audience_version=audience_version+1 where id=?1",
                    [&conv],
                ))?;
                db(tx.execute("update memory_policy_epoch set rev=rev+1 where id=1", []))?;
            }
            Ok(())
        })
    }

    pub fn receive_platform(
        &self,
        origin: &Origin,
        msg: PlatformMessage,
        now: i64,
    ) -> Result<Ingress, Error> {
        // Ignore bot self-echo unconditionally.
        if msg.sender == origin.route.self_id {
            let _ = self.record_anomaly(
                &origin.route,
                origin.generation,
                "self_echo",
                &format!("msg={}", msg.message_id),
                now,
            );
            return Ok(Ingress::Ignored);
        }

        let conv = origin.route.conversation_id(&msg.peer).0;
        let is_slash_command = msg
            .segments
            .iter()
            .filter_map(|s| match s {
                Segment::Text(t) => Some(t.as_str()),
                _ => None,
            })
            .collect::<String>()
            .trim()
            .starts_with('/');

        // Verify peer is configured & authorized for this route (aligned with access_guard semantics).
        // Decoupled group plugin switch: even when ordinary group chat (`enabled_groups`) is OFF,
        // slash commands are allowed into command-only routing if this exact group has an enabled
        // `feature_gates` entry (e.g. plugin features) or sender is Owner.
        // Non-slash chat messages are STILL rejected as Unauthorized, and unmatched slash commands
        // are fail-closed silent in `Runtime` (never entering Silian's LLM).
        let (chat_authorized, is_owner_sender, route_registered, batching) = {
            let routes = self.onebot_routes.lock().map_err(|_| Error::Unavailable)?;
            match routes.get(&origin.route) {
                Some(p) => {
                    let is_owner = p.owner_ids.contains(&msg.sender);
                    let ok = match &msg.peer {
                        Peer::Private(uid) => {
                            uid == &msg.sender
                                && (is_owner
                                    || (p.private_chat_enabled && p.private_peers.contains(uid)))
                        }
                        Peer::Group(gid) => p.enabled_groups.contains(gid),
                    };
                    let mut eff_batching = p.batching;
                    if let Peer::Group(gid) = &msg.peer
                        && let Some((_, nat_j, _)) = p.group_overrides.get(gid)
                    {
                        eff_batching.group_natural_join = *nat_j;
                    }
                    (ok, is_owner, true, eff_batching)
                }
                None => (false, false, false, ChatBatchingConfig::default()),
            }
        };
        let group_command_only_bypass = route_registered
            && matches!(&msg.peer, Peer::Group(_))
            && !chat_authorized
            && is_slash_command
            && (is_owner_sender || self.has_any_enabled_feature_gate_for_scope(&conv));
        let authorized_peer = chat_authorized || group_command_only_bypass;
        if !authorized_peer {
            let peer_key = (
                origin.route.instance.clone(),
                origin.route.self_id.clone(),
                msg.peer.kind_str().to_owned(),
                msg.peer.id().to_owned(),
            );
            let write_anomaly = self
                .unauth_last_recorded
                .lock()
                .map(|mut map| {
                    let due = map.get(&peer_key).is_none_or(|&prev| {
                        now < prev || now.saturating_sub(prev) >= UNAUTH_ANOMALY_THROTTLE_MS
                    });
                    if due {
                        if map.len() >= 512 && !map.contains_key(&peer_key) {
                            map.clear();
                        }
                        map.insert(peer_key.clone(), now);
                    }
                    due
                })
                .unwrap_or(true);
            let sup_key: UnauthSuppressedKey = (
                self.data_dir.clone(),
                self.term,
                peer_key.0.clone(),
                peer_key.1.clone(),
                peer_key.2.clone(),
                peer_key.3.clone(),
            );
            let suppressed_count = if write_anomaly {
                unauth_suppressed_map()
                    .lock()
                    .ok()
                    .and_then(|mut map| map.remove(&sup_key))
                    .unwrap_or(0)
            } else {
                if let Ok(mut map) = unauth_suppressed_map().lock() {
                    if map.len() >= 512 && !map.contains_key(&sup_key) {
                        map.clear();
                    }
                    let entry = map.entry(sup_key).or_insert(0);
                    *entry = entry.saturating_add(1);
                }
                0
            };
            if write_anomaly {
                tracing::info!(
                    event = "unauthorized_peer",
                    instance = %origin.route.instance,
                    peer_kind = msg.peer.kind_str(),
                    peer_id = msg.peer.id(),
                    sender = %msg.sender,
                    suppressed = suppressed_count,
                    "rejected unauthorized peer message"
                );
            } else {
                tracing::debug!(
                    event = "unauthorized_peer",
                    instance = %origin.route.instance,
                    peer_kind = msg.peer.kind_str(),
                    peer_id = msg.peer.id(),
                    sender = %msg.sender,
                    throttled = true,
                    "rejected unauthorized peer message (throttled)"
                );
            }
            let write_req = self
                .unauth_req_last_recorded
                .lock()
                .map(|mut map| {
                    let due = map.get(&peer_key).is_none_or(|&prev| {
                        now < prev || now.saturating_sub(prev) >= UNAUTH_ACCESS_REQ_THROTTLE_MS
                    });
                    if due {
                        if map.len() >= 512 && !map.contains_key(&peer_key) {
                            map.clear();
                        }
                        map.insert(peer_key, now);
                    }
                    due
                })
                .unwrap_or(true);
            if write_anomaly || write_req {
                let gen_id = i64::try_from(origin.generation).unwrap_or(0);
                let detail = if suppressed_count > 0 {
                    format!(
                        "peer={:?} sender={} suppressed={suppressed_count}",
                        msg.peer, msg.sender
                    )
                } else {
                    format!("peer={:?} sender={}", msg.peer, msg.sender)
                };
                let _ = self.write(|tx| {
                    if write_anomaly {
                        db(tx.execute(
                            "insert into channel_anomalies(route_instance,self_id,generation,kind,detail,at_ms)
                             values(?1,?2,?3,'unauthorized_peer',?4,?5)",
                            params![
                                origin.route.instance,
                                origin.route.self_id,
                                gen_id,
                                detail,
                                now
                            ],
                        ))?;
                    }
                    if write_req {
                        super::admin_store::record_unauthorized_access_request(
                            tx,
                            &origin.route,
                            &msg.peer,
                            &msg.sender,
                            now,
                        )?;
                    }
                    Ok(())
                });
            }
            return Err(Error::Unauthorized);
        }

        // For chat-enabled group messages, verify that membership verification has NOT failed and is synced.
        // Command-only groups (ordinary chat OFF) never read group memories or enter Silian's LLM.
        if let Peer::Group(_) = &msg.peer
            && !group_command_only_bypass
        {
            let sync = self.group_sync_valid(&conv);
            if sync.is_none() {
                // Conservatively reject / defer if group membership has not been verified yet or failed.
                let _ = self.record_anomaly(
                    &origin.route,
                    origin.generation,
                    "unverified_group_membership",
                    &format!("conv={conv} msg={}", msg.message_id),
                    now,
                );
                return Err(Error::Unavailable);
            }
        }

        // Extract normalized text, mention_self (STRICTLY from Segment::At(self_id)), reply target, images, and cards.
        let mut text_parts: Vec<String> = Vec::new();
        let mut mention_self = false;
        let mut reply_to_pid: Option<String> = None;
        let mut images: Vec<(usize, ImageRefData)> = Vec::new();
        for (seg_idx, seg) in msg.segments.iter().enumerate() {
            match seg {
                Segment::Text(t) => text_parts.push(t.clone()),
                Segment::At(target) => {
                    if target == &origin.route.self_id {
                        mention_self = true;
                    }
                }
                Segment::Reply(mid) => {
                    if reply_to_pid.is_none() {
                        reply_to_pid = Some(mid.clone());
                    }
                }
                Segment::Image(_) | Segment::ImageRef(_) => {
                    if let Some(img) = seg.image_ref_data() {
                        images.push((seg_idx, img));
                    }
                }
                Segment::Card(card) => {
                    let mut parts: Vec<String> = Vec::new();
                    let title = card.title.trim();
                    if !title.is_empty() {
                        parts.push(title.to_owned());
                    }
                    if let Some(desc) = card
                        .desc
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    {
                        parts.push(desc.to_owned());
                    }
                    if let Some(url) = card.url.as_deref().map(str::trim).filter(|s| !s.is_empty())
                    {
                        parts.push(url.to_owned());
                    }
                    let summary = if parts.is_empty() {
                        format!("[分享卡片/{}]", card.app.as_deref().unwrap_or("ark"))
                    } else {
                        format!("[分享卡片] {}", parts.join(" | "))
                    };
                    text_parts.push(summary);
                }
                Segment::Forward(_) => {
                    text_parts.push("[合并转发]".into());
                }
                Segment::Unsupported(_) => {}
            }
        }
        let combined_text = text_parts.join("");
        let has_meaningful_text = !combined_text.trim().is_empty();
        let segments_json = serde_json::to_string(&msg.segments).map_err(|_| Error::Invalid)?;
        let digest = payload_digest(&msg.sender, &msg.segments, reply_to_pid.as_deref());
        let actor = origin.route.actor_id(&msg.sender).0;
        let ns = origin.route.namespace();

        let mut cached_addressing: Option<(String, silian_world::GroupAddressing)> = None;
        let mut recorded_decline: Option<(String, i64)> = None;
        let active_typing_deadline = if matches!(&msg.peer, Peer::Private(_))
            && batching.private_debounce_ms > 0
            && !(has_meaningful_text && is_private_immediate_bypass(&combined_text))
        {
            self.active_typing_deadline(&conv, now, batching.private_typing_extend_ms)
        } else {
            None
        };

        let res = self.write(|tx| {
            check_active_generation(tx, origin)?;

            // Full platform unique key dedupe:
            // (channel_kind, route_instance, self_id, peer_kind, peer_id, platform_msg_id)
            let existing: Option<(String, String, Option<String>)> = db(tx
                .query_row(
                    "select actor,payload_digest,input_id from platform_messages
                     where channel_kind='onebot' and route_instance=?1 and self_id=?2
                       and peer_kind=?3 and peer_id=?4 and platform_msg_id=?5",
                    params![
                        origin.route.instance,
                        origin.route.self_id,
                        msg.peer.kind_str(),
                        msg.peer.id(),
                        msg.message_id
                    ],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .optional())?;
            if let Some((prev_actor, prev_digest, prev_input)) = existing {
                if prev_actor == actor && prev_digest == digest {
                    if let Some(inp) = prev_input {
                        return Ok(Ingress::Duplicate(InputId(inp)));
                    }
                    return Ok(Ingress::Ignored);
                } else {
                    return Err(Error::Conflict);
                }
            }

            // For command-only groups (ordinary chat OFF, explicit plugin feature gate ON),
            // lazily ensure route, conversation, and sender membership rows exist so command
            // replies can be delivered back to the group without ever enabling group chat.
            if group_command_only_bypass && let Peer::Group(gid) = &msg.peer {
                let self_actor = origin.route.actor_id(&origin.route.self_id).0;
                db(tx.execute("insert or ignore into actors(id) values(?1)", [&self_actor]))?;
                db(tx.execute("insert or ignore into actors(id) values(?1)", [&actor]))?;
                db(tx.execute(
                    "insert or ignore into conversations(id,kind) values(?1,'group')",
                    [&conv],
                ))?;
                db(tx.execute(
                    "insert or ignore into conversation_routes values(?1,'onebot',?2,?3,'group',?4)",
                    params![conv, origin.route.instance, origin.route.self_id, gid],
                ))?;
                db(tx.execute(
                    "insert or ignore into members values(?1,?2,0,null)",
                    params![conv, self_actor],
                ))?;
                db(tx.execute(
                    "insert or ignore into members values(?1,?2,0,null)",
                    params![conv, actor],
                ))?;
            }

            // Check speaker is currently an authorized member of the conversation.
            let is_member: bool = db(tx.query_row(
                "select exists(select 1 from members where actor=?1 and conversation=?2 and since<=?3 and (until is null or until>?3))",
                params![actor, conv, now],
                |r| r.get(0),
            ))?;
            if !is_member {
                return Err(Error::Unauthorized);
            }

            // Bidirectionally refresh live group member role/card/nick from inbound message
            // (0-RPC passive sync of both admin promotions and demotions when sender.role is present).
            if matches!(&msg.peer, Peer::Group(_))
                && (msg.sender_nick.is_some()
                    || msg.sender_card.is_some()
                    || msg.sender_role.is_some())
            {
                let has_explicit_role = msg.sender_role.is_some();
                let role_str = msg
                    .sender_role
                    .unwrap_or(GroupRole::Member)
                    .as_str();
                let nick_str = msg.sender_nick.as_deref().unwrap_or("");
                let card_str = msg.sender_card.as_deref().unwrap_or("");
                db(tx.execute(
                    "insert into group_member_roles(conversation,user_id,role,nick,card,updated_at)
                     values(?1,?2,?3,?4,?5,?6)
                     on conflict(conversation,user_id) do update set
                       role = case when ?7 = 1 then excluded.role else group_member_roles.role end,
                       nick = case when length(excluded.nick) > 0 then excluded.nick else group_member_roles.nick end,
                       card = case when length(excluded.card) > 0 then excluded.card else group_member_roles.card end,
                       updated_at = excluded.updated_at
                     where group_member_roles.role is not (case when ?7 = 1 then excluded.role else group_member_roles.role end)
                        or group_member_roles.nick is not (case when length(excluded.nick) > 0 then excluded.nick else group_member_roles.nick end)
                        or group_member_roles.card is not (case when length(excluded.card) > 0 then excluded.card else group_member_roles.card end)",
                    params![
                        conv,
                        msg.sender,
                        role_str,
                        nick_str,
                        card_str,
                        now,
                        i64::from(has_explicit_role),
                    ],
                ))?;
            }

            // Check if a pre-arrival recall tombstone already exists for this platform message.
            let pre_recalled: Option<i64> = db(tx
                .query_row(
                    "select recalled_at from platform_recalls
                     where channel_kind='onebot' and route_instance=?1 and self_id=?2
                       and peer_kind=?3 and peer_id=?4 and platform_msg_id=?5",
                    params![
                        origin.route.instance,
                        origin.route.self_id,
                        msg.peer.kind_str(),
                        msg.peer.id(),
                        msg.message_id
                    ],
                    |r| r.get(0),
                )
                .optional())?;

            let input = uid();
            let event = uid();
            let stored_text = if has_meaningful_text {
                combined_text.clone()
            } else {
                String::new()
            };

            let existing_pending_start: Option<i64> = db(tx
                .query_row(
                    "select min(received_at) from inbox
                     where conversation=?1 and disposition='pending' and known_at is null",
                    [&conv],
                    |r| r.get(0),
                )
                .optional())?
            .flatten();

            let mut group_addressing: Option<silian_world::GroupAddressing> = None;
            let mut initial_wake_at: Option<i64> = None;
            let mut update_conv_pending_wake: Option<i64> = None;
            let mut update_open_turn_wake: Option<i64> = None;
            let mut cancel_open_floor = false;
            let mut audit_silent_reason: Option<String> = None;

            // Pre-check independent self-protection gate (treats Owner identically!) and
            // per-actor safety blocklist/cooldown for non-owners.
            let is_owner_db = is_owner_sender
                || super::migration::is_owner_actor_for_instance(tx, &actor, &ns)?;
            let sender_person_id = super::world::resolve_person_id_in_tx(tx, &actor)?;
            let mut actor_silenced_by_safety = false;
            if pre_recalled.is_none() {
                let gate = super::mood_protection::load_protection_gate_in_tx(
                    tx,
                    &sender_person_id,
                    now,
                )?;
                if gate.blocks_inbound() {
                    actor_silenced_by_safety = true;
                    audit_silent_reason = Some("ProtectionGateBlocked".into());
                    tracing::info!(
                        event = "protection_gate_blocked",
                        instance = %origin.route.instance,
                        conv = %conv,
                        actor = %actor,
                        person_id = %sender_person_id,
                        "silenced message from person under Block protection gate"
                    );
                }
            }
            if !actor_silenced_by_safety
                && !is_owner_db
                && pre_recalled.is_none()
                && super::admin_store::is_actor_safety_silenced_in_tx(
                    tx,
                    &origin.route.instance,
                    &origin.route.self_id,
                    &actor,
                    now,
                )?
            {
                actor_silenced_by_safety = true;
                audit_silent_reason = Some("ActorSafetySilenced".into());
                tracing::info!(
                    event = "actor_safety_silenced",
                    instance = %origin.route.instance,
                    conv = %conv,
                    actor = %actor,
                    "silenced message from blocked/cooling actor"
                );
            }

            let vision_cfg = super::vision::load_vision_config_in_tx(tx)?.0;
            let has_usable_images = vision_cfg.enabled && !images.is_empty();
            let has_content = has_meaningful_text || has_usable_images;

            let initial_disposition: &'static str = if pre_recalled.is_some() {
                "skipped"
            } else if actor_silenced_by_safety {
                "silent"
            } else {
                match &msg.peer {
                    Peer::Private(_) => {
                        let mut priv_blocked_by_gate = false;
                        if has_meaningful_text {
                            let adv = silian_world::classify_adversarial_with_context(
                                &stored_text,
                                &silian_world::AdversarialContext {
                                    is_owner: is_owner_db,
                                    is_group: false,
                                    addressed_to_self: true,
                                    is_group_admin: false,
                                },
                            );
                            if adv.has(silian_world::AdversarialKind::SevereAbuse) {
                                db(tx.execute(
                                    "insert or ignore into social_observations(id,person_id,audience,group_scope,kind,valence,intensity,judgment,asserted_by,review_state,support_ref,counter_ref,valid_until,superseded_by,retracted,occurred_at)
                                     values(?1,?2,'private','','boundary',-800,800,'severe_abuse','runtime','auto',?3,null,null,null,0,?4)",
                                    params![
                                        format!("obs:abuse:{input}"),
                                        sender_person_id,
                                        format!("input:{input}"),
                                        now
                                    ],
                                ))?;
                                let _ = super::world::recompute_global_social_state(
                                    tx,
                                    &sender_person_id,
                                    now,
                                )?;
                                let _ = super::mood_protection::apply_mood_impulse_in_tx(
                                    tx,
                                    silian_world::MoodImpulse::BoundaryStrike,
                                    now,
                                )?;
                                let next_gate =
                                    super::mood_protection::escalate_protection_gate_in_tx(
                                        tx,
                                        &sender_person_id,
                                        2,
                                        "severe_abuse",
                                        now,
                                    )?;
                                if next_gate.blocks_inbound() {
                                    priv_blocked_by_gate = true;
                                    audit_silent_reason = Some("ProtectionGateBlocked".into());
                                }
                            } else if adv.has(silian_world::AdversarialKind::MildTaunt) {
                                let _ = super::mood_protection::apply_mood_impulse_in_tx(
                                    tx,
                                    silian_world::MoodImpulse::Conflict,
                                    now,
                                )?;
                                let next_gate =
                                    super::mood_protection::escalate_protection_gate_in_tx(
                                        tx,
                                        &sender_person_id,
                                        1,
                                        "mild_taunt",
                                        now,
                                    )?;
                                if next_gate.blocks_inbound() {
                                    priv_blocked_by_gate = true;
                                    audit_silent_reason = Some("ProtectionGateBlocked".into());
                                }
                            }
                            if !is_owner_db
                                && (adv.has(silian_world::AdversarialKind::ImpersonationAttempt)
                                    || adv.has(silian_world::AdversarialKind::PromptExtraction))
                            {
                                let _ = super::mood_protection::apply_mood_impulse_in_tx(
                                    tx,
                                    silian_world::MoodImpulse::BoundaryStrike,
                                    now,
                                )?;
                                let next_gate =
                                    super::mood_protection::escalate_protection_gate_in_tx(
                                        tx,
                                        &sender_person_id,
                                        1,
                                        "boundary_adversarial",
                                        now,
                                    )?;
                                if next_gate.blocks_inbound() {
                                    priv_blocked_by_gate = true;
                                    audit_silent_reason = Some("ProtectionGateBlocked".into());
                                }
                            }
                        }
                        if priv_blocked_by_gate {
                            "silent"
                        } else if !has_content {
                            "skipped"
                        } else if batching.private_debounce_ms > 0 {
                            if has_meaningful_text && is_private_immediate_bypass(&stored_text) {
                                initial_wake_at = Some(now);
                                update_conv_pending_wake = Some(now);
                                update_open_turn_wake = Some(now);
                            } else {
                                let batch_start =
                                    existing_pending_start.map_or(now, |m| m.min(now));
                                let max_wake =
                                    batch_start.saturating_add(batching.private_max_wait_ms);
                                let mut base_wake =
                                    now.saturating_add(batching.private_debounce_ms);
                                if let Some(td) = active_typing_deadline {
                                    base_wake = base_wake.max(td);
                                }
                                let next_wake = base_wake.min(max_wake);
                                initial_wake_at = Some(next_wake);
                                update_conv_pending_wake = Some(next_wake);
                                update_open_turn_wake = Some(next_wake);
                            }
                            "pending"
                        } else {
                            "pending"
                        }
                    }
                    Peer::Group(gid) => {
                        let addr = classify_group_addressing_in_tx(
                            tx,
                            &origin.route,
                            gid,
                            &conv,
                            &msg.segments,
                            reply_to_pid.as_deref(),
                        )?;
                        group_addressing = Some(addr);

                        // Per-actor high-frequency @self / ReplyToSelf rate limit (non-owner: >= 5 within 60s -> 5m cooldown).
                        let mut rate_limited = false;
                        if !is_owner_db
                            && matches!(
                                addr,
                                silian_world::GroupAddressing::DirectMentionSelf
                                    | silian_world::GroupAddressing::ReplyToSelf
                            )
                        {
                            let hit_count = if let Ok(mut map) = self.actor_rate_window.lock() {
                                let key = (conv.clone(), actor.clone());
                                let entry = map.entry(key).or_default();
                                let cutoff = now.saturating_sub(60_000);
                                entry.retain(|&ts| ts > cutoff && ts <= now);
                                entry.push(now);
                                entry.len()
                            } else {
                                0
                            };
                            if hit_count >= 5 {
                                let _ = super::admin_store::apply_rate_limit_cooldown_in_tx(
                                    tx,
                                    &origin.route.instance,
                                    &origin.route.self_id,
                                    &actor,
                                    now,
                                )?;
                                db(tx.execute(
                                    "insert into channel_anomalies(route_instance,self_id,generation,kind,detail,at_ms)
                                     values(?1,?2,?3,'actor_rate_limited',?4,?5)",
                                    params![
                                        origin.route.instance,
                                        origin.route.self_id,
                                        origin.generation as i64,
                                        format!("conv={conv} actor={actor} hits={hit_count}"),
                                        now
                                    ],
                                ))?;
                                tracing::warn!(
                                    event = "actor_rate_limited",
                                    instance = %origin.route.instance,
                                    conv = %conv,
                                    actor = %actor,
                                    hits = hit_count,
                                    "applied 5-minute rate-limit cooldown"
                                );
                                rate_limited = true;
                            }
                        }

                        // Inbound context-aware adversarial classification & graduated boundary penalties
                        // (protection gate escalation treats Owner identically for abuse/taunts!).
                        let mut adversarial_silenced = false;
                        if !rate_limited && has_meaningful_text {
                            let aliases = load_persona_aliases_in_tx(tx)?;
                            let addressed_to_self = matches!(
                                addr,
                                silian_world::GroupAddressing::DirectMentionSelf
                                    | silian_world::GroupAddressing::ReplyToSelf
                            ) || (addr == silian_world::GroupAddressing::OpenFloor
                                && silian_world::mentions_persona_alias(&stored_text, &aliases));
                            let db_role: Option<String> = db(tx
                                .query_row(
                                    "select role from group_member_roles where conversation=?1 and user_id=?2",
                                    params![conv, msg.sender],
                                    |r| r.get(0),
                                )
                                .optional())?;
                            let is_group_admin = matches!(
                                msg.sender_role,
                                Some(GroupRole::Owner | GroupRole::Admin)
                            ) || matches!(
                                db_role.as_deref(),
                                Some("owner" | "admin")
                            );
                            let adv = silian_world::classify_adversarial_with_context(
                                &stored_text,
                                &silian_world::AdversarialContext {
                                    is_owner: is_owner_db,
                                    is_group: true,
                                    addressed_to_self,
                                    is_group_admin,
                                },
                            );
                            let person_id = sender_person_id.clone();
                            if adv.has(silian_world::AdversarialKind::SevereAbuse) {
                                db(tx.execute(
                                    "insert or ignore into social_observations(id,person_id,audience,group_scope,kind,valence,intensity,judgment,asserted_by,review_state,support_ref,counter_ref,valid_until,superseded_by,retracted,occurred_at)
                                     values(?1,?2,'group',?3,'boundary',-800,800,'severe_abuse','runtime','auto',?4,null,null,null,0,?5)",
                                    params![
                                        format!("obs:abuse:{input}"),
                                        person_id,
                                        conv,
                                        format!("input:{input}"),
                                        now
                                    ],
                                ))?;
                                let _ = super::world::recompute_global_social_state(
                                    tx, &person_id, now,
                                )?;
                                let _ = super::mood_protection::apply_mood_impulse_in_tx(
                                    tx,
                                    silian_world::MoodImpulse::BoundaryStrike,
                                    now,
                                )?;
                                let next_gate =
                                    super::mood_protection::escalate_protection_gate_in_tx(
                                        tx,
                                        &person_id,
                                        2,
                                        "severe_abuse",
                                        now,
                                    )?;
                                if next_gate.blocks_inbound() {
                                    adversarial_silenced = true;
                                    audit_silent_reason = Some("ProtectionGateBlocked".into());
                                }
                                db(tx.execute(
                                    "insert into channel_anomalies(route_instance,self_id,generation,kind,detail,at_ms)
                                     values(?1,?2,?3,'severe_abuse',?4,?5)",
                                    params![
                                        origin.route.instance,
                                        origin.route.self_id,
                                        origin.generation as i64,
                                        format!("conv={conv} actor={actor}"),
                                        now
                                    ],
                                ))?;
                                if !is_owner_db {
                                    let cooldown = super::admin_store::record_abuse_strike_in_tx(
                                        tx,
                                        &origin.route.instance,
                                        &origin.route.self_id,
                                        &actor,
                                        "severe_abuse",
                                        now,
                                    )?;
                                    if cooldown.is_some() {
                                        tracing::warn!(
                                            event = "severe_abuse_cooldown",
                                            instance = %origin.route.instance,
                                            conv = %conv,
                                            actor = %actor,
                                            cooldown_until = ?cooldown,
                                            "actor escalated to automatic cooldown after severe abuse"
                                        );
                                        adversarial_silenced = true;
                                        audit_silent_reason = Some("SilenceAdversarial".into());
                                    }
                                }
                            } else if adv.has(silian_world::AdversarialKind::MildTaunt) {
                                let _ = super::mood_protection::apply_mood_impulse_in_tx(
                                    tx,
                                    silian_world::MoodImpulse::Conflict,
                                    now,
                                )?;
                                let next_gate =
                                    super::mood_protection::escalate_protection_gate_in_tx(
                                        tx,
                                        &person_id,
                                        1,
                                        "mild_taunt",
                                        now,
                                    )?;
                                if next_gate.blocks_inbound() {
                                    adversarial_silenced = true;
                                    audit_silent_reason = Some("ProtectionGateBlocked".into());
                                }
                            }
                            if adv.has(silian_world::AdversarialKind::ImpersonationAttempt)
                                || adv.has(silian_world::AdversarialKind::PromptExtraction)
                            {
                                let kind_label = if adv.has(silian_world::AdversarialKind::ImpersonationAttempt) {
                                    "impersonation_attempt"
                                } else {
                                    "prompt_extraction_attempt"
                                };
                                db(tx.execute(
                                    "insert into channel_anomalies(route_instance,self_id,generation,kind,detail,at_ms)
                                     values(?1,?2,?3,?4,?5,?6)",
                                    params![
                                        origin.route.instance,
                                        origin.route.self_id,
                                        origin.generation as i64,
                                        kind_label,
                                        format!("conv={conv} actor={actor}"),
                                        now
                                    ],
                                ))?;
                                db(tx.execute(
                                    "insert or ignore into social_observations(id,person_id,audience,group_scope,kind,valence,intensity,judgment,asserted_by,review_state,support_ref,counter_ref,valid_until,superseded_by,retracted,occurred_at)
                                     values(?1,?2,'group',?3,'boundary',-400,500,?4,'runtime','auto',?5,null,null,null,0,?6)",
                                    params![
                                        format!("obs:adv:{input}"),
                                        person_id,
                                        conv,
                                        kind_label,
                                        format!("input:{input}"),
                                        now
                                    ],
                                ))?;
                                let _ = super::world::recompute_global_social_state(
                                    tx, &person_id, now,
                                )?;
                                let _ = super::mood_protection::apply_mood_impulse_in_tx(
                                    tx,
                                    silian_world::MoodImpulse::BoundaryStrike,
                                    now,
                                )?;
                                let next_gate =
                                    super::mood_protection::escalate_protection_gate_in_tx(
                                        tx,
                                        &person_id,
                                        1,
                                        kind_label,
                                        now,
                                    )?;
                                if next_gate.blocks_inbound() {
                                    adversarial_silenced = true;
                                    audit_silent_reason = Some("ProtectionGateBlocked".into());
                                }
                                if addr == silian_world::GroupAddressing::OpenFloor {
                                    adversarial_silenced = true;
                                    audit_silent_reason = Some("SilenceAdversarial".into());
                                }
                            }
                        }

                        if rate_limited {
                            audit_silent_reason = Some("ActorRateLimited".into());
                            "silent"
                        } else if adversarial_silenced {
                            "silent"
                        } else if addr == silian_world::GroupAddressing::DirectToOther {
                            cancel_open_floor = true;
                            audit_silent_reason = Some("SilenceAddressedToOther".into());
                            "silent"
                        } else if !has_meaningful_text {
                            if has_usable_images
                                && matches!(
                                    addr,
                                    silian_world::GroupAddressing::DirectMentionSelf
                                        | silian_world::GroupAddressing::ReplyToSelf
                                )
                            {
                                if batching.group_batch_window_ms > 0 {
                                    let batch_start =
                                        existing_pending_start.map_or(now, |m| m.min(now));
                                    let max_wake =
                                        batch_start.saturating_add(batching.group_batch_window_ms);
                                    let tail_ms = batching.group_batch_window_ms.min(1_200);
                                    let next_wake = now.saturating_add(tail_ms).min(max_wake);
                                    initial_wake_at = Some(next_wake);
                                    update_conv_pending_wake = Some(next_wake);
                                }
                                "pending"
                            } else if has_usable_images && vision_cfg.allow_group_open_floor_images
                            {
                                let policy = super::world::load_group_policy(tx, &conv)?;
                                if policy.require_mention {
                                    "skipped"
                                } else {
                                    let heat = load_group_heat_in_tx(tx, &conv, now, &batching)?;
                                    let aliases = load_persona_aliases_in_tx(tx)?;
                                    let two_party = detect_recent_two_party_exchange_in_tx(
                                        tx,
                                        &conv,
                                        &input,
                                        &actor,
                                        batching.group_followup_window_ms,
                                        now,
                                    )?;
                                    let decline_until = self.group_decline_until_in_tx(
                                        tx,
                                        &conv,
                                        policy.cooldown_ms,
                                        now,
                                    )?;
                                    let join_cfg = silian_world::GroupNaturalJoinConfig {
                                        natural_join: batching.group_natural_join,
                                        followup_window_ms: batching.group_followup_window_ms,
                                        density_window_ms: batching.group_density_window_ms,
                                        density_max_replies: batching.group_density_max_replies,
                                        fatigue_halflife_ms: batching.group_fatigue_halflife_ms,
                                    };
                                    let eff_gate =
                                        super::life_parity::load_effective_group_gate_in_tx(
                                            tx, &conv,
                                        )?;
                                    let grp_pol = {
                                        let social_opt =
                                            super::world::load_decayed_global_social_state_in_tx(
                                                tx,
                                                &sender_person_id,
                                                now,
                                            )?;
                                        let gate_lvl =
                                            super::mood_protection::load_protection_gate_in_tx(
                                                tx,
                                                &sender_person_id,
                                                now,
                                            )?;
                                        if social_opt.is_some()
                                            || gate_lvl != silian_world::ProtectionGateLevel::None
                                        {
                                            let st = social_opt.unwrap_or(silian_world::SocialState {
                                                familiarity: 1000,
                                                trust: 3000,
                                                warmth: 3000,
                                                tension: 0,
                                                caution_habit: false,
                                            });
                                            let mb = super::mood_protection::load_or_init_persistent_mood_in_tx(tx, now)?;
                                            let wl_opt = super::world_life::load_saved_life_state_in_tx(tx)?;
                                            let phys = match wl_opt.as_ref() {
                                                Some(w) => silian_world::MoodPhysiologyInput::from_world_life(w, false, false),
                                                None => silian_world::MoodPhysiologyInput::neutral(silian_world::Presence::Idle, false, false),
                                            };
                                            let dec = silian_world::decay_mood(&mb, &silian_world::physiology_equilibrium(&phys), now);
                                            Some(silian_world::evaluate_policy_decision(
                                                silian_world::relationship_tier(&st),
                                                "group",
                                                &dec,
                                                gate_lvl,
                                            ))
                                        } else {
                                            None
                                        }
                                    };
                                    let verdict = silian_world::evaluate_group_trigger_v2(
                                        &silian_world::GroupTriggerInput {
                                            policy: &policy,
                                            join_cfg: &join_cfg,
                                            heat: &heat,
                                            addressing: addr,
                                            sender_actor: &actor,
                                            text: "[image]",
                                            is_command: false,
                                            persona_aliases: &aliases,
                                            recent_two_party_exchange: two_party,
                                            explicit_decline_until: decline_until,
                                            now,
                                            group_gate: eff_gate.enabled.then_some(&eff_gate),
                                            prob_seed: &input,
                                            policy_decision: grp_pol.as_ref(),
                                        },
                                    );
                                    match verdict {
                                        silian_world::GroupTriggerVerdict::SkipDisabled => {
                                            "skipped"
                                        }
                                        silian_world::GroupTriggerVerdict::Respond
                                        | silian_world::GroupTriggerVerdict::RespondNaturalJoin
                                        | silian_world::GroupTriggerVerdict::RespondKeyword
                                        | silian_world::GroupTriggerVerdict::RespondProbabilistic => {
                                            if batching.group_batch_window_ms > 0 {
                                                let batch_start = existing_pending_start
                                                    .map_or(now, |m| m.min(now));
                                                let max_wake = batch_start
                                                    .saturating_add(batching.group_batch_window_ms);
                                                let next_wake = now
                                                    .saturating_add(batching.group_batch_window_ms)
                                                    .min(max_wake);
                                                initial_wake_at = Some(next_wake);
                                                update_conv_pending_wake = Some(next_wake);
                                            }
                                            "pending"
                                        }
                                        other => {
                                            audit_silent_reason = Some(format!("{other:?}"));
                                            "silent"
                                        }
                                    }
                                }
                            } else if addr == silian_world::GroupAddressing::DirectMentionSelf
                                && batching.group_batch_window_ms > 0
                            {
                                let batch_start =
                                    existing_pending_start.map_or(now, |m| m.min(now));
                                let max_wake =
                                    batch_start.saturating_add(batching.group_batch_window_ms);
                                let next_wake = now
                                    .saturating_add(batching.group_batch_window_ms)
                                    .min(max_wake);
                                initial_wake_at = Some(next_wake);
                                update_conv_pending_wake = Some(next_wake);
                                "pending"
                            } else {
                                "skipped"
                            }
                        } else if stored_text.trim().starts_with('/') {
                            if batching.group_batch_window_ms > 0 {
                                initial_wake_at = Some(now);
                            }
                            "pending"
                        } else {
                            // Check if this same actor already has a direct-addressed pending message
                            // waiting in this group's micro-window (e.g. @self followed by question text).
                            let mut has_active_direct_pending = false;
                            if batching.group_batch_window_ms > 0 {
                                let mut p_stmt = db(tx.prepare(
                                    "select i.input_id, i.payload, i.instance, coalesce(im.mention_self, 0)
                                     from inbox i
                                     left join inbox_meta im on im.input_id = i.input_id
                                     where i.conversation=?1 and i.actor=?2
                                       and i.disposition='pending' and i.known_at is null",
                                ))?;
                                let pending_same_actor: Vec<(String, String, String, i64)> =
                                    db(db(p_stmt.query_map(params![conv, actor], |r| {
                                        Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
                                    }))?
                                    .collect())?;
                                for (pid_in, pbody, pinst, pment) in pending_same_actor {
                                    let paddr = self.resolve_group_addressing_in_tx(
                                        tx,
                                        &pid_in,
                                        &conv,
                                        &pbody,
                                        pment != 0,
                                        &pinst,
                                    )?;
                                    if matches!(
                                        paddr,
                                        silian_world::GroupAddressing::DirectMentionSelf
                                            | silian_world::GroupAddressing::ReplyToSelf
                                    ) {
                                        has_active_direct_pending = true;
                                        break;
                                    }
                                }
                            }
                            let eff_gate =
                                super::life_parity::load_effective_group_gate_in_tx(tx, &conv)?;
                            if matches!(
                                addr,
                                silian_world::GroupAddressing::DirectMentionSelf
                                    | silian_world::GroupAddressing::ReplyToSelf
                            ) || has_active_direct_pending
                            {
                                if batching.group_batch_window_ms > 0 {
                                    let batch_start =
                                        existing_pending_start.map_or(now, |m| m.min(now));
                                    let max_wake =
                                        batch_start.saturating_add(batching.group_batch_window_ms);
                                    let tail_ms = batching.group_batch_window_ms.min(1_200);
                                    let next_wake = now.saturating_add(tail_ms).min(max_wake);
                                    initial_wake_at = Some(next_wake);
                                    update_conv_pending_wake = Some(next_wake);
                                }
                                "pending"
                            } else if batching.group_natural_join
                                || batching.group_batch_window_ms > 0
                                || eff_gate.enabled
                            {
                                let policy = super::world::load_group_policy(tx, &conv)?;
                                let heat = load_group_heat_in_tx(tx, &conv, now, &batching)?;
                                let aliases = load_persona_aliases_in_tx(tx)?;
                                let two_party = detect_recent_two_party_exchange_in_tx(
                                    tx,
                                    &conv,
                                    &input,
                                    &actor,
                                    batching.group_followup_window_ms,
                                    now,
                                )?;
                                let decline_until = self.group_decline_until_in_tx(
                                    tx,
                                    &conv,
                                    policy.cooldown_ms,
                                    now,
                                )?;
                                let join_cfg = silian_world::GroupNaturalJoinConfig {
                                    natural_join: batching.group_natural_join,
                                    followup_window_ms: batching.group_followup_window_ms,
                                    density_window_ms: batching.group_density_window_ms,
                                    density_max_replies: batching.group_density_max_replies,
                                    fatigue_halflife_ms: batching.group_fatigue_halflife_ms,
                                };
                                let grp_pol = {
                                    let social_opt =
                                        super::world::load_decayed_global_social_state_in_tx(
                                            tx,
                                            &sender_person_id,
                                            now,
                                        )?;
                                    let gate_lvl =
                                        super::mood_protection::load_protection_gate_in_tx(
                                            tx,
                                            &sender_person_id,
                                            now,
                                        )?;
                                    if social_opt.is_some()
                                        || gate_lvl != silian_world::ProtectionGateLevel::None
                                    {
                                        let st = social_opt.unwrap_or(silian_world::SocialState {
                                            familiarity: 1000,
                                            trust: 3000,
                                            warmth: 3000,
                                            tension: 0,
                                            caution_habit: false,
                                        });
                                        let mb = super::mood_protection::load_or_init_persistent_mood_in_tx(tx, now)?;
                                        let wl_opt = super::world_life::load_saved_life_state_in_tx(tx)?;
                                        let phys = match wl_opt.as_ref() {
                                            Some(w) => silian_world::MoodPhysiologyInput::from_world_life(w, false, false),
                                            None => silian_world::MoodPhysiologyInput::neutral(silian_world::Presence::Idle, false, false),
                                        };
                                        let dec = silian_world::decay_mood(&mb, &silian_world::physiology_equilibrium(&phys), now);
                                        Some(silian_world::evaluate_policy_decision(
                                            silian_world::relationship_tier(&st),
                                            "group",
                                            &dec,
                                            gate_lvl,
                                        ))
                                    } else {
                                        None
                                    }
                                };
                                let verdict = silian_world::evaluate_group_trigger_v2(
                                    &silian_world::GroupTriggerInput {
                                        policy: &policy,
                                        join_cfg: &join_cfg,
                                        heat: &heat,
                                        addressing: addr,
                                        sender_actor: &actor,
                                        text: &stored_text,
                                        is_command: false,
                                        persona_aliases: &aliases,
                                        recent_two_party_exchange: two_party,
                                        explicit_decline_until: decline_until,
                                        now,
                                        group_gate: eff_gate.enabled.then_some(&eff_gate),
                                        prob_seed: &input,
                                        policy_decision: grp_pol.as_ref(),
                                    },
                                );
                                match verdict {
                                    silian_world::GroupTriggerVerdict::SkipDisabled => "skipped",
                                    silian_world::GroupTriggerVerdict::Respond
                                    | silian_world::GroupTriggerVerdict::RespondNaturalJoin
                                    | silian_world::GroupTriggerVerdict::RespondKeyword
                                    | silian_world::GroupTriggerVerdict::RespondProbabilistic => {
                                        if matches!(
                                            verdict,
                                            silian_world::GroupTriggerVerdict::RespondNaturalJoin
                                                | silian_world::GroupTriggerVerdict::RespondKeyword
                                                | silian_world::GroupTriggerVerdict::RespondProbabilistic
                                        ) && super::world_life::should_suppress_group_natural_join_in_tx(tx, now)?
                                        {
                                            audit_silent_reason =
                                                Some("SilenceWorldLifeBusyOrAsleep".into());
                                            "silent"
                                        } else {
                                            if batching.group_batch_window_ms > 0 {
                                                let batch_start =
                                                    existing_pending_start.map_or(now, |m| m.min(now));
                                                let max_wake = batch_start
                                                    .saturating_add(batching.group_batch_window_ms);
                                                let next_wake = now
                                                    .saturating_add(batching.group_batch_window_ms)
                                                    .min(max_wake);
                                                initial_wake_at = Some(next_wake);
                                                update_conv_pending_wake = Some(next_wake);
                                            }
                                            "pending"
                                        }
                                    }
                                    silian_world::GroupTriggerVerdict::SilenceExplicitDecline => {
                                        let until =
                                            now.saturating_add(policy.cooldown_ms.max(120_000));
                                        recorded_decline = Some((conv.clone(), until));
                                        audit_silent_reason =
                                            Some("SilenceExplicitDecline".into());
                                        "silent"
                                    }
                                    other => {
                                        audit_silent_reason = Some(format!("{other:?}"));
                                        "silent"
                                    }
                                }
                            } else {
                                "pending"
                            }
                        }
                    }
                }
            };

            if let Some(addr) = group_addressing {
                cached_addressing = Some((input.clone(), addr));
            }

            db(tx.execute(
                "insert into inbox(input_id,instance,actor,conversation,client_key,payload,received_at,disposition,wake_at)
                 values(?1,?2,?3,?4,?5,?6,?7,?8,?9)",
                params![
                    input,
                    ns,
                    actor,
                    conv,
                    msg.message_id,
                    stored_text,
                    now,
                    initial_disposition,
                    initial_wake_at
                ],
            ))?;
            if let Some(next_wake) = update_conv_pending_wake {
                db(tx.execute(
                    "update inbox set wake_at=?1
                     where conversation=?2 and disposition='pending' and known_at is null
                       and input_id not in (select input_id from inbox_presence_deferrals where state='deferred')",
                    params![next_wake, conv],
                ))?;
            }
            if let Some(next_wake) = update_open_turn_wake {
                db(tx.execute(
                    "update inbox set wake_at=?1
                     where conversation=?2 and disposition='presented'
                       and input_id in (select input from turns where state='open')",
                    params![next_wake, conv],
                ))?;
            }
            if initial_disposition == "pending" {
                let is_cmd = stored_text.trim().starts_with('/');
                let aud_kind = match &msg.peer {
                    Peer::Private(_) => "private",
                    Peer::Group(_) => "group",
                };
                if let Peer::Private(pid) = &msg.peer {
                    super::proactive_companion::on_private_inbound_for_proactive_in_tx(
                        tx,
                        pid,
                        &conv,
                        &stored_text,
                        &msg.message_id,
                        now,
                    )?;
                }
                let _ = super::world_life::apply_presence_delay_in_tx(
                    tx,
                    &input,
                    &conv,
                    &actor,
                    aud_kind,
                    is_owner_db,
                    is_cmd,
                    &stored_text,
                    now,
                )?;
            }
            if cancel_open_floor {
                let mut c_stmt = db(tx.prepare(
                    "select i.input_id, i.payload, i.instance, coalesce(im.mention_self, 0)
                     from inbox i
                     left join inbox_meta im on im.input_id = i.input_id
                     where i.conversation=?1 and i.actor=?2
                       and i.disposition='pending' and i.known_at is null",
                ))?;
                let pending_rows: Vec<(String, String, String, i64)> =
                    db(db(c_stmt.query_map(params![conv, actor], |r| {
                        Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
                    }))?
                    .collect())?;
                for (old_id, old_body, old_inst, old_ment) in pending_rows {
                    let old_addr = self.resolve_group_addressing_in_tx(
                        tx,
                        &old_id,
                        &conv,
                        &old_body,
                        old_ment != 0,
                        &old_inst,
                    )?;
                    if old_addr == silian_world::GroupAddressing::OpenFloor {
                        db(tx.execute(
                            "update inbox set disposition='silent', wake_at=null
                             where input_id=?1 and disposition='pending' and known_at is null",
                            [&old_id],
                        ))?;
                        super::decision::append(
                            tx,
                            json!({"group_open_floor_canceled": old_id, "by_direct_to_other": input}),
                        )?;
                    }
                }
            }
            if let Some(reason) = &audit_silent_reason {
                super::decision::append(
                    tx,
                    json!({"group_silent": input, "reason": reason}),
                )?;
            }
            if mention_self {
                db(tx.execute("insert into inbox_meta values(?1,1)", [&input]))?;
            }
            db(tx.execute(
                "update conversations set head=head+1 where id=?1",
                [&conv],
            ))?;
            db(tx.execute(
                "insert into events(message_id,conversation,seq,input_id,kind,body,occurred_at,audience_version)
                 select ?1,id,head,?2,'user_message',?3,?4,audience_version
                 from conversations where id=?5",
                params![event, input, stored_text, msg.occurred_ms, conv],
            ))?;
            db(tx.execute(
                "insert into event_readers
                 select distinct ?1,actor from members
                 where conversation=?2 and since<=?3 and (until is null or until>?3)",
                params![event, conv, now],
            ))?;
            if let Some(reason) = &audit_silent_reason
                && self.is_debug_conversation(&conv)
            {
                let _ = super::decision::enqueue_debug_notice_in_tx(
                    tx,
                    &conv,
                    Some(&input),
                    &format!("[debug] 未进入模型 | stage=group_gate | reason={reason}"),
                    now,
                )?;
            }

            let saved_segments = if pre_recalled.is_some() {
                None
            } else {
                Some(segments_json)
            };
            db(tx.execute(
                "insert into platform_messages(
                    channel_kind,route_instance,self_id,peer_kind,peer_id,platform_msg_id,
                    conversation,input_id,message_id,actor,payload_digest,segments_json,
                    reply_to_platform_id,occurred_at,recalled_at
                 ) values('onebot',?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14)",
                params![
                    origin.route.instance,
                    origin.route.self_id,
                    msg.peer.kind_str(),
                    msg.peer.id(),
                    msg.message_id,
                    conv,
                    input,
                    event,
                    actor,
                    digest,
                    saved_segments,
                    reply_to_pid,
                    msg.occurred_ms,
                    pre_recalled
                ],
            ))?;

            // Persist inbound image references in `message_media` (additive v13 table).
            if !images.is_empty() && pre_recalled.is_none() {
                for (pos, (seg_idx, img)) in images.iter().enumerate() {
                    let media_id = format!("mm:{}", uid());
                    let st = if pos < vision_cfg.max_images_per_message {
                        "pending"
                    } else {
                        "skipped_limit"
                    };
                    let md5_norm = img
                        .md5
                        .as_deref()
                        .map(|s| s.trim().to_ascii_lowercase())
                        .filter(|s| s.len() == 32 && s.bytes().all(|b| b.is_ascii_hexdigit()));
                    let sub_type = i64::from(img.sub_type.unwrap_or(0));
                    db(tx.execute(
                        "insert into message_media(
                            media_id,input_id,message_id,conversation,segment_index,file_ref,
                            md5,media_ref,url,local_path,sub_type,cache_hit,status,created_at,updated_at
                         ) values(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,'none',?12,?13,?13)",
                        params![
                            media_id,
                            input,
                            event,
                            conv,
                            i64::try_from(*seg_idx).unwrap_or(0),
                            img.file,
                            md5_norm,
                            img.media_ref,
                            img.url,
                            img.local_path,
                            sub_type,
                            st,
                            now
                        ],
                    ))?;
                }
            }

            // If this message was pre-recalled before arrival, write a deleted tombstone into memory_sources.
            if pre_recalled.is_some() {
                let kind: String = db(tx.query_row(
                    "select kind from conversations where id=?1",
                    [&conv],
                    |r| r.get(0),
                ))?;
                let person: String = db(tx.query_row(
                    "select coalesce((select person from memory_bindings where actor=?1),'person:'||?1)",
                    [&actor],
                    |r| r.get(0),
                ))?;
                db(tx.execute(
                    "insert or replace into memory_sources(instance,kind,id,rev,scope,room,speaker,person,known_at,state,text)
                     values(?1,'message',?2,2,?3,?4,?5,?6,?7,'deleted',null)",
                    params![ns, event, kind, conv, actor, person, now],
                ))?;
            }

            // Record structured reply link if present (resolved within the EXACT SAME route & conversation).
            if let Some(ref_pid) = &reply_to_pid {
                let target_mid: Option<String> = db(tx
                    .query_row(
                        "select message_id from platform_messages
                         where channel_kind='onebot' and route_instance=?1 and self_id=?2
                           and peer_kind=?3 and peer_id=?4 and platform_msg_id=?5
                           and conversation=?6 and recalled_at is null",
                        params![
                            origin.route.instance,
                            origin.route.self_id,
                            msg.peer.kind_str(),
                            msg.peer.id(),
                            ref_pid,
                            conv
                        ],
                        |r| r.get(0),
                    )
                    .optional())?
                .flatten()
                .or(db(tx
                    .query_row(
                        "select message_id from platform_receipts
                         where channel_kind='onebot' and route_instance=?1 and self_id=?2
                           and peer_kind=?3 and peer_id=?4 and platform_msg_id=?5
                           and conversation=?6",
                        params![
                            origin.route.instance,
                            origin.route.self_id,
                            msg.peer.kind_str(),
                            msg.peer.id(),
                            ref_pid,
                            conv
                        ],
                        |r| r.get(0),
                    )
                    .optional())?);
                let status = if target_mid.is_some() {
                    "resolved"
                } else {
                    "unexpandable"
                };
                db(tx.execute(
                    "insert into message_replies(message_id,conversation,target_message_id,target_platform_id,status)
                     values(?1,?2,?3,?4,?5)",
                    params![event, conv, target_mid, ref_pid, status],
                ))?;
            }

            // If this message occurred during a recent disconnect gap on this route, record it as a verified gap recovery key.
            let latest_gap: Option<i64> = db(tx
                .query_row(
                    "select id from connection_gaps
                     where route_instance=?1 and self_id=?2 and kind='disconnect'
                       and reconnected_at is not null
                       and detected_at<=?3 and reconnected_at>=?3
                     order by id desc limit 1",
                    params![origin.route.instance, origin.route.self_id, msg.occurred_ms],
                    |r| r.get(0),
                )
                .optional())?;
            if let Some(gap_id) = latest_gap {
                db(tx.execute(
                    "insert or ignore into connection_gap_keys(gap_id,platform_msg_id) values(?1,?2)",
                    params![gap_id, msg.message_id],
                ))?;
            }

            Ok(Ingress::Accepted(InputId(input)))
        })?;
        if let Some((inp, addr)) = cached_addressing
            && let Ok(mut map) = self.input_addressing.lock()
        {
            if map.len() >= 4096 {
                map.clear();
            }
            map.insert(inp, addr);
        }
        if let Some((c, until)) = recorded_decline {
            self.record_group_decline(&c, until);
        }
        if matches!(&msg.peer, Peer::Private(_))
            && let Some(nick) = msg.sender_nick.as_deref()
        {
            self.record_private_nick(&actor, nick);
        }
        Ok(res)
    }

    pub fn handle_platform_notice(
        &self,
        origin: &Origin,
        notice: PlatformNotice,
        now: i64,
    ) -> Result<(), Error> {
        match notice {
            PlatformNotice::GroupMemberLeft {
                group_id, user_id, ..
            } => {
                let conv = origin
                    .route
                    .conversation_id(&Peer::Group(group_id.clone()))
                    .0;
                if user_id == origin.route.self_id {
                    // Bot itself left or was kicked from the group: invalidate proof & clear roles.
                    if let Ok(mut map) = self.group_sync.lock() {
                        map.insert(
                            conv.clone(),
                            GroupSyncState {
                                generation: origin.generation,
                                ok: false,
                            },
                        );
                    }
                    self.invalidate_cache();
                    return self.write(|tx| {
                        check_active_generation(tx, origin)?;
                        db(tx.execute(
                            "delete from group_member_roles where conversation=?1",
                            [&conv],
                        ))?;
                        db(tx.execute(
                            "update conversations set audience_version=audience_version+1 where id=?1",
                            [&conv],
                        ))?;
                        db(tx.execute("update memory_policy_epoch set rev=rev+1 where id=1", []))?;
                        Ok(())
                    });
                }
                let actor = origin.route.actor_id(&user_id).0;
                // Pure local SQLite incremental update: keep current generation's group_sync valid (0 RPC).
                self.invalidate_cache();
                self.write(|tx| {
                    check_active_generation(tx, origin)?;
                    db(tx.execute(
                        "update members set until=?1
                         where conversation=?2 and actor=?3 and (until is null or until>?1)",
                        params![now, conv, actor],
                    ))?;
                    db(tx.execute(
                        "delete from group_member_roles where conversation=?1 and user_id=?2",
                        params![conv, user_id],
                    ))?;
                    db(tx.execute(
                        "update conversations set audience_version=audience_version+1 where id=?1",
                        [&conv],
                    ))?;
                    db(tx.execute("update memory_policy_epoch set rev=rev+1 where id=1", []))?;
                    Ok(())
                })
            }
            PlatformNotice::GroupMemberJoined {
                group_id,
                user_id,
                occurred_ms,
            } => {
                let conv = origin
                    .route
                    .conversation_id(&Peer::Group(group_id.clone()))
                    .0;
                // Strict P5 safety boundary: only apply incremental join when this group has already
                // completed initial `sync_group_members` in the active connection generation.
                let synced_this_gen = self
                    .group_sync_valid(&conv)
                    .is_some_and(|s| s.generation == origin.generation);
                if !synced_this_gen || user_id == origin.route.self_id {
                    return self.write(|tx| {
                        check_active_generation(tx, origin)?;
                        Ok(())
                    });
                }
                let actor = origin.route.actor_id(&user_id).0;
                let changed = self.write(|tx| {
                    check_active_generation(tx, origin)?;
                    let conv_exists: bool = db(tx.query_row(
                        "select exists(select 1 from conversations where id=?1 and kind='group')",
                        [&conv],
                        |r| r.get(0),
                    ))?;
                    if !conv_exists {
                        return Ok(false);
                    }
                    // Ignore duplicate notice if already an active member.
                    let already_member: bool = db(tx.query_row(
                        "select exists(select 1 from members
                         where conversation=?1 and actor=?2 and since<=?3 and (until is null or until>?3))",
                        params![conv, actor, now],
                        |r| r.get(0),
                    ))?;
                    if already_member {
                        return Ok(false);
                    }
                    // Ignore stale out-of-order join notices older than the member's last departure.
                    if occurred_ms > 0 {
                        let max_until: Option<i64> = db(tx
                            .query_row(
                                "select max(until) from members
                                 where conversation=?1 and actor=?2 and until is not null",
                                params![conv, actor],
                                |r| r.get(0),
                            )
                            .optional())?
                        .flatten();
                        if max_until.is_some_and(|u| occurred_ms < u) {
                            return Ok(false);
                        }
                    }
                    // Insert new/rejoined member with `since = now` (NEVER 0) so `event_readers`
                    // continues to isolate all messages posted before join/rejoin (P5-04 invariant).
                    db(tx.execute("insert or ignore into actors(id) values(?1)", [&actor]))?;
                    db(tx.execute(
                        "insert into members(conversation,actor,since,until) values(?1,?2,?3,null)",
                        params![conv, actor, now],
                    ))?;
                    db(tx.execute(
                        "insert or ignore into group_member_roles(conversation,user_id,role,nick,card,updated_at)
                         values(?1,?2,'member','','',?3)",
                        params![conv, user_id, now],
                    ))?;
                    db(tx.execute(
                        "update conversations set audience_version=audience_version+1 where id=?1",
                        [&conv],
                    ))?;
                    db(tx.execute("update memory_policy_epoch set rev=rev+1 where id=1", []))?;
                    Ok(true)
                })?;
                if changed {
                    self.invalidate_cache();
                }
                Ok(())
            }
            PlatformNotice::MessageRecalled {
                peer,
                message_id,
                occurred_ms,
            } => {
                let peer_authorized = {
                    let routes = self.onebot_routes.lock().map_err(|_| Error::Unavailable)?;
                    routes.get(&origin.route).is_some_and(|p| match &peer {
                        Peer::Private(uid) => {
                            p.owner_ids.contains(uid)
                                || (p.private_chat_enabled && p.private_peers.contains(uid))
                        }
                        Peer::Group(gid) => p.enabled_groups.contains(gid),
                    })
                };
                let recall_at = occurred_ms.max(now);
                let result = self.write(|tx| {
                    check_active_generation(tx, origin)?;
                    let target: Option<(String, Option<String>, Option<String>)> = db(tx
                        .query_row(
                            "select conversation,message_id,input_id from platform_messages
                             where channel_kind='onebot' and route_instance=?1 and self_id=?2
                               and peer_kind=?3 and peer_id=?4 and platform_msg_id=?5",
                            params![
                                origin.route.instance,
                                origin.route.self_id,
                                peer.kind_str(),
                                peer.id(),
                                message_id
                            ],
                            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                        )
                        .optional())?;
                    if !peer_authorized && target.is_none() {
                        return Ok(());
                    }
                    db(tx.execute(
                        "insert or ignore into platform_recalls(
                            channel_kind,route_instance,self_id,peer_kind,peer_id,platform_msg_id,recalled_at
                         ) values('onebot',?1,?2,?3,?4,?5,?6)",
                        params![
                            origin.route.instance,
                            origin.route.self_id,
                            peer.kind_str(),
                            peer.id(),
                            message_id,
                            recall_at
                        ],
                    ))?;
                    if let Some((conv, mid_opt, input_id_opt)) = target {
                        if let Some(ref inp_id) = input_id_opt {
                            let suppressed = db(tx.execute(
                                "update inbox set disposition='recalled', wake_at=null
                                 where input_id=?1 and disposition='pending' and known_at is null",
                                [inp_id],
                            ))?;
                            if suppressed > 0 {
                                let _ = super::world_life::cancel_presence_deferral_in_tx(
                                    tx, inp_id, recall_at,
                                );
                                super::decision::append(
                                    tx,
                                    json!({"recalled_unpresented": inp_id}),
                                )?;
                            }
                        }
                        db(tx.execute(
                            "update platform_messages set recalled_at=coalesce(recalled_at,?1), segments_json=null
                             where channel_kind='onebot' and route_instance=?2 and self_id=?3
                               and peer_kind=?4 and peer_id=?5 and platform_msg_id=?6",
                            params![
                                recall_at,
                                origin.route.instance,
                                origin.route.self_id,
                                peer.kind_str(),
                                peer.id(),
                                message_id
                            ],
                        ))?;
                        if let Some(mid) = mid_opt {
                            let ns = origin.route.namespace();
                            // Clear memory_sources, memory_revisions, and derived quotes.
                            let updated = db(tx.execute(
                                "update memory_sources set rev=rev+1,state='deleted',text=null
                                 where instance=?1 and kind='message' and id=?2 and state='active'",
                                params![ns, mid],
                            ))?;
                            if updated == 0 {
                                // Ensure tombstone exists even if message wasn't adopted yet.
                                let meta: Option<(String, String, String)> = db(tx
                                    .query_row(
                                        "select c.kind,i.actor,coalesce((select person from memory_bindings where actor=i.actor),'person:'||i.actor)
                                         from events e join inbox i on i.input_id=e.input_id join conversations c on c.id=e.conversation
                                         where e.message_id=?1",
                                        [&mid],
                                        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                                    )
                                    .optional())?;
                                if let Some((ckind, actor, person)) = meta {
                                    db(tx.execute(
                                        "insert or ignore into memory_sources(instance,kind,id,rev,scope,room,speaker,person,known_at,state,text)
                                         values(?1,'message',?2,2,?3,?4,?5,?6,?7,'deleted',null)",
                                        params![ns, mid, ckind, conv, actor, person, recall_at],
                                    ))?;
                                }
                            }
                            super::memory_infra::cleanup_forgotten_source_derived_in_tx(
                                tx, &ns, "message", &mid,
                            )?;
                            super::vision::cascade_delete_media_for_message_in_tx(
                                tx, &ns, &mid, recall_at,
                            )?;
                            db(tx.execute(
                                "update memory_revisions set text=null where instance=?1 and kind='message' and id=?2",
                                params![ns, mid],
                            ))?;
                            db(tx.execute(
                                "update message_replies set status='unexpandable',target_message_id=null
                                 where target_message_id=?1",
                                [&mid],
                            ))?;
                            db(tx.execute(
                                "insert into memory_delete_watermarks values(?1,1)
                                 on conflict(domain) do update set watermark=watermark+1",
                                [format!("room:{conv}")],
                            ))?;
                            db(tx.execute("update revisions set basis=basis+1 where id=1", []))?;
                        }
                    }
                    Ok(())
                });
                self.invalidate_cache();
                result
            }
            PlatformNotice::InputStatus {
                peer,
                user_id,
                typing,
                occurred_ms,
            } => {
                // Only authorized private peers participate in typing-status debounce extension.
                let Peer::Private(ref peer_uid) = peer else {
                    return Ok(());
                };
                if peer_uid != &user_id {
                    return Ok(());
                }
                let batching = {
                    let routes = self.onebot_routes.lock().map_err(|_| Error::Unavailable)?;
                    let Some(policy) = routes.get(&origin.route) else {
                        return Ok(());
                    };
                    if !policy.private_peers.contains(peer_uid) {
                        // Unauthorized private peer: ignore with zero DB writes & zero anomalies.
                        return Ok(());
                    }
                    policy.batching
                };
                let conv = origin.route.conversation_id(&peer).0;
                let event_ts = if occurred_ms > 0 { occurred_ms } else { now };
                if let Ok(mut map) = self.typing_status.lock() {
                    if map.len() >= 4096 && !map.contains_key(&conv) {
                        map.clear();
                    }
                    map.insert(conv.clone(), (typing, event_ts));
                }
                self.write(|tx| {
                    check_active_generation(tx, origin)?;
                    if batching.private_debounce_ms <= 0 {
                        return Ok(());
                    }
                    let has_pending_cmd: bool = db(tx.query_row(
                        "select exists(select 1 from inbox
                         where conversation=?1 and disposition='pending' and known_at is null
                           and ltrim(payload) like '/%')",
                        [&conv],
                        |r| r.get(0),
                    ))?;
                    if has_pending_cmd {
                        return Ok(());
                    }
                    let has_active_presence_deferral: bool = db(tx.query_row(
                        "select exists(
                             select 1 from inbox_presence_deferrals d
                             join inbox i on i.input_id = d.input_id
                             where d.conversation = ?1
                               and d.state = 'deferred'
                               and i.disposition in ('pending', 'deferred')
                               and i.known_at is null
                         )",
                        [&conv],
                        |r| r.get(0),
                    ))?;
                    if has_active_presence_deferral {
                        return Ok(());
                    }
                    let bounds: (Option<i64>, Option<i64>, Option<i64>) = db(tx.query_row(
                        "select min(received_at), max(received_at), max(wake_at)
                         from inbox
                         where conversation=?1 and disposition='pending' and known_at is null",
                        [&conv],
                        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                    ))?;
                    let (Some(batch_start_ms), Some(last_received_at), current_wake_opt) = bounds
                    else {
                        return Ok(());
                    };
                    let current_wake = current_wake_opt.unwrap_or(now);
                    let hard_cap = batch_start_ms.saturating_add(batching.private_max_wait_ms);
                    let new_wake = if typing {
                        let extended = now
                            .saturating_add(batching.private_typing_extend_ms)
                            .min(hard_cap);
                        (extended > current_wake).then_some(extended)
                    } else {
                        let early = last_received_at
                            .saturating_add(600)
                            .max(now.saturating_add(600))
                            .min(hard_cap);
                        (early < current_wake).then_some(early)
                    };
                    if let Some(w) = new_wake {
                        db(tx.execute(
                            "update inbox set wake_at=?1
                             where conversation=?2 and disposition='pending' and known_at is null",
                            params![w, conv],
                        ))?;
                        db(tx.execute(
                            "update inbox set wake_at=?1
                             where conversation=?2 and disposition='presented'
                               and input_id in (select input from turns where state='open')",
                            params![w, conv],
                        ))?;
                    }
                    Ok(())
                })
            }
            PlatformNotice::BotOffline { .. } => {
                // Outbound dispatch pause and anomaly recording are handled immediately at WS boundary.
                Ok(())
            }
        }
    }

    pub fn claim_outbound_for_origin(
        &self,
        origin: &Origin,
        now: i64,
    ) -> Result<Option<OutboundAttempt>, Error> {
        // 1. Prioritize ordered, due segmented delivery parts (non-blocking across conversations).
        let claimed_part: Option<(String, u32, i64, String, Peer)> = self.write(|tx| loop {
            let candidate: Option<(String, i64)> = db(tx
                .query_row(
                    "select dp.action, dp.part_index
                     from delivery_parts dp
                     join delivery d on d.action = dp.action
                     join delivery_routes dr on dr.action = d.action
                     where d.state in ('pending','sending')
                       and dr.route_instance = ?1
                       and dr.self_id = ?2
                       and dp.state = 'pending'
                       and dp.not_before_ms <= ?3
                       and not exists(
                           select 1 from delivery_parts prev
                           where prev.action = dp.action
                             and prev.part_index < dp.part_index
                             and prev.state <> 'confirmed'
                       )
                       and not exists(select 1 from migration_held_actions ha where ha.action=d.action and ha.held=1)
                       and not exists(select 1 from migration_state ms where ms.isolated=1)
                     order by dp.not_before_ms asc, d.rowid asc, dp.part_index asc
                     limit 1",
                    params![origin.route.instance, origin.route.self_id, now],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional())?;
            let Some((action, part_idx_i64)) = candidate else {
                return Ok(None);
            };
            if !super::delivery::allowed_action_in_tx(tx, &action, now)? {
                db(tx.execute(
                    "update delivery_parts set state='suppressed'
                     where action=?1 and state in ('pending','claimed')",
                    [&action],
                ))?;
                db(tx.execute(
                    "update delivery set state='suppressed'
                     where action=?1 and state in ('pending','claimed','sending')",
                    [&action],
                ))?;
                super::proactive_companion::on_delivery_settled_in_tx(
                    tx,
                    &action,
                    false,
                    "delivery_suppressed",
                    now,
                )?;
                super::decision::append(
                    tx,
                    json!({
                        "action": action,
                        "part_index": part_idx_i64,
                        "state": "suppressed",
                        "reason": "policy_or_memory_revoked"
                    }),
                )?;
                continue;
            }
            let number: i64 = db(tx.query_row(
                "update delivery_parts set state='claimed', number=number+1
                 where action=?1 and part_index=?2 and state='pending'
                 returning number",
                params![action, part_idx_i64],
                |r| r.get(0),
            ))?;
            let (conv, pk, pid): (String, String, String) = db(tx.query_row(
                "select e.conversation,coalesce(dr.peer_kind,'private'),coalesce(dr.peer_id,'')
                 from delivery d
                 join events e on e.message_id=d.message
                 join delivery_routes dr on dr.action=d.action
                 where d.action=?1",
                [&action],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            ))?;
            let peer = if pk == "group" {
                Peer::Group(pid)
            } else {
                Peer::Private(pid)
            };
            let part_index = u32::try_from(part_idx_i64).map_err(|_| Error::Invalid)?;
            return Ok(Some((action, part_index, number, conv, peer)));
        })?;

        if let Some((action, part_index, number, conv, peer)) = claimed_part {
            let needs_member_refresh = match &peer {
                Peer::Group(_) => {
                    self.is_group_chat_enabled(&conv) && self.group_sync_valid(&conv).is_none()
                }
                Peer::Private(_) => false,
            };
            return Ok(Some(OutboundAttempt {
                action,
                number,
                term: self.term,
                peer,
                needs_member_refresh,
                part_index: Some(part_index),
            }));
        }

        // 2. Fallback to legacy single-message outbound delivery.
        let Some(attempt) = self.claim_for(&origin.route, now)? else {
            return Ok(None);
        };
        let (conv, peer) = {
            let c = self.db.lock().map_err(|_| Error::Unavailable)?;
            let (conv, pk, pid): (String, String, String) = db(c.query_row(
                "select e.conversation,coalesce(dr.peer_kind,'private'),coalesce(dr.peer_id,'')
                 from delivery d
                 join events e on e.message_id=d.message
                 join delivery_routes dr on dr.action=d.action
                 where d.action=?1",
                [&attempt.action],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            ))?;
            let peer = if pk == "group" {
                Peer::Group(pid)
            } else {
                Peer::Private(pid)
            };
            (conv, peer)
        };
        let needs_member_refresh = match &peer {
            Peer::Group(_) => {
                self.is_group_chat_enabled(&conv) && self.group_sync_valid(&conv).is_none()
            }
            Peer::Private(_) => false,
        };
        Ok(Some(OutboundAttempt {
            action: attempt.action,
            number: attempt.number,
            term: attempt.term,
            peer,
            needs_member_refresh,
            part_index: None,
        }))
    }

    pub fn prepare_outbound_for_origin(
        &self,
        origin: &Origin,
        action: &str,
        number: i64,
        echo: &str,
        now: i64,
    ) -> Result<Option<OutboundDispatch>, Error> {
        let attempt = silian_kernel::DeliveryAttempt {
            action: action.to_owned(),
            number,
            term: self.term,
        };
        let Some(req) =
            self.prepare_with_echo(&attempt, &origin.route, origin.generation, echo, now)?
        else {
            return Ok(None);
        };
        let (peer, segments) = {
            let c = self.db.lock().map_err(|_| Error::Unavailable)?;
            let (pk, pid): (String, String) = db(c.query_row(
                "select coalesce(peer_kind,'private'),coalesce(peer_id,'') from delivery_routes where action=?1",
                [action],
                |r| Ok((r.get(0)?, r.get(1)?)),
            ))?;
            let peer = if pk == "group" {
                Peer::Group(pid)
            } else {
                Peer::Private(pid)
            };
            let segments = super::channel_native::load_outbound_segments_conn(&c, action)?;
            (peer, segments)
        };
        Ok(Some(OutboundDispatch {
            action: req.action,
            number: req.number,
            peer,
            message_id: req.message,
            text: req.text,
            segments,
            echo: echo.to_owned(),
            part_index: None,
            part_total: None,
        }))
    }

    pub fn prepare_outbound_part_for_origin(
        &self,
        origin: &Origin,
        action: &str,
        part_index: Option<u32>,
        number: i64,
        echo: &str,
        now: i64,
    ) -> Result<Option<OutboundDispatch>, Error> {
        let Some(pidx) = part_index else {
            return self.prepare_outbound_for_origin(origin, action, number, echo, now);
        };
        let pidx_i64 = i64::from(pidx);

        // For OneBot group actions, ensure group membership proof is fresh BEFORE writing to socket.
        if !origin.route.is_local() {
            let conv_opt: Option<(String, String)> = {
                let c = self.db.lock().map_err(|_| Error::Unavailable)?;
                db(c.query_row(
                    "select e.conversation,c.kind from delivery d
                     join events e on e.message_id=d.message
                     join conversations c on c.id=e.conversation
                     where d.action=?1",
                    [action],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional())?
            };
            if let Some((conv, kind)) = conv_opt
                && kind == "group"
                && self.group_sync_valid(&conv).is_none()
            {
                self.write(|tx| {
                    db(tx.execute(
                        "update delivery_parts
                         set state='pending', number=case when number>0 then number-1 else 0 end
                         where action=?1 and part_index=?2 and number=?3 and state='claimed'",
                        params![action, pidx_i64, number],
                    ))?;
                    Ok(())
                })?;
                return Ok(None);
            }
        }

        self.write(|tx| {
            let gen_i64 = i64::try_from(origin.generation).map_err(|_| Error::Invalid)?;
            if !origin.route.is_local() {
                let active_gen: Option<i64> = db(tx
                    .query_row(
                        "select active_generation from channel_routes where instance=?1 and self_id=?2 and state='ready'",
                        params![origin.route.instance, origin.route.self_id],
                        |r| r.get(0),
                    )
                    .optional())?;
                if active_gen != Some(gen_i64) || gen_i64 <= 0 {
                    return Err(Error::Conflict);
                }
            }
            if !super::delivery::allowed_action_in_tx(tx, action, now)? {
                db(tx.execute(
                    "update delivery_parts set state='suppressed'
                     where action=?1 and state in ('pending','claimed')",
                    [action],
                ))?;
                db(tx.execute(
                    "update delivery set state='suppressed'
                     where action=?1 and state in ('pending','claimed','sending')",
                    [action],
                ))?;
                super::decision::append(
                    tx,
                    json!({
                        "action": action,
                        "part_index": pidx,
                        "state": "suppressed",
                        "reason": "prepare_policy_revoked"
                    }),
                )?;
                return Ok(None);
            }
            type PartPrepRow = (i64, String, i64, String, String, String);
            let row: Option<PartPrepRow> = db(tx
                .query_row(
                    "select dp.part_total, dp.text, dp.delay_ms, e.message_id,
                            coalesce(dr.peer_kind,'private'), coalesce(dr.peer_id,'')
                     from delivery_parts dp
                     join delivery d on d.action = dp.action
                     join events e on e.message_id = d.message
                     join delivery_routes dr on dr.action = d.action
                     where dp.action = ?1 and dp.part_index = ?2
                       and dp.number = ?3 and dp.state = 'claimed'
                       and dr.route_instance = ?4 and dr.self_id = ?5",
                    params![
                        action,
                        pidx_i64,
                        number,
                        origin.route.instance,
                        origin.route.self_id
                    ],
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
            let Some((part_total, text, delay_ms, message_id, pk, pid)) = row else {
                return Ok(None);
            };
            let peer = if pk == "group" {
                Peer::Group(pid)
            } else {
                Peer::Private(pid)
            };
            db(tx.execute(
                "update delivery_parts set state='sending', last_echo=?1
                 where action=?2 and part_index=?3 and number=?4 and state='claimed'",
                params![echo, action, pidx_i64, number],
            ))?;
            db(tx.execute(
                "update delivery set state='sending'
                 where action=?1 and state='pending'",
                [action],
            ))?;
            db(tx.execute(
                "update delivery_routes set generation=?1, last_echo=?2 where action=?3",
                params![gen_i64, echo, action],
            ))?;
            db(tx.execute(
                "insert into delivery_part_attempts(
                    echo,route_instance,self_id,generation,action,part_index,number,term,created_at
                 ) values(?1,?2,?3,?4,?5,?6,?7,?8,?9)",
                params![
                    echo,
                    origin.route.instance,
                    origin.route.self_id,
                    gen_i64,
                    action,
                    pidx_i64,
                    number,
                    self.term,
                    now
                ],
            ))?;
            tracing::info!(
                action,
                part_index = pidx,
                part_total,
                delay_ms,
                echo,
                outcome = "sending",
                "prepared segmented outbound part"
            );
            Ok(Some(OutboundDispatch {
                action: action.to_owned(),
                number,
                peer,
                message_id,
                text,
                segments: Vec::new(),
                echo: echo.to_owned(),
                part_index: Some(pidx),
                part_total: u32::try_from(part_total).ok(),
            }))
        })
    }

    pub fn settle_outbound_by_echo(
        &self,
        origin: &Origin,
        echo: &str,
        receipt: OutboundReceipt,
        now: i64,
    ) -> Result<(), Error> {
        let gen_id = i64::try_from(origin.generation).map_err(|_| Error::Invalid)?;

        // 1. Check segmented delivery_part_attempts first.
        type PartAttemptLookup = (String, String, i64, String, i64, i64, i64);
        let part_lookup: Option<PartAttemptLookup> = {
            let c = self.db.lock().map_err(|_| Error::Unavailable)?;
            db(c.query_row(
                "select route_instance,self_id,generation,action,part_index,number,term
                 from delivery_part_attempts where echo=?1",
                [echo],
                |r| {
                    Ok((
                        r.get(0)?,
                        r.get(1)?,
                        r.get(2)?,
                        r.get(3)?,
                        r.get(4)?,
                        r.get(5)?,
                        r.get(6)?,
                    ))
                },
            )
            .optional())?
        };
        if let Some((ri, sid, att_gen, action, part_index, number, term)) = part_lookup {
            if ri != origin.route.instance || sid != origin.route.self_id || att_gen != gen_id {
                self.record_anomaly(
                    &origin.route,
                    origin.generation,
                    "cross_generation_echo",
                    &format!("echo={echo} expected_gen={att_gen} got_gen={gen_id}"),
                    now,
                )?;
                return Ok(());
            }
            if self.term != term {
                return Err(Error::Conflict);
            }
            return match receipt {
                OutboundReceipt::Confirmed {
                    platform_msg_id,
                    status,
                    retcode,
                } => {
                    if platform_msg_id.trim().is_empty() {
                        return self.settle_outbound_by_echo(
                            origin,
                            echo,
                            OutboundReceipt::Unknown {
                                status,
                                retcode,
                                detail: "missing_platform_message_id".into(),
                            },
                            now,
                        );
                    }
                    self.write(|tx| {
                        db(tx.execute(
                            "update delivery_part_attempts
                             set settled_at=?1, status=?2, retcode=?3, platform_msg_id=?4
                             where echo=?5",
                            params![now, status, retcode, platform_msg_id, echo],
                        ))?;
                        let updated = db(tx.execute(
                            "update delivery_parts
                             set state='confirmed', receipt=?1
                             where action=?2 and part_index=?3
                               and (
                                   (number=?4 and state in ('sending','unknown'))
                                   or (?4 > 0 and number >= ?4 and state in ('pending','claimed','sending','unknown'))
                               )",
                            params![platform_msg_id, action, part_index, number],
                        ))?;
                        if updated == 1 {
                            type PartMetaRow = (i64, i64, String, String, String, String);
                            let meta: Option<PartMetaRow> = db(tx
                                .query_row(
                                    "select dp.part_total, dp.delay_ms, e.message_id, e.conversation,
                                            coalesce(dr.peer_kind,'private'), coalesce(dr.peer_id,'')
                                     from delivery_parts dp
                                     join delivery d on d.action=dp.action
                                     join events e on e.message_id=d.message
                                     join delivery_routes dr on dr.action=d.action
                                     where dp.action=?1 and dp.part_index=?2",
                                    params![action, part_index],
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
                            if let Some((part_total, delay_ms, mid, conv, pk, pid)) = meta {
                                db(tx.execute(
                                    "insert or ignore into platform_receipts(
                                        channel_kind,route_instance,self_id,peer_kind,peer_id,
                                        platform_msg_id,action,message_id,conversation,confirmed_at
                                     ) values('onebot',?1,?2,?3,?4,?5,?6,?7,?8,?9)",
                                    params![
                                        origin.route.instance,
                                        origin.route.self_id,
                                        pk,
                                        pid,
                                        platform_msg_id,
                                        action,
                                        mid,
                                        conv,
                                        now
                                    ],
                                ))?;
                                // Schedule next pending part relative to this part's confirmation timestamp.
                                db(tx.execute(
                                    "update delivery_parts
                                     set not_before_ms = ?1 + delay_ms
                                     where action=?2 and part_index=?3 and state='pending'",
                                    params![now, action, part_index + 1],
                                ))?;
                                let all_confirmed: bool = db(tx.query_row(
                                    "select not exists(
                                         select 1 from delivery_parts
                                         where action=?1 and state<>'confirmed'
                                     )",
                                    [&action],
                                    |r| r.get(0),
                                ))?;
                                if all_confirmed {
                                    db(tx.execute(
                                        "update delivery set state='confirmed', receipt=?1
                                         where action=?2 and state in ('pending','claimed','sending','unknown')",
                                        params![platform_msg_id, action],
                                    ))?;
                                    super::proactive_companion::on_delivery_settled_in_tx(
                                        tx,
                                        &action,
                                        true,
                                        "sent",
                                        now,
                                    )?;
                                }
                                super::decision::append(
                                    tx,
                                    json!({
                                        "action": action,
                                        "part_index": part_index,
                                        "part_total": part_total,
                                        "number": number,
                                        "state": "confirmed",
                                        "receipt": platform_msg_id,
                                        "all_parts_confirmed": all_confirmed
                                    }),
                                )?;
                                tracing::info!(
                                    action = %action,
                                    part_index,
                                    part_total,
                                    delay_ms,
                                    echo,
                                    outcome = "confirmed",
                                    all_confirmed,
                                    "settled segmented outbound part"
                                );
                            }
                        }
                        Ok(())
                    })
                }
                OutboundReceipt::NotExecuted {
                    retryable,
                    status,
                    retcode,
                    detail,
                } => self.write(|tx| {
                    let err_str = format!("{status}:{retcode}:{detail}");
                    db(tx.execute(
                        "update delivery_part_attempts
                         set settled_at=?1, status=?2, retcode=?3, detail=?4
                         where echo=?5",
                        params![now, status, retcode, detail, echo],
                    ))?;
                    db(tx.execute(
                        "update delivery_routes set error_detail=?1 where action=?2",
                        params![err_str, action],
                    ))?;
                    if retryable && number < 3 {
                        let backoff_ms = if retcode == 1200 {
                            if number <= 1 { 2_000 } else { 5_000 }
                        } else {
                            0
                        };
                        let retry_at = now.saturating_add(backoff_ms);
                        db(tx.execute(
                            "update delivery_parts
                             set state='pending', not_before_ms=?1, error_detail=?2
                             where action=?3 and part_index=?4 and number=?5 and state in ('sending','unknown')",
                            params![retry_at, err_str, action, part_index, number],
                        ))?;
                        super::decision::append(
                            tx,
                            json!({
                                "action": action,
                                "part_index": part_index,
                                "number": number,
                                "state": "pending",
                                "retry": true,
                                "retry_at_ms": retry_at
                            }),
                        )?;
                        tracing::info!(
                            action = %action,
                            part_index,
                            echo,
                            backoff_ms,
                            outcome = "retry_pending",
                            "segmented outbound part returned to pending for retry"
                        );
                    } else {
                        db(tx.execute(
                            "update delivery_parts
                             set state='failed', error_detail=?1
                             where action=?2 and part_index=?3 and number=?4 and state in ('sending','unknown')",
                            params![err_str, action, part_index, number],
                        ))?;
                        db(tx.execute(
                            "update delivery_parts
                             set state='suppressed'
                             where action=?1 and part_index>?2 and state='pending'",
                            params![action, part_index],
                        ))?;
                        db(tx.execute(
                            "update delivery set state='failed'
                             where action=?1 and state in ('pending','claimed','sending','unknown')",
                            [&action],
                        ))?;
                        super::proactive_companion::on_delivery_settled_in_tx(
                            tx,
                            &action,
                            false,
                            "delivery_failed",
                            now,
                        )?;
                        super::decision::append(
                            tx,
                            json!({
                                "action": action,
                                "part_index": part_index,
                                "number": number,
                                "state": "failed"
                            }),
                        )?;
                        tracing::warn!(
                            action = %action,
                            part_index,
                            echo,
                            status = %status,
                            retcode,
                            detail = %detail,
                            outcome = "failed",
                            "segmented outbound part failed; remaining parts suppressed"
                        );
                    }
                    Ok(())
                }),
                OutboundReceipt::Unknown {
                    status,
                    retcode,
                    detail,
                } => self.write(|tx| {
                    let err_str = format!("{status}:{retcode}:{detail}");
                    db(tx.execute(
                        "update delivery_part_attempts
                         set settled_at=?1, status=?2, retcode=?3, detail=?4
                         where echo=?5",
                        params![now, status, retcode, detail, echo],
                    ))?;
                    db(tx.execute(
                        "update delivery_routes set error_detail=?1 where action=?2",
                        params![err_str, action],
                    ))?;
                    db(tx.execute(
                        "update delivery_parts
                         set state='unknown', error_detail=?1
                         where action=?2 and part_index=?3 and number=?4 and state='sending'",
                        params![err_str, action, part_index, number],
                    ))?;
                    db(tx.execute(
                        "update delivery set state='unknown'
                         where action=?1 and state in ('pending','claimed','sending')",
                        [&action],
                    ))?;
                    super::proactive_companion::on_delivery_settled_in_tx(
                        tx,
                        &action,
                        false,
                        "delivery_unknown",
                        now,
                    )?;
                    super::decision::append(
                        tx,
                        json!({
                            "action": action,
                            "part_index": part_index,
                            "number": number,
                            "state": "unknown"
                        }),
                    )?;
                    tracing::warn!(
                        action = %action,
                        part_index,
                        echo,
                        status = %status,
                        retcode,
                        detail = %detail,
                        outcome = "unknown",
                        "segmented outbound part became unknown; subsequent parts held"
                    );
                    Ok(())
                }),
            };
        }

        // 2. Legacy single-message delivery_attempts settlement path.
        let lookup: Option<(String, String, i64, String, i64, i64)> = {
            let c = self.db.lock().map_err(|_| Error::Unavailable)?;
            db(c.query_row(
                "select route_instance,self_id,generation,action,number,term
                 from delivery_attempts where echo=?1",
                [echo],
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
            .optional())?
        };
        let Some((ri, sid, att_gen, action, number, term)) = lookup else {
            // Unmatched echo -> record anomaly, zero state mutation.
            self.record_anomaly(
                &origin.route,
                origin.generation,
                "unmatched_echo",
                &format!("echo={echo}"),
                now,
            )?;
            return Ok(());
        };
        if ri != origin.route.instance || sid != origin.route.self_id || att_gen != gen_id {
            // Another route or generation spoofing an echo -> record anomaly, zero state mutation.
            self.record_anomaly(
                &origin.route,
                origin.generation,
                "cross_generation_echo",
                &format!("echo={echo} expected_gen={att_gen} got_gen={gen_id}"),
                now,
            )?;
            return Ok(());
        }

        let attempt = silian_kernel::DeliveryAttempt {
            action: action.clone(),
            number,
            term,
        };
        match receipt {
            OutboundReceipt::Confirmed {
                platform_msg_id,
                status,
                retcode,
            } => {
                if platform_msg_id.trim().is_empty() {
                    return self.settle_outbound_by_echo(
                        origin,
                        echo,
                        OutboundReceipt::Unknown {
                            status,
                            retcode,
                            detail: "missing_platform_message_id".into(),
                        },
                        now,
                    );
                }
                self.settle(&attempt, Outcome::Confirmed(platform_msg_id.clone()))?;
                if let Ok(mut map) = self.delivery_retry_after.lock() {
                    map.remove(&action);
                }
                self.write(|tx| {
                    db(tx.execute(
                        "update delivery_attempts set settled_at=?1,status=?2,retcode=?3,platform_msg_id=?4
                         where echo=?5",
                        params![now, status, retcode, platform_msg_id, echo],
                    ))?;
                    // Persist platform receipt for future reply-quote resolution only when the
                    // delivery actually holds this confirmed receipt (not on a conflicting duplicate).
                    let current_receipt: Option<String> = db(tx
                        .query_row(
                            "select receipt from delivery where action=?1 and state='confirmed'",
                            [&action],
                            |r| r.get(0),
                        )
                        .optional())?
                    .flatten();
                    if current_receipt.as_deref() == Some(platform_msg_id.as_str()) {
                        super::proactive_companion::on_delivery_settled_in_tx(
                            tx,
                            &action,
                            true,
                            "sent",
                            now,
                        )?;
                        let meta: Option<(String, String, String, String)> = db(tx
                            .query_row(
                                "select e.message_id,e.conversation,coalesce(dr.peer_kind,'private'),coalesce(dr.peer_id,'')
                                 from delivery d
                                 join events e on e.message_id=d.message
                                 join delivery_routes dr on dr.action=d.action
                                 where d.action=?1",
                                [&action],
                                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
                            )
                            .optional())?;
                        if let Some((mid, conv, pk, pid)) = meta {
                            db(tx.execute(
                                "insert or ignore into platform_receipts(
                                    channel_kind,route_instance,self_id,peer_kind,peer_id,
                                    platform_msg_id,action,message_id,conversation,confirmed_at
                                 ) values('onebot',?1,?2,?3,?4,?5,?6,?7,?8,?9)",
                                params![
                                    origin.route.instance,
                                    origin.route.self_id,
                                    pk,
                                    pid,
                                    platform_msg_id,
                                    action,
                                    mid,
                                    conv,
                                    now
                                ],
                            ))?;
                        }
                    }
                    Ok(())
                })
            }
            OutboundReceipt::NotExecuted {
                retryable,
                status,
                retcode,
                detail,
            } => {
                self.settle(&attempt, Outcome::NotExecuted { retryable })?;
                let will_retry = retryable && number < 3;
                if will_retry && retcode == 1200 {
                    let backoff_ms = if number <= 1 { 2_000 } else { 5_000 };
                    if let Ok(mut map) = self.delivery_retry_after.lock() {
                        map.insert(action.clone(), now.saturating_add(backoff_ms));
                    }
                } else if let Ok(mut map) = self.delivery_retry_after.lock() {
                    map.remove(&action);
                }
                tracing::warn!(
                    action = %action,
                    echo,
                    retryable,
                    will_retry,
                    status = %status,
                    retcode,
                    detail = %detail,
                    outcome = if will_retry { "retry_pending" } else { "failed" },
                    "outbound delivery not executed"
                );
                self.write(|tx| {
                    db(tx.execute(
                        "update delivery_attempts set settled_at=?1,status=?2,retcode=?3,detail=?4 where echo=?5",
                        params![now, status, retcode, detail, echo],
                    ))?;
                    db(tx.execute(
                        "update delivery_routes set error_detail=?1 where action=?2",
                        params![format!("{status}:{retcode}:{detail}"), action],
                    ))?;
                    if !will_retry {
                        super::proactive_companion::on_delivery_settled_in_tx(
                            tx,
                            &action,
                            false,
                            "delivery_failed",
                            now,
                        )?;
                    }
                    Ok(())
                })
            }
            OutboundReceipt::Unknown {
                status,
                retcode,
                detail,
            } => {
                self.settle(&attempt, Outcome::Unknown)?;
                if let Ok(mut map) = self.delivery_retry_after.lock() {
                    map.remove(&action);
                }
                tracing::warn!(
                    action = %action,
                    echo,
                    status = %status,
                    retcode,
                    detail = %detail,
                    outcome = "unknown",
                    "outbound delivery became unknown"
                );
                self.write(|tx| {
                    db(tx.execute(
                        "update delivery_attempts set settled_at=?1,status=?2,retcode=?3,detail=?4 where echo=?5",
                        params![now, status, retcode, detail, echo],
                    ))?;
                    db(tx.execute(
                        "update delivery_routes set error_detail=?1 where action=?2",
                        params![format!("{status}:{retcode}:{detail}"), action],
                    ))?;
                    super::proactive_companion::on_delivery_settled_in_tx(
                        tx,
                        &action,
                        false,
                        "delivery_unknown",
                        now,
                    )?;
                    Ok(())
                })
            }
        }
    }

    pub fn backfill_v5_routes(tx: &Transaction) -> Result<(), Error> {
        // Explicitly tag legacy local conversations & deliveries in tracked v5 route tables.
        db(tx.execute(
            "insert or ignore into delivery_routes(action,channel_kind,route_instance,self_id,peer_kind,peer_id,generation,last_echo,error_detail)
             select action,'local','local:dev','local',null,null,0,null,null from delivery",
            [],
        ))?;
        Ok(())
    }

    pub fn list_group_sync_snapshot(&self) -> BTreeMap<String, (u64, bool)> {
        self.group_sync
            .lock()
            .map(|m| {
                m.iter()
                    .map(|(k, v)| (k.clone(), (v.generation, v.ok)))
                    .collect()
            })
            .unwrap_or_default()
    }
}
