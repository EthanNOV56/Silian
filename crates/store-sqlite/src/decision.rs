use super::*;
use serde_json::{Value, json};
use silian_kernel::{
    CallAuditRecord, CallContext, CandidateFact, CheckedDecision, CommitRef, DecisionStore,
    HistoryRound, Intent, PresentedMessage, RecallPrefilterPlan, RelationCandidatePerson,
    SearchCandidate, SearchPlan, TurnEvidence, TurnView, ValidatedReflection, Window, WireMessage,
};
use silian_world::{
    AdversarialContext, AdversarialKind, GroupAddressing, GroupNaturalJoinConfig,
    GroupTriggerInput, GroupTriggerVerdict, MoodImpulse, MoodPhysiologyInput, Presence,
    ProtectionGateLevel, SocialGrade, SocialState, SpeakerAuthMeta,
    classify_adversarial_with_context, decay_mood, evaluate_group_trigger_v2,
    evaluate_policy_decision, physiology_equilibrium, relationship_tier,
};

fn digest(previous: &[u8], payload: &str) -> Vec<u8> {
    let mut h = Sha256::new();
    h.update(previous);
    h.update(payload.as_bytes());
    h.finalize().to_vec()
}
pub(super) fn append(tx: &Transaction, payload: Value) -> Result<(), Error> {
    let _ = append_returning_seq(tx, payload)?;
    Ok(())
}
pub(super) fn append_returning_seq(tx: &Transaction, payload: Value) -> Result<i64, Error> {
    let (seq, prev): (i64, Vec<u8>) = db(tx.query_row(
        "select seq,digest from watermark where id=1",
        [],
        |r| Ok((r.get(0)?, r.get(1)?)),
    ))?;
    let payload = payload.to_string();
    let next = digest(&prev, &payload);
    let next_seq = seq.checked_add(1).ok_or(Error::Invalid)?;
    db(tx.execute(
        "insert into journal values(?,?,?)",
        params![next_seq, payload, next],
    ))?;
    db(tx.execute(
        "update watermark set seq=?,digest=? where id=1",
        params![next_seq, next],
    ))?;
    Ok(next_seq)
}
pub(super) struct VerifiedJournal {
    pub(super) head: i64,
    pub(super) preloaded: Option<super::history::LoadedSnapshot>,
    pub(super) anchor: Option<super::history::JournalAnchor>,
}

pub(super) fn verify_chain(
    tx: &Transaction,
) -> Result<VerifiedJournal, Box<dyn std::error::Error>> {
    let (min_seq, count): (Option<i64>, i64) =
        tx.query_row("select min(seq), count(*) from journal", [], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })?;
    let (mut seq, mut prev, preloaded, anchor) = match (min_seq, count) {
        (None, 0) => (0i64, vec![0u8; 32], None, None),
        (Some(1), c) if c > 0 => (0i64, vec![0u8; 32], None, None),
        (Some(floor), c) if floor > 1 && c > 0 => {
            let Some(loaded) = super::history::load_verified_snapshot(tx, None)? else {
                return Err("Corrupt: journal chain missing authenticated snapshot anchor".into());
            };
            let Some(anchor) = loaded.anchor.clone() else {
                return Err("Corrupt: journal chain truncated without compaction anchor".into());
            };
            if anchor.floor_seq != floor || loaded.seq < floor {
                return Err("Corrupt: journal chain anchor mismatch".into());
            }
            let init_prev = anchor.prev_digest.clone();
            (floor - 1, init_prev, Some(loaded), Some(anchor))
        }
        _ => return Err("Corrupt: journal chain".into()),
    };

    {
        let mut stmt = tx.prepare("select seq,payload,digest from journal order by seq")?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            seq = seq
                .checked_add(1)
                .ok_or("Corrupt: journal sequence overflow")?;
            let last: String = row.get(1)?;
            prev = digest(&prev, &last);
            if seq != row.get::<_, i64>(0)? || prev != row.get::<_, Vec<u8>>(2)? {
                return Err("Corrupt: journal chain".into());
            }
        }
    }

    if let Some(ref loaded) = preloaded
        && loaded.seq > seq
    {
        return Err("Corrupt: snapshot seq ahead of journal".into());
    }
    let head: (i64, Vec<u8>) =
        tx.query_row("select seq,digest from watermark where id=1", [], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })?;
    if (seq, prev) != head {
        return Err("Corrupt: journal watermark".into());
    }
    Ok(VerifiedJournal {
        head: seq,
        preloaded,
        anchor,
    })
}

pub(super) fn recover(tx: &Transaction) -> Result<bool, Box<dyn std::error::Error>> {
    let verified = verify_chain(tx)?;
    super::history::project(
        tx,
        verified.head,
        verified.preloaded,
        verified.anchor.as_ref(),
        true,
    )
}
fn is_member(tx: &Transaction, input: &str, now: i64) -> Result<bool, Error> {
    db(tx.query_row("select exists(select 1
     from inbox i
     join members m on m.actor=i.actor and m.conversation=i.conversation
     where i.input_id=?1 and m.since<=?2 and (m.until is null or m.until>?2)

     and not exists(select 1
     from members listener
     where listener.conversation=i.conversation and listener.since<=?2 and (listener.until is null or listener.until>?2)

     and not exists(select 1
     from events e
     join event_readers r using(message_id)
     where e.input_id=i.input_id and e.kind='user_message' and r.actor=listener.actor)))", params![input, now], |r| r.get(0)))
}
fn batch_authorized(tx: &Transaction, first: &str, now: i64) -> Result<bool, Error> {
    if !is_member(tx, first, now)? {
        return Ok(false);
    }
    let mut stmt = db(tx.prepare(
        "select ti.input from turn_inputs ti join turns t on t.id=ti.turn where t.input=?1 and ti.input<>?1",
    ))?;
    let mut rows = db(stmt.query([first]))?;
    while let Some(row) = db(rows.next())? {
        if !is_member(tx, &db(row.get::<_, String>(0))?, now)? {
            return Ok(false);
        }
    }
    Ok(true)
}
fn audience(tx: &Transaction, id: &str, now: i64) -> Result<Vec<String>, Error> {
    let mut stmt = db(tx.prepare(
        "select distinct actor
     from members
     where conversation=?1 and since<=?2 and (until is null or until>?2)
     order by actor",
    ))?;
    db(db(stmt.query_map(params![id, now], |r| r.get(0)))?.collect())
}
fn sources_valid(tx: &Transaction, v: &TurnView, now: i64) -> Result<bool, Error> {
    let mut seen = std::collections::BTreeSet::new();
    let iter = v
        .sources
        .iter()
        .chain(v.protected_sources.iter())
        .chain(v.summary_plan.iter().flat_map(|p| p.leaves.iter()))
        .chain(
            v.search_plan
                .iter()
                .flat_map(|p| p.candidates.iter().map(|c| &c.source)),
        )
        .chain(
            v.recall_prefilter
                .iter()
                .flat_map(|p| p.candidates.iter().map(|c| &c.source)),
        );
    for src in iter {
        if !seen.insert((
            src.key.instance.as_str(),
            src.key.kind.as_str(),
            src.key.id.as_str(),
            src.rev,
        )) {
            continue;
        }
        let rev = i64::try_from(src.rev).map_err(|_| Error::Invalid)?;
        let ok: bool = db(tx.query_row(
            "select exists(
                select 1 from memory_sources s
                where s.instance=?1 and s.kind=?2 and s.id=?3 and s.rev=?4 and s.state='active'
                  and not exists(
                      select 1 from memory_meta mm
                      where mm.instance=s.instance and mm.kind=s.kind and mm.id=s.id
                        and mm.status<>'active'
                  )
                  and not exists(
                      select 1 from memory_times mt
                      where mt.instance=s.instance and mt.kind=s.kind and mt.id=s.id
                        and (mt.valid_from>?5 or mt.valid_until<=?5)
                  )
                  and not exists(
                      select 1 from memory_truncated_domains td
                      join memory_delete_watermarks w on w.domain=td.domain
                      where td.instance=s.instance and td.kind=s.kind and td.id=s.id and td.rev=s.rev
                        and w.watermark>td.delete_watermark
                  )
                  and not exists(
                      select 1 from memory_supports d
                      left join memory_sources leaf
                        on leaf.instance=d.leaf_instance and leaf.kind=d.leaf_kind and leaf.id=d.leaf_id
                      where d.instance=s.instance and d.kind=s.kind and d.id=s.id and d.rev=s.rev
                        and (leaf.rev is null or leaf.rev<>d.leaf_rev or leaf.state<>'active')
                  )
            )",
            params![src.key.instance, src.key.kind, src.key.id, rev, now],
            |r| r.get(0),
        ))?;
        if !ok {
            return Ok(false);
        }
    }
    Ok(true)
}

fn verify(tx: &Transaction, v: &TurnView, now: i64) -> Result<(), Error> {
    let base_ok: bool = db(tx.query_row(
        "select exists(select 1
         from turns t
         join inbox i on t.input=i.input_id
         join conversations c on c.id=i.conversation
         where t.id=?1 and t.attempt=?2 and t.state='open'
           and c.id=?3
           and (select writer_term from metadata)=?4)",
        params![v.turn, v.attempt, v.audience, v.term],
        |r| r.get(0),
    ))?;
    if !base_ok {
        return Err(Error::Conflict);
    }

    if v.kind == "private" {
        let cur_aud_ver: i64 = db(tx.query_row(
            "select audience_version from conversations where id=?1",
            [&v.audience],
            |r| r.get(0),
        ))?;
        if cur_aud_ver != v.audience_version
            || !v.valid_until.is_none_or(|until| now < until)
            || audience(tx, &v.audience, now)? != v.members
            || !batch_authorized(tx, &v.input, now)?
        {
            return Err(Error::Conflict);
        }
        if let Some(expected_person) = &v.bound_person {
            let cur_person: String = db(tx.query_row(
                "select coalesce((select person from memory_bindings where actor=i.actor),'person:'||i.actor)
                 from inbox i where i.input_id=?1",
                [&v.input],
                |r| r.get(0),
            ))?;
            if cur_person != *expected_person {
                return Err(Error::Conflict);
            }
        }
    } else {
        // Group turns tolerate bystander member join/leave churn; only abort if the group was
        // disabled or any presented input in this turn was recalled/deleted.
        let group_ok: bool = db(tx.query_row(
            "select not exists(select 1 from group_policies where conversation=?1 and enabled=0)
                and not exists(
                    select 1 from turn_inputs ti
                    left join inbox i on i.input_id=ti.input
                    where ti.turn=?2
                      and (i.input_id is null
                           or exists(select 1 from platform_messages pm
                                     where pm.input_id=ti.input and pm.recalled_at is not null))
                )",
            params![v.audience, v.turn],
            |r| r.get(0),
        ))?;
        if !group_ok {
            return Err(Error::Conflict);
        }
    }

    if !sources_valid(tx, v, now)? {
        return Err(Error::Conflict);
    }

    Ok(())
}
fn free(c: &Connection, w: &Window) -> Result<bool, Error> {
    db(c.query_row(
        "select not exists(select 1 from reservations where resource=? and start<? and end>?)",
        params![w.resource, w.end, w.start],
        |r| r.get(0),
    ))
}
fn reference(c: &Connection, v: &TurnView) -> Result<Option<CommitRef>, Error> {
    db(c.query_row(
        "select t.id,t.decision_version,t.reply,d.action
     from turns t
     left
     join delivery d on t.reply=d.message
     where t.id=? and t.state not in ('open','deferred')",
        [&v.turn],
        |r| {
            Ok(CommitRef {
                turn: r.get(0)?,
                decision_version: r.get(1)?,
                message: r.get(2)?,
                action: r.get(3)?,
            })
        },
    )
    .optional())
}
fn is_debug_command(text: &str) -> bool {
    let t = text.trim();
    t == "/debug" || t.starts_with("/debug ")
}

fn is_command_text(text: &str) -> bool {
    let t = text.trim();
    t.starts_with('/')
        || silian_memory::command(t).is_some()
        || is_debug_command(t)
        || super::migration::is_business_command(t)
}

/// Record the origin (`llm_chat`/`command`/`debug`/`summary`/`proactive`) of an emitted
/// `assistant_message` in `v22` `event_origins` so `load_history_rounds` can cleanly exclude
/// command/debug outputs and their triggering inputs without fragile text heuristics.
pub(crate) fn record_event_origin_in_tx(
    tx: &Transaction,
    message_id: &str,
    input_id: Option<&str>,
    origin: ReplyOrigin,
    now: i64,
) -> Result<(), Error> {
    db(tx.execute(
        "insert or replace into event_origins(message_id, input_id, origin, created_at)
         values(?1, ?2, ?3, ?4)",
        params![message_id, input_id, origin.as_str(), now],
    ))?;
    Ok(())
}

/// Enqueue a lightweight `[debug]` diagnostic message for an authorized conversation when
/// per-conversation debug mode is enabled. Never updates group cooldown/fatigue timestamps.
pub(super) fn enqueue_debug_notice_in_tx(
    tx: &Transaction,
    conv: &str,
    input_id: Option<&str>,
    text: &str,
    now: i64,
) -> Result<(String, String), Error> {
    let mid = uid();
    let aid = uid();
    db(tx.execute("update conversations set head=head+1 where id=?1", [conv]))?;
    db(tx.execute(
        "insert into events(message_id,conversation,seq,input_id,kind,body,occurred_at,audience_version)
         select ?1,id,head,?2,'assistant_message',?3,?4,audience_version
         from conversations
         where id=?5",
        params![mid, input_id, text, now, conv],
    ))?;
    record_event_origin_in_tx(tx, &mid, input_id, ReplyOrigin::Debug, now)?;
    db(tx.execute(
        "insert into event_readers
         select distinct ?1,actor
         from members
         where conversation=?2 and since<=?3 and (until is null or until>?3)",
        params![mid, conv, now],
    ))?;
    db(tx.execute(
        "insert into delivery(action,message,state) values(?1,?2,'pending')",
        params![aid, mid],
    ))?;
    super::onebot::record_delivery_route(tx, &aid, conv)?;
    db(tx.execute(
        "insert into memory_action_policy values(?1,coalesce((select rev from memory_policy_epoch),0),null)",
        [&aid],
    ))?;
    Ok((mid, aid))
}

/// Build completed authorized conversation rounds from committed `events` ONLY.
/// Strictly excludes `_checkpoint` markers, unapproved drafts, `review_reasons`, skipped inputs,
/// blank empty-body stubs, and historical system entries.
fn load_history_rounds(
    tx: &Transaction,
    audience: &str,
    conv_kind: &str,
    now: i64,
    tz_offset_ms: i64,
    exclude_turn: &str,
) -> Result<Vec<HistoryRound>, Error> {
    let route_opt = if conv_kind == "group" {
        let (_, ri, sid, _, _) = super::onebot::lookup_conversation_route(tx, audience)?;
        Some(Route {
            instance: ri,
            self_id: sid,
        })
    } else {
        None
    };
    let is_group = conv_kind == "group";
    let vision_enabled = super::vision::load_vision_config_in_tx(tx)?.0.enabled;
    let mut stmt = db(tx.prepare(
        "select e.seq,
                e.kind,
                e.body,
                e.message_id,
                coalesce(i.instance,'local:dev'),
                coalesce(s.rev,1),
                coalesce(i.actor,''),
                pm.segments_json,
                mr.target_message_id,
                e.occurred_at
         from events e
         left join inbox i on i.input_id=e.input_id
         left join memory_sources s on s.instance=coalesce(i.instance,'local:dev') and s.kind='message' and s.id=e.message_id
         left join platform_messages pm on pm.message_id=e.message_id
         left join message_replies mr on mr.message_id=e.message_id
         where e.conversation=?1
           and e.kind in ('user_message','assistant_message')
           and (
               i.disposition is null
               or i.disposition not in ('skipped', 'filtered')
               or (
                   ?4 = 1
                   and coalesce(i.disposition, '') != 'filtered'
                   and pm.recalled_at is null
                   and length(trim(e.body)) = 0
                   and exists(
                       select 1 from message_media mm
                       where mm.message_id = e.message_id
                         and mm.status != 'deleted'
                   )
               )
           )
           and e.body not like '[debug] %'
           and not exists(
               select 1 from event_origins eo
               where eo.message_id=e.message_id
                 and eo.origin in ('command','debug')
           )
           and not exists(
               select 1 from event_origins eo
               where e.input_id is not null
                 and eo.input_id=e.input_id
                 and (
                     eo.origin='command'
                     or (
                         eo.origin='debug'
                         and (
                             e.kind='assistant_message'
                             or ltrim(e.body) like '/%'
                         )
                     )
                 )
           )
           and not exists(
               select 1 from inbox di
               where di.input_id=e.input_id
                 and (trim(di.payload)='/debug' or ltrim(di.payload) like '/debug %')
           )
           and (e.input_id is null or e.input_id not in (select input from turn_inputs where turn=?3))
           and e.seq > coalesce(
               (
                   select max(hc.anchor_seq) from history_checkpoints hc
                   where hc.conversation=?1 and hc.status='anchored'
                     and hc.reason in ('user_reset', 'provider_content_filter')
               ),
               0
           )
           and not exists(
               select 1 from inbox ri
               where ri.input_id=e.input_id
                 and (
                     trim(ri.payload)='/reset' or ltrim(ri.payload) like '/reset %'
                     or trim(ri.payload)='/重置' or ltrim(ri.payload) like '/重置 %'
                     or trim(ri.payload)='/life' or ltrim(ri.payload) like '/life %'
                     or trim(ri.payload)='/生活' or ltrim(ri.payload) like '/生活 %'
                     or trim(ri.payload)='/mc' or ltrim(ri.payload) like '/mc %'
                     or trim(ri.payload)='/draw' or ltrim(ri.payload) like '/draw %'
                     or trim(ri.payload)='/画图' or ltrim(ri.payload) like '/画图 %'
                     or trim(ri.payload)='#查询' or ltrim(ri.payload) like '#查询%'
                 )
           )
           and (s.state is null or s.state='active')
           and not exists(
               select m.actor from members m
               where m.conversation=?1 and m.since<=?2 and (m.until is null or m.until>?2)
               except select r.actor from event_readers r where r.message_id=e.message_id
           )
         order by e.seq desc limit 24",
    ))?;
    struct HistRow {
        seq: i64,
        kind: String,
        body: String,
        mid: String,
        inst: String,
        rev: i64,
        actor: String,
        segs_json: Option<String>,
        reply_mid: Option<String>,
        occurred_at: i64,
    }
    let mut rows: Vec<HistRow> = db(db(stmt.query_map(
        params![audience, now, exclude_turn, i64::from(is_group)],
        |r| {
            Ok(HistRow {
                seq: r.get(0)?,
                kind: r.get(1)?,
                body: r.get(2)?,
                mid: r.get(3)?,
                inst: r.get(4)?,
                rev: r.get(5)?,
                actor: r.get(6)?,
                segs_json: r.get(7)?,
                reply_mid: r.get(8)?,
                occurred_at: r.get(9)?,
            })
        },
    ))?
    .collect())?;
    rows.reverse();

    let mut rounds: Vec<HistoryRound> = Vec::new();
    let mut cur: Option<HistoryRound> = None;
    for HistRow {
        seq,
        kind,
        body,
        mid,
        inst,
        rev,
        actor,
        segs_json,
        reply_mid,
        occurred_at,
    } in rows
    {
        let body = if kind == "user_message" {
            let media_label = super::vision::resolve_message_media_label_in_tx(
                tx,
                &mid,
                is_group && vision_enabled,
            )?;
            super::vision::combine_body_and_media_label(&body, media_label.as_deref())
        } else {
            body
        };
        if body.trim().is_empty() {
            continue;
        }
        let round_time_label = silian_world::format_memory_time_tag(occurred_at, now, tz_offset_ms);
        if kind == "user_message" {
            if let Some(prev) = cur.take() {
                rounds.push(prev);
            }
            let content = if conv_kind == "group"
                && let Some(route) = &route_opt
            {
                let sender = super::onebot::resolve_actor_display_label_in_tx(
                    tx,
                    Some(audience),
                    &actor,
                    None,
                )?;
                let (mut targets, reply_target) = super::onebot::extract_message_targets_in_tx(
                    tx,
                    audience,
                    route,
                    segs_json.as_deref(),
                    reply_mid.as_deref(),
                )?;
                if let Some(rt) = reply_target {
                    targets.push(rt);
                }
                let target_str = if targets.is_empty() {
                    "open".to_owned()
                } else {
                    targets.join("+")
                };
                format!("[{sender} -> {target_str}]: {body}")
            } else {
                body
            };
            cur = Some(HistoryRound {
                seq_start: seq,
                seq_end: seq,
                messages: vec![WireMessage::User { content }],
                leaf_refs: vec![silian_memory::SourceRef {
                    key: silian_memory::SourceKey {
                        instance: inst,
                        kind: "message".into(),
                        id: mid,
                    },
                    rev: rev.max(1) as u64,
                }],
                time_label: round_time_label,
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
                    time_label: round_time_label,
                });
            }
        }
    }
    if let Some(last) = cur {
        rounds.push(last);
    }
    Ok(rounds)
}

impl DecisionStore for Store {
    fn finished(&self, v: &TurnView) -> Result<Option<CommitRef>, Error> {
        if self.term != v.term {
            return Err(Error::Conflict);
        }
        let c = self.db.lock().map_err(|_| Error::Unavailable)?;
        reference(&c, v)
    }
    fn begin_attempt(&self, now: i64) -> Result<Option<TurnView>, Error> {
        // Settle any already-running activity step boundaries before processing an inbound turn
        // at the same timestamp (e.g., T+10m finishes step 1 right before a-call pauses the activity).
        let _ = self.settle_running_activity(now)?;

        let prechecked_proofs: Option<(ActorId, Vec<silian_policy::MembershipProof>)> = if self
            .membership
            .is_some()
        {
            let (actor_inst_opt, groups) = {
                let c = self.db.lock().map_err(|_| Error::Unavailable)?;
                let backlog: bool = db(c.query_row(
                        "select not exists(select 1 from turns where state='open')
                         and (select count(*) from inbox where disposition='pending' and conversation='dm-a')>=2
                         and exists(select 1 from inbox where disposition='pending' and conversation='g')",
                        [],
                        |r| r.get(0),
                    ))?;
                let actor_inst_opt: Option<(String, String)> = db(c
                        .query_row(
                            "select i.actor,i.instance from inbox i
                             left join memory_bindings b on b.actor=i.actor
                             left join global_social_states ss on ss.person_id=coalesce(b.person,'person:'||i.actor)
                             where i.disposition in ('pending','presented','deferred') and (i.wake_at is null or i.wake_at<=?1)
                             order by (i.input_id in (select input from turns where state='open')) desc,
                                      (i.disposition='presented') desc,
                                      (?2 and i.conversation='dm-a') desc,
                                      coalesce(ss.trust+ss.warmth+ss.familiarity-ss.tension, 7000) desc,
                                      i.receive_order limit 1",
                            params![now, backlog],
                            |r| Ok((r.get(0)?, r.get(1)?)),
                        )
                        .optional())?;
                let mut stmt =
                    db(c.prepare("select id from conversations where kind='group' order by id"))?;
                let groups: Vec<ConversationId> =
                    db(db(stmt.query_map([], |r| Ok(ConversationId(r.get(0)?))))?.collect())?;
                (actor_inst_opt, groups)
            };
            actor_inst_opt.map(|(a, inst)| {
                let actor = ActorId(a);
                let proofs = self.verify_candidate_groups(&actor, &inst, &groups, now);
                (actor, proofs)
            })
        } else {
            None
        };

        let typing_snapshot = self.snapshot_active_typing();
        let mut pending_declines: Vec<(String, i64)> = Vec::new();
        let out = self.write(|tx| {
            let mut chosen: Option<(String, String, String, String, bool, String, ChatBatchingConfig)> = None;
            let mut backlog;
            loop {
                backlog = db(tx.query_row(
                    "select not exists(select 1 from turns where state='open')
                     and (select count(*) from inbox where disposition='pending' and conversation='dm-a')>=2
                     and exists(select 1 from inbox where disposition='pending' and conversation='g')",
                    [],
                    |r| r.get(0),
                ))?;
                // Select next input using only envelope metadata, open-turn status, commitments,
                // and occasion-scoped social priority (never reading unopened message bodies!).
                struct PendingRow {
                    input: String,
                    audience: String,
                    body: String,
                    input_instance: String,
                    mention_flag: i64,
                    input_actor: String,
                    known_at_opt: Option<i64>,
                    received_at: i64,
                }
                let pending: Option<PendingRow> = db(tx
                    .query_row(
                        "select i.input_id,i.conversation,i.payload,i.instance,coalesce(im.mention_self,0),i.actor,i.known_at,i.received_at
                         from inbox i
                         left join inbox_meta im on im.input_id=i.input_id
                         left join memory_bindings b on b.actor=i.actor
                         left join global_social_states ss on ss.person_id=coalesce(b.person,'person:'||i.actor)
                         where i.disposition in ('pending','presented','deferred')
                           and (i.wake_at is null or i.wake_at<=?1)
                         order by (i.input_id in (select input from turns where state='open')) desc,
                                  (i.disposition='presented') desc,
                                  (?2 and i.conversation='dm-a') desc,
                                  (exists(select 1 from world_commitments wc where wc.beneficiary=i.actor and wc.state='made' and wc.start>=?1 and wc.start<=?1+7200000)) desc,
                                  coalesce(ss.trust+ss.warmth+ss.familiarity-ss.tension, 7000) desc,
                                  i.receive_order limit 1",
                        params![now, backlog],
                        |r| {
                            Ok(PendingRow {
                                input: r.get(0)?,
                                audience: r.get(1)?,
                                body: r.get(2)?,
                                input_instance: r.get(3)?,
                                mention_flag: r.get(4)?,
                                input_actor: r.get(5)?,
                                known_at_opt: r.get(6)?,
                                received_at: r.get(7)?,
                            })
                        },
                    )
                    .optional())?;
                let Some(PendingRow {
                    input,
                    audience,
                    body,
                    input_instance,
                    mention_flag,
                    input_actor,
                    known_at_opt,
                    received_at,
                }) = pending
                else {
                    break;
                };
                // Defense-in-depth: skip any unpresented pending input whose platform message was recalled.
                if known_at_opt.is_none() {
                    let is_recalled: bool = db(tx.query_row(
                        "select exists(select 1 from platform_messages where input_id=?1 and recalled_at is not null)",
                        [&input],
                        |r| r.get(0),
                    ))?;
                    if is_recalled {
                        db(tx.execute(
                            "update inbox set disposition='recalled', wake_at=null where input_id=?1 and disposition='pending' and known_at is null",
                            [&input],
                        ))?;
                        append(tx, json!({"recalled_unpresented": input}))?;
                        continue;
                    }
                }
                if !batch_authorized(tx, &input, now)? {
                    db(tx.execute(
                        "update inbox set disposition='denied'
                         where input_id=?1 or input_id in (select ti.input from turn_inputs ti join turns t on t.id=ti.turn where t.input=?1)",
                        [&input],
                    ))?;
                    db(tx.execute(
                        "update turns set state='denied',decision_version=(select basis from revisions) where input=?",
                        [&input],
                    ))?;
                    append(tx, json!({"denied":input}))?;
                    continue;
                }
                let batching = self.batching_for_conversation_in_tx(tx, &audience)?;
                let conv_kind: String = db(tx.query_row(
                    "select kind from conversations where id=?",
                    [&audience],
                    |r| r.get(0),
                ))?;
                // Defense-in-depth: independent self-protection gate Block check (treats Owner identically!).
                let sender_person_id = super::world::resolve_person_id_in_tx(tx, &input_actor)?;
                let sender_gate = super::mood_protection::load_protection_gate_in_tx(
                    tx,
                    &sender_person_id,
                    now,
                )?;
                if sender_gate.blocks_inbound() {
                    db(tx.execute(
                        "update inbox set disposition='silent', wake_at=null where input_id=?",
                        [&input],
                    ))?;
                    append(
                        tx,
                        json!({
                            "protection_gate_blocked": input,
                            "person_id": sender_person_id,
                            "gate_level": sender_gate.as_str(),
                        }),
                    )?;
                    tracing::info!(
                        conv = %audience,
                        input_id = %input,
                        person_id = %sender_person_id,
                        "inbound turn blocked by social_protection_gates (Block)"
                    );
                    continue;
                }
                // Pre-LLM typing anti-interruption gate (M3-D1): when an authorized private peer
                // is actively typing, defer unpresented non-command pending rows BEFORE opening
                // a turn / invoking the LLM, strictly respecting `private_max_wait_ms`.
                if conv_kind == "private"
                    && known_at_opt.is_none()
                    && batching.private_debounce_ms > 0
                    && !body.trim_start().starts_with('/')
                    && let Some(&typing_ts) = typing_snapshot.get(&audience)
                {
                    let extend_ms = batching.private_typing_extend_ms.max(3_500);
                    if typing_ts <= now && now.saturating_sub(typing_ts) < extend_ms {
                        let has_open_turn: bool = db(tx.query_row(
                            "select exists(
                                 select 1 from turns t
                                 join inbox i on i.input_id = t.input
                                 where i.conversation = ?1 and t.state = 'open'
                             )",
                            [&audience],
                            |r| r.get(0),
                        ))?;
                        let has_active_presence_deferral: bool = db(tx.query_row(
                            "select exists(
                                 select 1 from inbox_presence_deferrals d
                                 join inbox i on i.input_id = d.input_id
                                 where d.conversation = ?1
                                   and d.state = 'deferred'
                                   and i.disposition in ('pending', 'deferred')
                                   and i.known_at is null
                             )",
                            [&audience],
                            |r| r.get(0),
                        ))?;
                        if !has_open_turn && !has_active_presence_deferral {
                            let batch_start_ms: i64 = db(tx.query_row(
                                "select coalesce(min(received_at), ?2)
                                 from inbox
                                 where conversation = ?1
                                   and disposition = 'pending'
                                   and known_at is null",
                                params![audience, received_at],
                                |r| r.get(0),
                            ))?;
                            let hard_cap =
                                batch_start_ms.saturating_add(batching.private_max_wait_ms);
                            if now < hard_cap {
                                let new_wake = typing_ts
                                    .saturating_add(extend_ms)
                                    .max(now.saturating_add(500))
                                    .min(hard_cap);
                                db(tx.execute(
                                    "update inbox set wake_at = ?1
                                     where conversation = ?2
                                       and disposition = 'pending'
                                       and known_at is null
                                       and ltrim(payload) not like '/%'",
                                    params![new_wake, audience],
                                ))?;
                                tracing::info!(
                                    conv = %audience,
                                    input_id = %input,
                                    new_wake,
                                    hard_cap,
                                    "pre-llm typing gate deferred private pending batch"
                                );
                                continue;
                            }
                        }
                    }
                }
                let mut trigger_kind = "direct".to_owned();
                if conv_kind == "group" {
                    // Defense-in-depth: re-check actor safety blocklist/cooldown before opening a turn.
                    let (ck_g, ri_g, sid_g, _, _) =
                        super::onebot::lookup_conversation_route(tx, &audience)?;
                    if ck_g == "onebot"
                        && !super::migration::is_owner_actor_for_instance(
                            tx,
                            &input_actor,
                            &input_instance,
                        )?
                        && super::admin_store::is_actor_safety_silenced_in_tx(
                            tx,
                            &ri_g,
                            &sid_g,
                            &input_actor,
                            now,
                        )?
                    {
                        db(tx.execute(
                            "update inbox set disposition='silent', wake_at=null where input_id=?",
                            [&input],
                        ))?;
                        append(
                            tx,
                            json!({"group_silent":input,"reason":"ActorSafetySilenced"}),
                        )?;
                        tracing::info!(
                            conv = %audience,
                            input_id = %input,
                            verdict = "ActorSafetySilenced",
                            "group trigger silenced by actor_safety"
                        );
                        continue;
                    }
                    // Decoupled command-only group: ordinary group chat is OFF, but a slash command
                    // was explicitly admitted at ingress via per-group `feature_gates` (e.g. plugin
                    // features) or Owner privilege. Bypass chat-only membership sync & group-chat
                    // trigger evaluation; `Runtime` enforces fail-closed silent if no command matches.
                    if is_command_text(&body) && !self.is_group_chat_enabled(&audience) {
                        chosen = Some((
                            input,
                            audience,
                            body,
                            input_instance,
                            mention_flag != 0,
                            "direct".into(),
                            batching,
                        ));
                        break;
                    }
                    // For OneBot groups, skip stale inbox items if the group was disabled/revoked,
                    // and apply capped exponential backoff when membership verification is pending
                    // to prevent 500ms journal write amplification.
                    if input_instance.starts_with("onebot:") {
                        if !self.is_group_chat_enabled(&audience) {
                            db(tx.execute(
                                "update inbox set disposition='skipped',wake_at=null where input_id=?1",
                                [&input],
                            ))?;
                            continue;
                        }
                        if self.group_sync_valid(&audience).is_none() {
                            let age_ms = now.saturating_sub(received_at);
                            let backoff_ms = if age_ms < 10_000 {
                                2_000
                            } else if age_ms < 60_000 {
                                10_000
                            } else if age_ms < 600_000 {
                                30_000
                            } else {
                                60_000
                            };
                            db(tx.execute(
                                "update inbox set disposition='deferred',wake_at=?1 where input_id=?2",
                                params![now.saturating_add(backoff_ms), input],
                            ))?;
                            continue;
                        }
                    }
                    let policy = super::world::load_group_policy(tx, &audience)?;
                    let mut addressing = self.resolve_group_addressing_in_tx(
                        tx,
                        &input,
                        &audience,
                        &body,
                        mention_flag != 0,
                        &input_instance,
                    )?;
                    // If a group micro-window batch contains a direct mention/reply-to-self later in
                    // the same ready batch, promote the batch addressing accordingly.
                    if addressing == GroupAddressing::OpenFloor
                        && batching.group_batch_window_ms > 0
                    {
                        let mut b_stmt = db(tx.prepare(
                            "select i.input_id, i.payload, i.instance, coalesce(im.mention_self, 0)
                             from inbox i
                             left join inbox_meta im on im.input_id=i.input_id
                             where i.conversation=?1 and i.disposition='pending'
                               and (i.wake_at is null or i.wake_at<=?2)
                               and i.input_id<>?3",
                        ))?;
                        let peers: Vec<(String, String, String, i64)> = db(db(b_stmt.query_map(
                            params![audience, now, input],
                            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
                        ))?
                        .collect())?;
                        for (pid_in, pbody, pinst, pment) in peers {
                            let paddr = self.resolve_group_addressing_in_tx(
                                tx,
                                &pid_in,
                                &audience,
                                &pbody,
                                pment != 0,
                                &pinst,
                            )?;
                            if matches!(
                                paddr,
                                GroupAddressing::DirectMentionSelf | GroupAddressing::ReplyToSelf
                            ) {
                                addressing = paddr;
                                break;
                            }
                        }
                    }
                    let heat = super::onebot::load_group_heat_in_tx(tx, &audience, now, &batching)?;
                    let aliases = super::onebot::load_persona_aliases_in_tx(tx)?;
                    let two_party = super::onebot::detect_recent_two_party_exchange_in_tx(
                        tx,
                        &audience,
                        &input,
                        &input_actor,
                        batching.group_followup_window_ms,
                        now,
                    )?;
                    let decline_until = self.group_decline_until_in_tx(
                        tx,
                        &audience,
                        policy.cooldown_ms,
                        now,
                    )?;
                    let join_cfg = GroupNaturalJoinConfig {
                        natural_join: batching.group_natural_join,
                        followup_window_ms: batching.group_followup_window_ms,
                        density_window_ms: batching.group_density_window_ms,
                        density_max_replies: batching.group_density_max_replies,
                        fatigue_halflife_ms: batching.group_fatigue_halflife_ms,
                    };
                    let eff_gate =
                        super::life_parity::load_effective_group_gate_in_tx(tx, &audience)?;
                    let sender_social_opt = super::world::load_decayed_global_social_state_in_tx(
                        tx,
                        &sender_person_id,
                        now,
                    )?;
                    let group_policy_dec = if sender_social_opt.is_some()
                        || sender_gate != ProtectionGateLevel::None
                    {
                        let st = sender_social_opt.unwrap_or(SocialState {
                            familiarity: 1000,
                            trust: 3000,
                            warmth: 3000,
                            tension: 0,
                            caution_habit: false,
                        });
                        let mood_base =
                            super::mood_protection::load_or_init_persistent_mood_in_tx(tx, now)?;
                        let wl_opt = super::world_life::load_saved_life_state_in_tx(tx)?;
                        let phys = match wl_opt.as_ref() {
                            Some(w) => MoodPhysiologyInput::from_world_life(w, false, false),
                            None => MoodPhysiologyInput::neutral(Presence::Idle, false, false),
                        };
                        let decayed = decay_mood(&mood_base, &physiology_equilibrium(&phys), now);
                        Some(evaluate_policy_decision(
                            relationship_tier(&st),
                            "group",
                            &decayed,
                            sender_gate,
                        ))
                    } else {
                        None
                    };
                    let verdict = evaluate_group_trigger_v2(&GroupTriggerInput {
                        policy: &policy,
                        join_cfg: &join_cfg,
                        heat: &heat,
                        addressing,
                        sender_actor: &input_actor,
                        text: &body,
                        is_command: is_command_text(&body),
                        persona_aliases: &aliases,
                        recent_two_party_exchange: two_party,
                        explicit_decline_until: decline_until,
                        now,
                        group_gate: eff_gate.enabled.then_some(&eff_gate),
                        prob_seed: &input,
                        policy_decision: group_policy_dec.as_ref(),
                    });
                    tracing::info!(
                        conv = %audience,
                        input_id = %input,
                        addressing = ?addressing,
                        verdict = ?verdict,
                        "group trigger evaluated"
                    );
                    match verdict {
                        GroupTriggerVerdict::SkipDisabled => {
                            // Never open or adopt disabled group messages: known_at remains NULL!
                            db(tx.execute(
                                "update inbox set disposition='skipped', wake_at=null where input_id=?",
                                [&input],
                            ))?;
                            append(tx, json!({"skipped_disabled_group":input}))?;
                            if self.is_debug_conversation(&audience) {
                                let _ = enqueue_debug_notice_in_tx(
                                    tx,
                                    &audience,
                                    Some(&input),
                                    &format!("[debug] 未进入模型 | stage=group_gate | reason={verdict:?}"),
                                    now,
                                )?;
                            }
                            continue;
                        }
                        GroupTriggerVerdict::SilenceExplicitDecline => {
                            let until = now.saturating_add(policy.cooldown_ms.max(120_000));
                            pending_declines.push((audience.clone(), until));
                            db(tx.execute(
                                "update inbox set disposition='silent', wake_at=null where input_id=?",
                                [&input],
                            ))?;
                            append(
                                tx,
                                json!({"group_silent":input,"reason":format!("{verdict:?}")}),
                            )?;
                            if self.is_debug_conversation(&audience) {
                                let _ = enqueue_debug_notice_in_tx(
                                    tx,
                                    &audience,
                                    Some(&input),
                                    &format!("[debug] 未进入模型 | stage=group_gate | reason={verdict:?}"),
                                    now,
                                )?;
                            }
                            continue;
                        }
                        GroupTriggerVerdict::SilenceNotMentioned
                        | GroupTriggerVerdict::SilenceCooldown
                        | GroupTriggerVerdict::SilenceAddressedToOther
                        | GroupTriggerVerdict::SilenceDensityLimit
                        | GroupTriggerVerdict::SilenceLowSignal
                        | GroupTriggerVerdict::SilenceFatigue
                        | GroupTriggerVerdict::SilenceNoJoinSignal
                        | GroupTriggerVerdict::SilenceAdversarial => {
                            db(tx.execute(
                                "update inbox set disposition='silent', wake_at=null where input_id=?",
                                [&input],
                            ))?;
                            append(
                                tx,
                                json!({"group_silent":input,"reason":format!("{verdict:?}")}),
                            )?;
                            if self.is_debug_conversation(&audience) {
                                let _ = enqueue_debug_notice_in_tx(
                                    tx,
                                    &audience,
                                    Some(&input),
                                    &format!("[debug] 未进入模型 | stage=group_gate | reason={verdict:?}"),
                                    now,
                                )?;
                            }
                            continue;
                        }
                        GroupTriggerVerdict::Respond => {
                            trigger_kind = "direct".into();
                        }
                        GroupTriggerVerdict::RespondKeyword => {
                            trigger_kind = "keyword_gate".into();
                        }
                        GroupTriggerVerdict::RespondNaturalJoin
                        | GroupTriggerVerdict::RespondProbabilistic => {
                            trigger_kind = "natural_join".into();
                        }
                    }
                }
                chosen = Some((
                    input,
                    audience,
                    body,
                    input_instance,
                    mention_flag != 0,
                    trigger_kind,
                    batching,
                ));
                break;
            }
            let Some((
                input,
                audience,
                body,
                input_instance,
                _mention_flag,
                trigger_kind,
                batching,
            )) = chosen
            else {
                return Ok(None);
            };
            let (kind, audience_version): (String, i64) = db(tx.query_row(
                "select kind,audience_version from conversations where id=?",
                [&audience],
                |r| Ok((r.get(0)?, r.get(1)?)),
            ))?;
            // Pause any currently running life activity cleanly before opening this inbound turn.
            super::world::pause_running_for_inbound(tx, &input, &kind, now)?;

            db(tx.execute(
                "insert into turns(id,input,attempt)
                 values(?,?,1)
                 on conflict(input) do update
                 set attempt=attempt+1,state='open'",
                params![uid(), input],
            ))?;
            db(tx.execute(
                "update inbox set known_at=coalesce(known_at,?),disposition='presented',wake_at=null where input_id=?",
                params![now, input],
            ))?;
            db(tx.execute(
                "update inbox_presence_deferrals set state='woken_due', updated_at_ms=?1
                 where input_id=?2 and state='deferred'",
                params![now, input],
            ))?;
            let (turn, attempt): (String, i64) = db(tx.query_row(
                "select id,attempt from turns where input=?",
                [&input],
                |r| Ok((r.get(0)?, r.get(1)?)),
            ))?;
            db(tx.execute(
                "update calls set state='canceled' where turn=? and state='running'",
                [&turn],
            ))?;
            db(tx.execute(
                "insert into attempts values(?,?,?,?)",
                params![turn, attempt, self.term, now],
            ))?;
            db(tx.execute(
                "insert or ignore into turn_inputs values(?,?,0)",
                params![turn, input],
            ))?;
            let mut next_pos: i64 = db(tx.query_row(
                "select coalesce(max(position), 0) + 1 from turn_inputs where turn=?1",
                [&turn],
                |r| r.get(0),
            ))?;
            let has_presence_deferral: bool = db(tx.query_row(
                "select exists(select 1 from inbox_presence_deferrals where input_id=?1)",
                [&input],
                |r| r.get(0),
            ))?;
            let use_private_batching =
                kind == "private" && (batching.private_debounce_ms > 0 || has_presence_deferral);
            let use_group_batching =
                kind == "group" && (batching.group_batch_window_ms > 0 || has_presence_deferral);
            if (use_private_batching || use_group_batching)
                && !is_command_text(&body)
                && !body.trim().starts_with('/')
            {
                let max_extra: i64 = if use_group_batching {
                    (batching.group_batch_max_messages.saturating_sub(1)) as i64
                } else {
                    11
                };
                if max_extra > 0 {
                    // Once a conversation actually opens a turn to reply, absorb all unread
                    // non-command pending/deferred messages already in that room (even if a
                    // trailing message had a slightly later wake_at from staggered arrival),
                    // preventing follow-up duplicate replies to messages already seen in events.
                    let sql = if use_private_batching {
                        "select i.input_id from inbox i join inbox first on first.input_id=?1
                         where i.conversation=first.conversation and i.actor=first.actor
                           and i.disposition in ('pending','deferred') and i.known_at is null
                           and i.input_id<>?1
                           and i.input_id not in (select input from turn_inputs where turn=?2)
                           and ltrim(i.payload) not like '/%'
                         order by i.receive_order limit ?3"
                    } else {
                        "select i.input_id from inbox i join inbox first on first.input_id=?1
                         where i.conversation=first.conversation
                           and i.disposition in ('pending','deferred') and i.known_at is null
                           and i.input_id<>?1
                           and i.input_id not in (select input from turn_inputs where turn=?2)
                           and ltrim(i.payload) not like '/%'
                         order by i.receive_order limit ?3"
                    };
                    let mut c_stmt = db(tx.prepare(sql))?;
                    let extra_ids: Vec<String> = db(db(c_stmt.query_map(
                        params![input, turn, max_extra],
                        |r| r.get(0),
                    ))?
                    .collect())?;
                    for extra in extra_ids {
                        let is_recalled: bool = db(tx.query_row(
                            "select exists(select 1 from platform_messages where input_id=?1 and recalled_at is not null)",
                            [&extra],
                            |r| r.get(0),
                        ))?;
                        if is_recalled {
                            db(tx.execute(
                                "update inbox set disposition='recalled', wake_at=null where input_id=?1 and disposition='pending' and known_at is null",
                                [&extra],
                            ))?;
                            append(tx, json!({"recalled_unpresented": extra}))?;
                            continue;
                        }
                        if is_member(tx, &extra, now)? {
                            let same_readers: bool = db(tx.query_row(
                                "with readers as (
                                select e.input_id,r.actor from events e join event_readers r using(message_id)
                                where e.kind='user_message' and e.input_id in (?1,?2))
                                select not exists(select actor from readers group by actor having count(distinct input_id)<>2)",
                                params![input, extra],
                                |r| r.get(0),
                            ))?;
                            if same_readers {
                                db(tx.execute(
                                    "insert or ignore into turn_inputs values(?,?,?)",
                                    params![turn, extra, next_pos],
                                ))?;
                                next_pos += 1;
                                db(tx.execute(
                                    "update inbox set known_at=coalesce(known_at,?),disposition='presented',wake_at=null where input_id=?",
                                    params![now, extra],
                                ))?;
                                db(tx.execute(
                                    "update inbox_presence_deferrals set state='woken_due', updated_at_ms=?1
                                     where input_id=?2 and state='deferred'",
                                    params![now, extra],
                                ))?;
                            }
                        }
                    }
                }
            } else if (backlog || kind == "group") && !is_command_text(&body) {
                let candidate: Option<String> = db(tx
                    .query_row(
                        "select i.input_id from inbox i join inbox first on first.input_id=?1
                         where i.conversation=first.conversation and i.actor=first.actor
                           and i.disposition='pending'
                           and ltrim(i.payload) not like '/记忆%'
                           and ltrim(i.payload) not like '/lmem %'
                           and ltrim(i.payload) not like '/生活%'
                         order by i.receive_order limit 1",
                        [&input],
                        |r| r.get(0),
                    )
                    .optional())?;
                if let Some(second) = candidate
                    && is_member(tx, &second, now)?
                {
                    let same_readers: bool = db(tx.query_row(
                        "with readers as (
                        select e.input_id,r.actor from events e join event_readers r using(message_id)
                        where e.kind='user_message' and e.input_id in (?1,?2))
                        select not exists(select actor from readers group by actor having count(distinct input_id)<>2)",
                        params![input, second],
                        |r| r.get(0),
                    ))?;
                    if same_readers {
                        db(tx.execute(
                            "insert or ignore into turn_inputs values(?,?,1)",
                            params![turn, second],
                        ))?;
                        db(tx.execute(
                            "update inbox set known_at=coalesce(known_at,?),disposition='presented' where input_id=?",
                            params![now, second],
                        ))?;
                    }
                }
                if backlog {
                    db(tx.execute(
                        "update inbox
                         set disposition='skipped'
                         where input_id=(select input_id
                         from inbox
                         where conversation='g' and disposition='pending'
                         order by receive_order limit 1)",
                        [],
                    ))?;
                }
            }
            let (_, conv_ri, conv_sid, _, _) =
                super::onebot::lookup_conversation_route(tx, &audience)?;
            let conv_route = Route {
                instance: conv_ri,
                self_id: conv_sid,
            };
            let world_tz_offset_ms: i64 = db(tx
                .query_row("select tz_offset_ms from world_head where id=1", [], |r| {
                    r.get(0)
                })
                .optional())?
            .unwrap_or(silian_world::SHANGHAI_OFFSET_MS);
            let mut batch = db(tx.prepare(
                "select e.message_id,
                        i.input_id,
                        i.actor,
                        i.instance,
                        case when b.person is not null and b.person not like 'person:%' then b.person else i.actor end,
                        b.person,
                        i.payload,
                        coalesce(im.mention_self, 0),
                        pm.segments_json,
                        mr.target_message_id,
                        e.occurred_at
                 from turn_inputs ti
                 join inbox i on i.input_id=ti.input
                 join events e on e.input_id=i.input_id and e.kind='user_message'
                 left join memory_bindings b on b.actor=i.actor
                 left join inbox_meta im on im.input_id=i.input_id
                 left join platform_messages pm on pm.message_id=e.message_id
                 left join message_replies mr on mr.message_id=e.message_id
                 where ti.turn=? order by ti.position",
            ))?;
            struct BatchRow {
                message_id: String,
                input_id: String,
                actor: String,
                instance: String,
                speaker_name: String,
                bound_person: Option<String>,
                text: String,
                mention_flag: i64,
                segs_json: Option<String>,
                reply_target_mid: Option<String>,
                occurred_at: i64,
            }
            let batch_rows: Vec<BatchRow> = db(db(batch.query_map([&turn], |r| {
                Ok(BatchRow {
                    message_id: r.get(0)?,
                    input_id: r.get(1)?,
                    actor: r.get(2)?,
                    instance: r.get(3)?,
                    speaker_name: r.get(4)?,
                    bound_person: r.get(5)?,
                    text: r.get(6)?,
                    mention_flag: r.get(7)?,
                    segs_json: r.get(8)?,
                    reply_target_mid: r.get(9)?,
                    occurred_at: r.get(10)?,
                })
            }))?
            .collect())?;
            drop(batch);

            let eff_gate_for_focus = if kind == "group" {
                Some(super::life_parity::load_effective_group_gate_in_tx(
                    tx, &audience,
                )?)
            } else {
                None
            };
            let mut presented_evidence: Vec<TurnEvidence> = Vec::with_capacity(batch_rows.len());
            let mut presented_messages: Vec<PresentedMessage> =
                Vec::with_capacity(batch_rows.len());
            let mut reply_facts: Vec<String> = Vec::new();
            let mut reply_sources: Vec<silian_memory::SourceRef> = Vec::new();
            let mut row_addressings: Vec<GroupAddressing> = Vec::with_capacity(batch_rows.len());
            let mut direct_addressed_actors: Vec<String> = Vec::new();
            let mut best_focus_score: u8 = 0;
            let mut elected_primary_actor: Option<String> = None;
            let mut prev_presented_occurred_at: Option<i64> = None;

            for row in &batch_rows {
                let speaker_id = if let Some(uid) = row.actor.rsplit_once(":user:").map(|(_, u)| u)
                {
                    format!("user:{uid}")
                } else {
                    format!("local:{}", row.actor)
                };
                let priv_nick = if kind == "private" {
                    self.lookup_private_nick(&row.actor)
                } else {
                    None
                };
                let speaker_label = super::onebot::resolve_actor_display_label_in_tx(
                    tx,
                    (kind == "group").then_some(audience.as_str()),
                    &row.actor,
                    priv_nick.as_deref(),
                )?;
                let mentions = if kind == "group" {
                    let (m, _) = super::onebot::extract_message_targets_in_tx(
                        tx,
                        &audience,
                        &conv_route,
                        row.segs_json.as_deref(),
                        None,
                    )?;
                    m
                } else {
                    Vec::new()
                };
                let resolved_reply = super::onebot::resolve_reply_structured_in_tx(
                    tx,
                    &audience,
                    &row.message_id,
                    now,
                )?;
                let (reply_to_speaker, reply_to_text) = match resolved_reply {
                    Some(res) => {
                        let quote_fact = if res.unexpandable {
                            "[引用不可展开]".to_owned()
                        } else if let Some(author) = &res.author_label {
                            format!("引用[{author}]：{}", res.body)
                        } else {
                            format!("引用内容：{}", res.body)
                        };
                        if !reply_facts.iter().any(|f| f == &quote_fact) {
                            reply_facts.push(quote_fact);
                        }
                        if let Some(sr) = res.source_ref {
                            reply_sources.push(sr);
                        }
                        (res.author_label, Some(res.body))
                    }
                    None => (None, None),
                };
                if !row.text.trim().is_empty() {
                    presented_evidence.push(TurnEvidence {
                        message_id: row.message_id.clone(),
                        speaker: row.speaker_name.clone(),
                        text: row.text.clone(),
                        occurred_at: row.occurred_at,
                    });
                }
                if !row.text.trim().is_empty() || !mentions.is_empty() || reply_to_text.is_some() {
                    let presented_text = if let Some(prev_ts) = prev_presented_occurred_at
                        && row.occurred_at > prev_ts
                        && row.occurred_at.saturating_sub(prev_ts) >= 180_000
                    {
                        let gap_mins = (row.occurred_at.saturating_sub(prev_ts) / 60_000).max(3);
                        if row.text.trim().is_empty() {
                            format!("[间隔约{gap_mins}分钟后]")
                        } else {
                            format!("[间隔约{gap_mins}分钟后] {}", row.text)
                        }
                    } else {
                        row.text.clone()
                    };
                    prev_presented_occurred_at = Some(row.occurred_at);
                    presented_messages.push(PresentedMessage {
                        speaker_id,
                        speaker_label,
                        mentions,
                        reply_to_speaker,
                        reply_to_text,
                        text: presented_text,
                    });
                }
                if kind == "group" {
                    let row_addr = self.resolve_group_addressing_in_tx(
                        tx,
                        &row.input_id,
                        &audience,
                        &row.text,
                        row.mention_flag != 0,
                        &row.instance,
                    )?;
                    row_addressings.push(row_addr);
                    let score = match row_addr {
                        GroupAddressing::DirectMentionSelf | GroupAddressing::ReplyToSelf => {
                            if !direct_addressed_actors.contains(&row.actor) {
                                direct_addressed_actors.push(row.actor.clone());
                            }
                            3u8
                        }
                        GroupAddressing::OpenFloor => {
                            let kw_hit = eff_gate_for_focus.as_ref().is_some_and(|g| {
                                g.enabled && !g.keywords.is_empty() && {
                                    let lower = row.text.to_lowercase();
                                    g.keywords.iter().any(|k| {
                                        let kt = k.trim();
                                        !kt.is_empty() && lower.contains(&kt.to_lowercase())
                                    })
                                }
                            });
                            if kw_hit { 2u8 } else { 1u8 }
                        }
                        GroupAddressing::DirectToOther => 0u8,
                    };
                    if elected_primary_actor.is_none() || score >= best_focus_score {
                        best_focus_score = score;
                        elected_primary_actor = Some(row.actor.clone());
                    }
                } else {
                    row_addressings.push(GroupAddressing::DirectMentionSelf);
                }
            }
            let presented: Vec<String> = if presented_evidence.is_empty() {
                vec!["@self".into()]
            } else {
                presented_evidence.iter().map(|e| e.text.clone()).collect()
            };
            let valid_until = if kind == "private" {
                db(tx.query_row(
                    "select min(boundary)
                     from (select since as boundary
                     from members
                     where conversation=?2 and since>?1
                     union all select valid_from from memory_times where valid_from>?1
                     union all select valid_until from memory_times where valid_until>?1
                     union all select end from reservations where end>?1
                     union all select until
                     from members
                     where conversation=?2 and until>?1)",
                    params![now, audience],
                    |r| r.get(0),
                ))?
            } else {
                db(tx.query_row(
                    "select min(boundary)
                     from (select valid_from as boundary from memory_times where valid_from>?1
                     union all select valid_until from memory_times where valid_until>?1
                     union all select end from reservations where end>?1)",
                    [now],
                    |r| r.get(0),
                ))?
            };
            let revision = db(tx.query_row("select basis from revisions", [], |r| r.get(0)))?;
            let members = self::audience(tx, &audience, now)?;
            let actor = ActorId(db(tx.query_row(
                "select actor from inbox where input_id=?",
                [&input],
                |r| r.get(0),
            ))?);
            let person: Option<String> =
                if kind == "private" && members.as_slice() == [actor.0.as_str()] {
                    Some(db(tx.query_row(
                        "select coalesce((select person from memory_bindings where actor=?1),'person:'||?1)",
                        [&actor.0],
                        |r| r.get(0),
                    ))?)
                } else {
                    None
                };
            let bound_person = person.clone();
            let room = ConversationId(audience.clone());
            let reader = silian_policy::Reader {
                actor: actor.clone(),
                person,
                conversation: room,
                platform: input_instance.clone(),
                purpose: silian_policy::Purpose::Recall,
                route: if input_instance.starts_with("onebot:") {
                    "onebot".into()
                } else {
                    "local".into()
                },
                at: now,
            };
            let personal = kind == "private" && members.as_slice() == [actor.0.as_str()];
            let mut proofs = Vec::new();
            if personal {
                if let Some((pre_actor, pre_proofs)) = &prechecked_proofs
                    && pre_actor == &actor
                {
                    proofs = pre_proofs.clone();
                } else {
                    let mut stmt = db(tx.prepare(
                        "select c.id,c.audience_version,m.until,coalesce(cr.channel_kind,'local')
                         from members m
                         join conversations c on c.id=m.conversation
                         left join conversation_routes cr on cr.conversation=c.id
                         where c.kind='group'
                           and m.actor=?1 and m.since<=?2 and (m.until is null or m.until>?2)",
                    ))?;
                    let raw_groups: Vec<(String, i64, Option<i64>, String)> = db(db(stmt.query_map(
                        params![actor.0, now],
                        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
                    ))?
                    .collect())?;
                    for (gid, epoch, until, ch_kind) in raw_groups {
                        // Conservatively exclude OneBot groups whose membership continuity isn't currently verified.
                        if ch_kind == "onebot" && self.group_sync_valid(&gid).is_none() {
                            continue;
                        }
                        let valid_until = until.unwrap_or(i64::MAX);
                        proofs.push(silian_policy::MembershipProof {
                            group: ConversationId(gid),
                            epoch: epoch.max(0) as u64,
                            valid_until,
                            actor: actor.clone(),
                            platform: input_instance.clone(),
                        });
                    }
                }
            }
            let recall_rooms: Vec<String> = reader.recall_rooms(personal, &proofs);
            let rooms = serde_json::to_string(&recall_rooms).map_err(|_| Error::Unavailable)?;
            let mut public_query = db(tx.prepare(
                "select i.payload from inbox i join events e using(input_id)
                where e.kind='user_message' and i.instance=?4 and i.known_at<=?1
                and i.disposition in ('replied','silent') and i.conversation=?3 and i.conversation in (select value from json_each(?2))
                and ltrim(i.payload) not like '/记忆%' and ltrim(i.payload) not like '/lmem %' and ltrim(i.payload) not like '/生活%'
                and trim(i.payload)<>'/debug' and ltrim(i.payload) not like '/debug %'
                and not exists(select 1 from memory_sources s where s.instance=i.instance and s.kind='message' and s.id=e.message_id)
                and not exists(select m.actor from members m where m.conversation=?3 and m.since<=?1
                    and (m.until is null or m.until>?1) except select r.actor from event_readers r where r.message_id=e.message_id)
                order by (i.conversation=?3) desc,i.receive_order desc limit 32",
            ))?;
            let mut public_facts: Vec<String> = db(db(public_query.query_map(
                params![now, rooms, audience, input_instance],
                |r| r.get(0),
            ))?
            .collect())?;
            public_facts.reverse();
            let mut sources = Vec::new();
            for quote_fact in reply_facts {
                if !public_facts.iter().any(|f| f == &quote_fact) {
                    public_facts.push(quote_fact);
                }
            }
            sources.extend(reply_sources);
            let parsed_cmd = presented.first().and_then(|t| silian_memory::command(t));
            let mem_cfg = self.memory_config();
            let mut summary_plan = None;
            let mut search_plan = None;
            let mut recall_prefilter: Option<RecallPrefilterPlan> = None;
            let mut candidate_facts: Vec<CandidateFact> = Vec::new();
            let mut existing_relations: Vec<String> = Vec::new();

            if let Some(silian_memory::Command::Summary(ids)) = &parsed_cmd {
                summary_plan =
                    super::memory::prepare_summary(tx, &rooms, &audience, now, ids, &input_instance)?;
            } else if let Some(silian_memory::Command::Search(query)) = &parsed_cmd {
                let candidates = super::memory::select(tx, &rooms, &audience, now, None)?;
                let mut c_stmt = db(tx.prepare(
                    "select r.resource,r.start,r.end,i.payload from reservations r
                     join turns t on t.id=r.turn join inbox i on i.input_id=t.input
                     join events e on e.input_id=i.input_id and e.kind='user_message'
                     where r.end>?1 and i.conversation in (select value from json_each(?2))
                     and not exists(select m.actor from members m where m.conversation=?3 and m.since<=?1
                         and (m.until is null or m.until>?1) except select er.actor from event_readers er where er.message_id=e.message_id)
                     order by r.start,r.end",
                ))?;
                let commitments: Vec<String> = db(db(c_stmt.query_map(
                    params![now, rooms, audience],
                    |r| {
                        Ok(format!(
                            "硬承诺[{} {}-{}]：{}",
                            r.get::<_, String>(0)?,
                            r.get::<_, i64>(1)?,
                            r.get::<_, i64>(2)?,
                            r.get::<_, String>(3)?
                        ))
                    },
                ))?
                .collect())?;

                let mut search_candidates = Vec::with_capacity(candidates.len());
                for f in &candidates {
                    let rev = i64::try_from(f.source.rev).unwrap_or(0);
                    let cached_vector: Option<(String, usize, Vec<f32>)> = db(tx
                        .query_row(
                            "select model,dimension,vector,vec_blob from memory_vectors
                             where instance=? and kind=? and id=? and rev=?",
                            params![
                                f.source.key.instance,
                                f.source.key.kind,
                                f.source.key.id,
                                rev
                            ],
                            |r| {
                                Ok((
                                    r.get::<_, String>(0)?,
                                    r.get::<_, i64>(1)?,
                                    r.get::<_, Option<String>>(2)?,
                                    r.get::<_, Option<Vec<u8>>>(3)?,
                                ))
                            },
                        )
                        .optional())?
                    .and_then(|(m, d, vt, vb)| {
                        let (dim, parsed) = super::memory_infra::read_vector_from_row(
                            d,
                            vt.as_deref(),
                            vb.as_deref(),
                        )?;
                        Some((m, dim, parsed))
                    });
                    sources.push(f.source.clone());
                    let room_label = if f.scope == "group" {
                        super::group_metadata::format_group_room_label_in_tx(tx, &f.room)?
                    } else {
                        None
                    };
                    search_candidates.push(SearchCandidate {
                        source: f.source.clone(),
                        text: f.text.clone(),
                        known_at: f.known_at,
                        is_private: f.scope == "private" || f.scope == "original_private",
                        cached_vector,
                        last_accessed_at: f.known_at,
                        importance_bp: 5000,
                        ttl_days: 30,
                        decay_type: silian_memory::DecayType::Exponential,
                        pinned: false,
                        graph_score: 0.0,
                        room_label,
                    });
                }
                search_plan = Some(SearchPlan {
                    query: (*query).to_owned(),
                    is_private_reader: personal,
                    candidates: search_candidates,
                    commitments,
                });
                public_facts.clear();
            } else if parsed_cmd.is_some() {
                // Other memory commands (/记忆 人物卡 / 邻居 / 查看 / 展开 / 忘记 / 更正) inspect authorized sources directly.
                let candidates = super::memory::select(tx, &rooms, &audience, now, None)?;
                for pf in &public_facts {
                    candidate_facts.push(CandidateFact {
                        source: None,
                        text: pf.clone(),
                        scope: kind.clone(),
                        known_at: now,
                        room_label: None,
                    });
                }
                for fact in candidates {
                    let room_label = if fact.scope == "group" {
                        super::group_metadata::format_group_room_label_in_tx(tx, &fact.room)?
                    } else {
                        None
                    };
                    sources.push(fact.source.clone());
                    public_facts.push(fact.text.clone());
                    candidate_facts.push(CandidateFact {
                        source: Some(fact.source),
                        text: fact.text,
                        scope: fact.scope,
                        known_at: fact.known_at,
                        room_label,
                    });
                }
            } else {
                // Normal conversation turn: 4-source authorized union retrieval (FTS5 + Recency + Binary Vector Pool + 2-hop Graph).
                for pf in &public_facts {
                    candidate_facts.push(CandidateFact {
                        source: None,
                        text: pf.clone(),
                        scope: kind.clone(),
                        known_at: now,
                        room_label: None,
                    });
                }
                let mut c_stmt = db(tx.prepare(
                    "select r.resource,r.start,r.end,i.payload from reservations r
                     join turns t on t.id=r.turn join inbox i on i.input_id=t.input
                     join events e on e.input_id=i.input_id and e.kind='user_message'
                     where r.end>?1 and i.conversation in (select value from json_each(?2))
                     and not exists(select m.actor from members m where m.conversation=?3 and m.since<=?1
                         and (m.until is null or m.until>?1) except select er.actor from event_readers er where er.message_id=e.message_id)
                     order by r.start,r.end",
                ))?;
                let commitments: Vec<String> = db(db(c_stmt.query_map(
                    params![now, rooms, audience],
                    |r| {
                        Ok(format!(
                            "硬承诺[{} {}-{}]：{}",
                            r.get::<_, String>(0)?,
                            r.get::<_, i64>(1)?,
                            r.get::<_, i64>(2)?,
                            r.get::<_, String>(3)?
                        ))
                    },
                ))?
                .collect())?;
                drop(c_stmt);

                let four = super::memory_infra::build_four_source_recall_in_tx(
                    tx,
                    &rooms,
                    &recall_rooms,
                    &audience,
                    personal,
                    bound_person.as_deref(),
                    &turn,
                    &presented.join(" "),
                    commitments,
                    &mem_cfg,
                    now,
                )?;
                existing_relations = four.existing_relations;
                sources.extend(four.sources);
                for cf in four.candidate_facts {
                    public_facts.push(cf.text.clone());
                    candidate_facts.push(cf);
                }
                if !four.plan.candidates.is_empty()
                    || !four.plan.vector_pool.is_empty()
                    || !four.plan.commitments.is_empty()
                    || !four.plan.graph_hints.is_empty()
                {
                    recall_prefilter = Some(four.plan);
                }
            }
            // Provide audience-safe confirmed life progress & public availability as bounded candidates
            // without any hardcoded keyword gating (Role::Recall / Role::Deliberate decide relevance!).
            if parsed_cmd.is_none() {
                let life_facts = super::world::audience_life_facts(tx, &audience, &kind, now)?;
                for lf in life_facts {
                    if !public_facts.iter().any(|f| f == &lf) {
                        public_facts.push(lf.clone());
                        candidate_facts.push(CandidateFact {
                            source: None,
                            text: lf,
                            scope: "public".into(),
                            known_at: now,
                            room_label: None,
                        });
                    }
                }
            }
            let history_rounds =
                load_history_rounds(tx, &audience, &kind, now, world_tz_offset_ms, &turn)?;
            let working_memory = if parsed_cmd.is_none() {
                super::memory_infra::load_working_memory_in_tx(
                    tx,
                    &audience,
                    &kind,
                    bound_person.as_deref(),
                    now,
                    world_tz_offset_ms,
                    8,
                )?
            } else {
                Vec::new()
            };
            let primary_actor_str = elected_primary_actor.unwrap_or_else(|| actor.0.clone());
            if direct_addressed_actors.is_empty() {
                direct_addressed_actors.push(primary_actor_str.clone());
            }
            let primary_person_key: String =
                super::world::resolve_person_id_in_tx(tx, &primary_actor_str)?;

            // Room-scoped person candidates for Role::Reflect (turn speakers + @/reply targets +
            // active room members + recent speakers + bound persons, capped at 32) + synthetic "self".
            let relation_persons: Vec<RelationCandidatePerson> = {
                let mut cand_actors: Vec<String> = Vec::new();
                let mut push_actor = |a: String| {
                    if !a.trim().is_empty() && !cand_actors.contains(&a) {
                        cand_actors.push(a);
                    }
                };
                for row in &batch_rows {
                    push_actor(row.actor.clone());
                    if let Some(segs) = row.segs_json.as_deref()
                        && let Ok(parsed) = serde_json::from_str::<Vec<Segment>>(segs)
                    {
                        for seg in parsed {
                            if let Segment::At(uid) = seg
                                && uid != "all"
                                && uid != conv_route.self_id
                            {
                                push_actor(conv_route.actor_id(&uid).0);
                            }
                        }
                    }
                    if let Some(tmid) = row.reply_target_mid.as_deref()
                        && let Some(ta) = db(tx
                            .query_row(
                                "select i.actor from events e join inbox i on i.input_id=e.input_id where e.message_id=?1",
                                [tmid],
                                |r| r.get::<_, String>(0),
                            )
                            .optional())?
                    {
                        push_actor(ta);
                    }
                }
                for m in &members {
                    push_actor(m.clone());
                }
                {
                    let mut recent_stmt = db(tx.prepare(
                        "select distinct i.actor
                         from events e
                         join inbox i on i.input_id=e.input_id
                         where e.conversation=?1 and e.kind='user_message'
                         order by e.seq desc limit 24",
                    ))?;
                    let recent_actors: Vec<String> =
                        db(db(recent_stmt.query_map([&audience], |r| r.get(0)))?.collect())?;
                    for ra in recent_actors {
                        push_actor(ra);
                    }
                }
                {
                    let mut b_stmt =
                        db(tx.prepare("select distinct actor from memory_bindings order by actor limit 32"))?;
                    let bound_actors: Vec<String> =
                        db(db(b_stmt.query_map([], |r| r.get(0)))?.collect())?;
                    for ba in bound_actors {
                        push_actor(ba);
                    }
                }

                let mut seen_pids = std::collections::BTreeSet::new();
                let mut persons_out: Vec<RelationCandidatePerson> = Vec::new();
                let conv_opt = (kind == "group").then_some(audience.as_str());
                for ca in cand_actors {
                    if persons_out.len() >= 32 {
                        break;
                    }
                    let pid = super::world::resolve_person_id_in_tx(tx, &ca)?;
                    if !seen_pids.insert(pid.clone()) {
                        continue;
                    }
                    let pnick = if kind == "private" {
                        self.lookup_private_nick(&ca)
                    } else {
                        None
                    };
                    let label = super::onebot::resolve_actor_display_label_in_tx(
                        tx,
                        conv_opt,
                        &ca,
                        pnick.as_deref(),
                    )?;
                    let aliases = super::onebot::resolve_actor_aliases_in_tx(
                        tx,
                        conv_opt,
                        &ca,
                        pnick.as_deref(),
                    )?;
                    persons_out.push(RelationCandidatePerson {
                        id: pid,
                        label,
                        aliases,
                    });
                }
                let self_aliases = super::onebot::load_persona_aliases_in_tx(tx)?;
                let self_label = self_aliases
                    .first()
                    .cloned()
                    .unwrap_or_else(|| "Silian".into());
                persons_out.push(RelationCandidatePerson {
                    id: "self".into(),
                    label: self_label,
                    aliases: self_aliases,
                });
                persons_out
            };

            let (gs_cfg, _, _) = super::admin_store::load_global_social_config_in_tx(tx)?;
            let load_social_for = |pid: &str| -> Result<SocialState, Error> {
                Ok(
                    super::world::load_decayed_global_social_state_in_tx(tx, pid, now)?
                        .unwrap_or(SocialState {
                            familiarity: 1000,
                            trust: 3000,
                            warmth: 3000,
                            tension: 0,
                            caution_habit: false,
                        }),
                )
            };
            let social_state = load_social_for(&primary_person_key)?;
            let primary_gate = super::mood_protection::load_protection_gate_in_tx(
                tx,
                &primary_person_key,
                now,
            )?;
            let mut tone = {
                let mood_base =
                    super::mood_protection::load_or_init_persistent_mood_in_tx(tx, now)?;
                let wl_opt = super::world_life::load_saved_life_state_in_tx(tx)?;
                let phys = match wl_opt.as_ref() {
                    Some(w) => MoodPhysiologyInput::from_world_life(w, false, false),
                    None => MoodPhysiologyInput::neutral(Presence::Idle, false, false),
                };
                let decayed = decay_mood(&mood_base, &physiology_equilibrium(&phys), now);
                evaluate_policy_decision(
                    relationship_tier(&social_state),
                    &kind,
                    &decayed,
                    primary_gate,
                )
                .effective_tone
                .as_str()
                .to_owned()
            };

            // Build authoritative per-speaker SpeakerAuthMeta + contextual adversarial flags.
            let mut speakers: Vec<SpeakerAuthMeta> = Vec::new();
            let mut adversarial_flags: Vec<AdversarialKind> = Vec::new();
            for (idx, row) in batch_rows.iter().enumerate() {
                let is_owner = super::migration::is_owner_actor_for_instance(
                    tx,
                    &row.actor,
                    &row.instance,
                )?;
                let speaker_id = if let Some(uid) = row.actor.rsplit_once(":user:").map(|(_, u)| u)
                {
                    format!("user:{uid}")
                } else {
                    format!("local:{}", row.actor)
                };
                let trusted_label = row
                    .bound_person
                    .as_ref()
                    .filter(|p| !p.starts_with("person:") && !p.trim().is_empty())
                    .cloned();
                let group_role: Option<String> = if kind == "group" {
                    let short_uid = super::onebot::short_actor_label(&row.actor);
                    db(tx
                        .query_row(
                            "select role from group_member_roles where conversation=?1 and user_id=?2",
                            params![audience, short_uid],
                            |r| r.get::<_, String>(0),
                        )
                        .optional())?
                    .filter(|r| !r.trim().is_empty())
                } else {
                    None
                };
                let is_group_admin = matches!(group_role.as_deref(), Some("owner" | "admin"));
                let addressed_to_self = if kind == "group" {
                    !matches!(
                        row_addressings.get(idx).copied(),
                        Some(GroupAddressing::DirectToOther)
                    )
                } else {
                    true
                };
                let report = classify_adversarial_with_context(
                    &row.text,
                    &AdversarialContext {
                        is_owner,
                        is_group_admin,
                        is_group: kind == "group",
                        addressed_to_self,
                    },
                );
                for flag in &report.flags {
                    if !adversarial_flags.contains(flag) {
                        adversarial_flags.push(*flag);
                    }
                }
                if let Some(existing) = speakers.iter_mut().find(|s| s.speaker_id == speaker_id) {
                    for flag in report.flags {
                        if !existing.adversarial_flags.contains(&flag) {
                            existing.adversarial_flags.push(flag);
                        }
                    }
                } else {
                    let pnick = if kind == "private" {
                        self.lookup_private_nick(&row.actor)
                    } else {
                        None
                    };
                    let display_name = Some(super::onebot::resolve_actor_display_label_in_tx(
                        tx,
                        (kind == "group").then_some(audience.as_str()),
                        &row.actor,
                        pnick.as_deref(),
                    )?);
                    let spk_pid = super::world::resolve_person_id_in_tx(tx, &row.actor)?;
                    let spk_social = load_social_for(&spk_pid)?;
                    let spk_tier = Some(relationship_tier(&spk_social));
                    speakers.push(SpeakerAuthMeta {
                        speaker_id,
                        is_owner,
                        trusted_label,
                        display_name,
                        group_role,
                        relationship_tier: spk_tier,
                        adversarial_flags: report.flags,
                    });
                }
            }

            // Project PersonaContext ONLY when a persona profile is configured (zero regression when absent).
            // Unified post-WorldLife enrichment computes mood, mood_guidance, effective_tone, and
            // priority_boundary_directive AFTER WorldLifeState enrichment!
            let (mut persona, persona_guard_snippets) =
                match super::admin_store::build_unified_persona_context_in_tx(
                    tx,
                    Some(&turn),
                    Some(&primary_person_key),
                    &social_state,
                    &kind,
                    &adversarial_flags,
                    true,
                    now,
                )? {
                    Some((ctx, snippets, policy)) => {
                        tone = policy.effective_tone.as_str().to_owned();
                        (Some(ctx), snippets)
                    }
                    None => (None, Vec::new()),
                };
            if let Some(ref mut p_ctx) = persona
                && kind == "group"
            {
                let (ck, _, self_id, _, _) =
                    super::onebot::lookup_conversation_route(tx, &audience)?;
                if ck == "onebot" && !self_id.is_empty() {
                    p_ctx.group_permission_context =
                        super::channel_native::build_group_permission_context_in_tx(
                            tx,
                            &audience,
                            &kind,
                            &self_id,
                            &primary_actor_str,
                        )?;
                }
            }

            // Detect a matching pending proactive reason for this private conversation so inbound
            // absorbs it into a single reply action instead of sending two messages.
            let proactive_reason_key: Option<String> = if personal {
                db(tx
                    .query_row(
                        "select reason_key from proactive_reasons
                         where target_conversation=?1 and state='pending' and due_at<=?2 and expires_at>?2
                         order by due_at,rowid limit 1",
                        params![audience, now],
                        |r| r.get(0),
                    )
                    .optional())?
            } else {
                None
            };

            // Group -> Private recent cross-chat continuity (strictly within verified recall_rooms & event_readers).
            let mut cross_chat_context: Vec<CrossChatSnippet> = Vec::new();
            if personal
                && parsed_cmd.is_none()
                && !is_command_text(&body)
                && gs_cfg.group_to_private_enabled
                && gs_cfg.max_group_to_private_items > 0
            {
                let group_rooms: Vec<String> = recall_rooms
                    .iter()
                    .filter(|r| *r != &audience)
                    .cloned()
                    .collect();
                if !group_rooms.is_empty() {
                    let g_rooms_json =
                        serde_json::to_string(&group_rooms).map_err(|_| Error::Invalid)?;
                    let cutoff = now.saturating_sub(gs_cfg.group_to_private_window_ms);
                    let lim = i64::try_from(gs_cfg.max_group_to_private_items.min(16)).unwrap_or(6);
                    let mut cc_stmt = db(tx.prepare(
                        "select e.conversation,
                                coalesce(cr.peer_id, e.conversation),
                                e.kind,
                                e.body,
                                e.occurred_at,
                                e.message_id,
                                coalesce(i.instance, 'local:dev'),
                                s.rev
                         from events e
                         join inbox i on i.input_id=e.input_id
                         left join conversation_routes cr on cr.conversation=e.conversation
                         left join memory_sources s
                           on s.instance=coalesce(i.instance,'local:dev') and s.kind='message' and s.id=e.message_id
                         left join memory_meta mm
                           on mm.instance=s.instance and mm.kind=s.kind and mm.id=s.id
                         where e.conversation in (select value from json_each(?1))
                           and e.occurred_at>=?2 and e.occurred_at<=?3
                           and e.kind in ('user_message','assistant_message')
                           and i.actor=?4
                           and i.known_at is not null
                           and i.disposition='replied'
                           and length(trim(e.body))>0
                           and ltrim(e.body) not like '/%'
                           and ltrim(i.payload) not like '/%'
                           and e.body not like '[debug] %'
                           and not exists(
                               select 1 from event_origins eo
                               where (
                                   (eo.message_id=e.message_id and eo.origin in ('command','debug'))
                                   or (
                                       e.input_id is not null
                                       and eo.input_id=e.input_id
                                       and (
                                           eo.origin='command'
                                           or (
                                               eo.origin='debug'
                                               and (
                                                   e.kind='assistant_message'
                                                   or ltrim(e.body) like '/%'
                                               )
                                           )
                                       )
                                   )
                               )
                           )
                           and not exists(
                               select 1 from platform_messages pm
                               where pm.message_id=e.message_id and pm.recalled_at is not null
                           )
                           and (s.state is null or s.state='active')
                           and (mm.status is null or mm.status='active')
                           and not exists(
                               select 1 from memory_times mt
                               where mt.instance=coalesce(i.instance,'local:dev')
                                 and mt.kind='message' and mt.id=e.message_id
                                 and (mt.valid_from>?3 or mt.valid_until<=?3)
                           )
                           and exists(
                               select 1 from event_readers er
                               where er.message_id=e.message_id and er.actor=?4
                           )
                         order by e.occurred_at desc, e.seq desc
                         limit ?5",
                    ))?;
                    type CcRow = (
                        String,
                        String,
                        String,
                        String,
                        i64,
                        String,
                        String,
                        Option<i64>,
                    );
                    let mut cc_rows: Vec<CcRow> = db(db(cc_stmt.query_map(
                        params![g_rooms_json, cutoff, now, actor.0, lim],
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
                            ))
                        },
                    ))?
                    .collect())?;
                    cc_rows.reverse();
                    for (conv, peer_label, ekind, text, occurred_at, mid, inst, srev_opt) in cc_rows
                    {
                        let speaker_role = if ekind == "user_message" {
                            "user"
                        } else {
                            "assistant"
                        };
                        let room_label =
                            super::group_metadata::format_cross_chat_room_label_in_tx(
                                tx,
                                &conv,
                                &peer_label,
                            )?;
                        cross_chat_context.push(CrossChatSnippet {
                            room_label,
                            speaker_role: speaker_role.to_owned(),
                            text,
                            occurred_at,
                            age_hint: Some(silian_world::format_cross_chat_age_hint(
                                now,
                                occurred_at,
                                world_tz_offset_ms,
                            )),
                        });
                        if let Some(rev_i64) = srev_opt {
                            let sref = silian_memory::SourceRef {
                                key: silian_memory::SourceKey {
                                    instance: inst,
                                    kind: "message".into(),
                                    id: mid,
                                },
                                rev: rev_i64.max(1) as u64,
                            };
                            if !sources.iter().any(|existing| existing.key == sref.key) {
                                sources.push(sref);
                            }
                        }
                    }
                }
            }

            let mut private_context = Vec::new();
            let mut protected_sources = Vec::new();
            let mut shareable_profile_count = 0usize;
            if let Some(grants) = self.internal_grants.get(&audience)
                && kind == "group"
            {
                let grants = serde_json::to_string(grants).map_err(|_| Error::Invalid)?;
                let mut internal = db(tx.prepare(
                    "select coalesce(s.text,i.payload),s.id,s.rev,i.instance from inbox i
                     join events e on e.input_id=i.input_id and e.kind='user_message'
                     left join memory_sources s on s.id=e.message_id and s.kind='message' and s.instance=i.instance
                     join conversations c on c.id=i.conversation
                     where coalesce(s.state,'active')='active'
                     and ltrim(i.payload) not like '/记忆%' and ltrim(i.payload) not like '/lmem %' and ltrim(i.payload) not like '/生活%'
                     and trim(i.payload)<>'/debug' and ltrim(i.payload) not like '/debug %'
                     and i.conversation in(select value from json_each(?2)) and c.kind='private'
                     and i.known_at<=?1 and i.disposition in ('replied','silent')
                     and not exists(select 1 from memory_times t where t.instance=i.instance and t.kind='message' and t.id=e.message_id and (t.valid_from>?1 or t.valid_until<=?1))
                     and exists(select 1 from members m where m.conversation=i.conversation and m.actor=i.actor
                     and m.since<=?1 and (m.until is null or m.until>?1))
                     order by i.receive_order desc limit 32",
                ))?;
                let mut rows = db(internal.query(params![now, grants]))?;
                while let Some(row) = db(rows.next())? {
                    private_context.push(db(row.get(0))?);
                    if let Some(id) = db(row.get::<_, Option<String>>(1))? {
                        let rev_i64: i64 = db(row.get(2))?;
                        let row_inst: String = db(row.get(3))?;
                        protected_sources.push(silian_memory::SourceRef {
                            key: silian_memory::SourceKey {
                                instance: row_inst,
                                kind: "message".into(),
                                id,
                            },
                            rev: rev_i64.max(0) as u64,
                        });
                    }
                }
                private_context.reverse();
            }

            // Private -> Group graded cross-chat context (D1 Option B):
            // STRICTLY scoped to the current group turn's active speaker(s) ONLY — never other group members!
            let mut batch_speaker_person_ids: Vec<String> = Vec::new();
            let mut raw_private_guard_texts: Vec<String> = private_context.clone();
            if kind == "group" && parsed_cmd.is_none() && !is_command_text(&body) {
                let mut speaker_persons: Vec<(String, String)> = Vec::new();
                for row in &batch_rows {
                    let pid = super::world::resolve_person_id_in_tx(tx, &row.actor)?;
                    if !speaker_persons.iter().any(|(p, _)| p == &pid) {
                        let disp = super::onebot::resolve_actor_display_label_in_tx(
                            tx,
                            Some(&audience),
                            &row.actor,
                            None,
                        )?;
                        speaker_persons.push((pid.clone(), disp));
                        batch_speaker_person_ids.push(pid);
                    }
                }
                let person_ids = &batch_speaker_person_ids;
                let persons_json =
                    serde_json::to_string(person_ids).map_err(|_| Error::Invalid)?;

                // 1. ShareableProfile: explicitly classified & sensitive-filtered speaker nicknames/preferences,
                // with fair round-robin per-speaker quota across multi-speaker batches.
                if gs_cfg.shareable_profile_in_group_enabled
                    && gs_cfg.max_shareable_profile_items > 0
                    && !person_ids.is_empty()
                {
                    let sp_total_cap = gs_cfg.max_shareable_profile_items.min(12);
                    let sp_fetch_lim = i64::try_from(
                        sp_total_cap
                            .saturating_mul(person_ids.len().max(1))
                            .min(48),
                    )
                    .unwrap_or(12);
                    let mut sp_stmt = db(tx.prepare(
                        "select s.instance, s.kind, s.id, s.rev, s.text, s.known_at, md.person_id, md.category
                         from memory_disclosure md
                         join memory_sources s
                           on s.instance=md.instance and s.kind=md.kind and s.id=md.id
                         left join memory_meta mm
                           on mm.instance=s.instance and mm.kind=s.kind and mm.id=s.id
                         where md.person_id in (select value from json_each(?1))
                           and md.disclosure_level='shareable_profile'
                           and s.scope='private'
                           and s.state='active'
                           and s.text is not null
                           and s.known_at<=?2
                           and (mm.status is null or mm.status='active')
                           and not exists(
                               select 1 from memory_times mt
                               where mt.instance=s.instance and mt.kind=s.kind and mt.id=s.id
                                 and (mt.valid_from>?2 or mt.valid_until<=?2)
                           )
                           and not exists(
                               select 1 from memory_truncated_domains td
                               join memory_delete_watermarks w on w.domain=td.domain
                               where td.instance=s.instance and td.kind=s.kind and td.id=s.id and td.rev=s.rev
                                 and w.watermark>td.delete_watermark
                           )
                           and not exists(
                               select 1 from memory_supports d
                               left join memory_sources leaf
                                 on leaf.instance=d.leaf_instance and leaf.kind=d.leaf_kind and leaf.id=d.leaf_id
                               where d.instance=s.instance and d.kind=s.kind and d.id=s.id and d.rev=s.rev
                                 and (leaf.rev is null or leaf.rev<>d.leaf_rev or leaf.state<>'active')
                           )
                         order by coalesce(mm.pinned,0) desc, coalesce(mm.importance_bp,5000) desc, md.updated_at desc
                         limit ?3",
                    ))?;
                    type SpRow = (String, String, String, i64, String, i64, String, String);
                    let sp_rows: Vec<SpRow> = db(db(sp_stmt.query_map(
                        params![persons_json, now, sp_fetch_lim],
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
                            ))
                        },
                    ))?
                    .collect())?;
                    // Fair round-robin bucket selection across speakers so no single speaker crowds out others.
                    let mut per_speaker: std::collections::BTreeMap<String, std::collections::VecDeque<SpRow>> =
                        std::collections::BTreeMap::new();
                    for row in sp_rows {
                        if silian_policy::is_sensitive_for_group_share(&row.4) {
                            continue;
                        }
                        per_speaker.entry(row.6.clone()).or_default().push_back(row);
                    }
                    let mut fair_rows: Vec<SpRow> = Vec::with_capacity(sp_total_cap);
                    while fair_rows.len() < sp_total_cap {
                        let mut progressed = false;
                        for (pid, _) in &speaker_persons {
                            if fair_rows.len() >= sp_total_cap {
                                break;
                            }
                            if let Some(q) = per_speaker.get_mut(pid)
                                && let Some(item) = q.pop_front()
                            {
                                fair_rows.push(item);
                                progressed = true;
                            }
                        }
                        if !progressed {
                            break;
                        }
                    }
                    for (inst, skind, sid, rev_i64, text, known_at, pid, cat_str) in fair_rows {
                        let cat = ProfileCategory::parse(&cat_str).unwrap_or_default();
                        let label = speaker_persons
                            .iter()
                            .find(|(p, _)| p == &pid)
                            .map(|(_, l)| l.as_str())
                            .unwrap_or(pid.as_str());
                        let formatted =
                            format!("[说话人公开画像/{}({label})] {text}", cat.label_zh());
                        let sref = silian_memory::SourceRef {
                            key: silian_memory::SourceKey {
                                instance: inst,
                                kind: skind,
                                id: sid,
                            },
                            rev: rev_i64.max(1) as u64,
                        };
                        if !sources.iter().any(|existing| existing.key == sref.key) {
                            sources.push(sref.clone());
                        }
                        if !public_facts.iter().any(|f| f == &formatted) {
                            public_facts.push(formatted.clone());
                        }
                        candidate_facts.push(CandidateFact {
                            source: Some(sref),
                            text: formatted,
                            scope: "shareable_profile".into(),
                            known_at,
                            room_label: None,
                        });
                        shareable_profile_count += 1;
                    }
                }

                // 2. Speaker-scoped PrivateStrict context for Deliberate (+ Review guard) ONLY,
                // prefixed with speaker attribution `[仅内部参考·{label}私聊记忆]`.
                if gs_cfg.private_to_group_deliberate_enabled
                    && gs_cfg.max_private_context_items > 0
                    && !person_ids.is_empty()
                {
                    let pc_lim =
                        i64::try_from(gs_cfg.max_private_context_items.min(16)).unwrap_or(6);
                    let mut pc_stmt = db(tx.prepare(
                        "select s.instance, s.kind, s.id, s.rev, s.text, coalesce(s.person, '')
                         from memory_sources s
                         left join memory_meta mm
                           on mm.instance=s.instance and mm.kind=s.kind and mm.id=s.id
                         left join memory_disclosure md
                           on md.instance=s.instance and md.kind=s.kind and md.id=s.id
                         where s.scope='private'
                           and s.person in (select value from json_each(?1))
                           and s.state='active'
                           and s.text is not null
                           and s.known_at<=?2
                           and (mm.status is null or mm.status='active')
                           and (md.disclosure_level is null or md.disclosure_level='private_strict')
                           and ltrim(s.text) not like '/%'
                           and s.text not like '[debug] %'
                           and not exists(
                               select 1 from platform_messages pm
                               where s.kind='message' and pm.message_id=s.id and pm.recalled_at is not null
                           )
                           and not exists(
                               select 1 from memory_times mt
                               where mt.instance=s.instance and mt.kind=s.kind and mt.id=s.id
                                 and (mt.valid_from>?2 or mt.valid_until<=?2)
                           )
                           and not exists(
                               select 1 from memory_truncated_domains td
                               join memory_delete_watermarks w on w.domain=td.domain
                               where td.instance=s.instance and td.kind=s.kind and td.id=s.id and td.rev=s.rev
                                 and w.watermark>td.delete_watermark
                           )
                           and not exists(
                               select 1 from memory_supports d
                               left join memory_sources leaf
                                 on leaf.instance=d.leaf_instance and leaf.kind=d.leaf_kind and leaf.id=d.leaf_id
                               where d.instance=s.instance and d.kind=s.kind and d.id=s.id and d.rev=s.rev
                                 and (leaf.rev is null or leaf.rev<>d.leaf_rev or leaf.state<>'active')
                           )
                         order by s.known_at desc, s.rowid desc
                         limit ?3",
                    ))?;
                    let mut pc_rows: Vec<(String, String, String, i64, String, String)> = db(db(
                        pc_stmt.query_map(params![persons_json, now, pc_lim], |r| {
                            Ok((
                                r.get(0)?,
                                r.get(1)?,
                                r.get(2)?,
                                r.get(3)?,
                                r.get(4)?,
                                r.get(5)?,
                            ))
                        }),
                    )?
                    .collect())?;
                    pc_rows.reverse();
                    for (inst, skind, sid, rev_i64, text, pid) in pc_rows {
                        let sref = silian_memory::SourceRef {
                            key: silian_memory::SourceKey {
                                instance: inst,
                                kind: skind,
                                id: sid,
                            },
                            rev: rev_i64.max(1) as u64,
                        };
                        let label = speaker_persons
                            .iter()
                            .find(|(p, _)| p == &pid)
                            .map(|(_, l)| l.as_str())
                            .unwrap_or(pid.as_str());
                        let formatted_pc = format!("[仅内部参考·{label}私聊记忆] {text}");
                        if !private_context.iter().any(|existing| existing == &formatted_pc) {
                            private_context.push(formatted_pc);
                        }
                        if !raw_private_guard_texts.iter().any(|existing| existing == &text) {
                            raw_private_guard_texts.push(text);
                        }
                        if !protected_sources
                            .iter()
                            .any(|existing| existing.key == sref.key)
                        {
                            protected_sources.push(sref);
                        }
                    }
                }
            }
            let replies = db(tx.query_row(
                "select count(*)
                 from events e
                 where kind='assistant_message' and conversation=?1
                 and not exists(select 1
                 from members m
                 where m.conversation=?1 and m.since<=?2 and (m.until is null or m.until>?2)
                 and not exists(select 1
                 from event_readers r
                 where r.message_id=e.message_id and r.actor=m.actor))",
                params![audience, now],
                |r| r.get(0),
            ))?;
            // Inject group_thread_context for ALL group turns (direct, keyword_gate, natural_join).
            let group_thread_context = if kind == "group" {
                super::onebot::build_group_thread_context_in_tx(tx, &audience, now)?
            } else {
                Vec::new()
            };
            // Recent context lines for pronoun grounding in Role::Reflect.
            let relation_recent_context: Vec<String> = if kind == "group" {
                let start = group_thread_context.len().saturating_sub(6);
                group_thread_context
                    .get(start..)
                    .unwrap_or(&[])
                    .to_vec()
            } else {
                let mut lines: Vec<String> = Vec::new();
                for hr in &history_rounds {
                    for msg in &hr.messages {
                        match msg {
                            WireMessage::User { content } => lines.push(format!("user: {content}")),
                            WireMessage::Assistant {
                                content: Some(content),
                                ..
                            } => lines.push(format!("self: {content}")),
                            _ => {}
                        }
                    }
                }
                let start = lines.len().saturating_sub(6);
                lines.get(start..).unwrap_or(&[]).to_vec()
            };
            let search_enabled = super::migration::feature_enabled(tx, &audience, "search")?;
            // Build process-internal private memory guard snapshot for ToolRegistry PrivacyGate.
            // NEVER serialized to model prompts or external requests. Covers ALL batch speakers in group!
            let mut private_memory_guard_texts = raw_private_guard_texts;
            {
                let guard_limit: i64 = if kind == "private" { 64 } else { 48 };
                let guard_pids: Vec<String> = if kind == "group" && !batch_speaker_person_ids.is_empty() {
                    batch_speaker_person_ids
                } else {
                    vec![primary_person_key.clone()]
                };
                let guard_pids_json =
                    serde_json::to_string(&guard_pids).map_err(|_| Error::Invalid)?;
                let mut gstmt = if kind == "private" {
                    db(tx.prepare(
                        "select s.text
                         from memory_sources s
                         left join memory_meta mm
                           on mm.instance=s.instance and mm.kind=s.kind and mm.id=s.id
                         where s.scope in ('private','original_private')
                           and s.person in (select value from json_each(?1))
                           and s.state='active'
                           and s.text is not null
                           and ltrim(s.text) not like '/%'
                           and s.known_at<=?2
                           and (mm.status is null or mm.status='active')
                           and not exists(
                               select 1 from events e
                               join turn_inputs ti on ti.input=e.input_id
                               where ti.turn=?4 and e.message_id=s.id
                           )
                         order by s.known_at desc, s.rowid desc
                         limit ?3",
                    ))?
                } else {
                    db(tx.prepare(
                        "select s.text
                         from memory_sources s
                         left join memory_meta mm
                           on mm.instance=s.instance and mm.kind=s.kind and mm.id=s.id
                         left join memory_disclosure md
                           on md.instance=s.instance and md.kind=s.kind and md.id=s.id
                         where s.scope in ('private','original_private')
                           and s.person in (select value from json_each(?1))
                           and s.state='active'
                           and s.text is not null
                           and ltrim(s.text) not like '/%'
                           and s.known_at<=?2
                           and (mm.status is null or mm.status='active')
                           and (md.disclosure_level is null or md.disclosure_level='private_strict')
                           and not exists(
                               select 1 from events e
                               join turn_inputs ti on ti.input=e.input_id
                               where ti.turn=?4 and e.message_id=s.id
                           )
                         order by s.known_at desc, s.rowid desc
                         limit ?3",
                    ))?
                };
                let g_rows: Vec<String> = db(db(gstmt.query_map(
                    params![guard_pids_json, now, guard_limit, turn],
                    |r| r.get(0),
                ))?
                .collect())?;
                for txt in g_rows {
                    if !private_memory_guard_texts.iter().any(|e| e == &txt) {
                        private_memory_guard_texts.push(txt);
                    }
                }
            }
            let pending_media =
                super::vision::load_turn_pending_media_in_tx(tx, &turn, &audience, &kind, now)?;
            let current_group_name = if kind == "group" {
                super::group_metadata::lookup_group_metadata_in_tx(tx, &audience)?
                    .map(|m| m.group_name)
                    .filter(|s| !s.trim().is_empty())
            } else {
                None
            };
            let shared_groups = if personal {
                super::group_metadata::load_shared_groups_in_tx(tx, &recall_rooms, &audience, 12)?
            } else {
                Vec::new()
            };
            let closing_candidate = personal
                && pending_media.is_empty()
                && !presented.is_empty()
                && super::world_life::is_natural_closing_enabled_in_tx(tx)?
                && presented
                    .iter()
                    .all(|m| silian_world::is_natural_closing_message(m));
            tracing::info!(
                turn_id = %turn,
                attempt,
                conv = %audience,
                kind = %kind,
                trigger = %trigger_kind,
                person_id = %primary_person_key,
                batch_size = presented.len(),
                has_persona = persona.is_some(),
                adversarial_count = adversarial_flags.len(),
                cross_chat_count = cross_chat_context.len(),
                shareable_profile_count,
                private_context_count = private_context.len(),
                search_enabled,
                "turn attempt started"
            );
            Ok(Some(TurnView {
                turn,
                input,
                audience,
                kind,
                attempt,
                audience_version,
                bound_person,
                presented,
                presented_messages,
                presented_evidence,
                revision,
                valid_until,
                term: self.term,
                members,
                public_facts,
                candidate_facts,
                working_memory,
                sources,
                protected_sources,
                recall_rooms,
                history_rounds,
                relation_persons,
                relation_recent_context,
                existing_relations,
                tone,
                private_context,
                replies,
                summary_plan,
                search_plan,
                recall_prefilter,
                proactive_reason_key,
                trigger_kind,
                group_thread_context,
                persona,
                speakers,
                adversarial_flags,
                persona_guard_snippets,
                agentic_recall_max_steps: mem_cfg.agentic_recall_max_steps,
                agentic_memorize_enabled: mem_cfg.agentic_memorize_enabled,
                cross_chat_context,
                search_enabled,
                primary_actor: primary_actor_str,
                primary_person: primary_person_key,
                direct_addressed_actors,
                private_memory_guard_texts,
                pending_media,
                closing_candidate,
                tz_offset_ms: world_tz_offset_ms,
                current_group_name,
                shared_groups,
            }))
        })?;
        for (conv, until) in pending_declines {
            self.record_group_decline(&conv, until);
        }
        Ok(out)
    }
    fn record_call(
        &self,
        v: &TurnView,
        role: &str,
        route: &str,
        now: i64,
        deadline: i64,
    ) -> Result<CallContext, Error> {
        self.write(|tx| {
            verify(tx, v, now)?;
            let id = uid();
            let inserted = db(tx.execute(
                "insert into calls(id,turn,attempt,role,route,started,deadline)
                 select ?,?,?,?,?,?,?
                 where (select count(*)
                 from calls
                 where turn=?)<12",
                params![id, v.turn, v.attempt, role, route, now, deadline, v.turn],
            ))?;
            if inserted == 0 {
                return Err(Error::Invalid);
            }
            Ok(CallContext { id, deadline })
        })
    }
    fn finish_call(
        &self,
        v: &TurnView,
        call: &CallContext,
        now: i64,
        valid: bool,
    ) -> Result<(), Error> {
        let accepted = self.write(|tx| {
            let live = verify(tx, v, now);
            let state = match (&live, now < call.deadline, valid) {
                (Ok(()), true, true) => "completed",
                (Err(Error::Conflict), _, _) => "stale",
                (_, false, _) => "expired",
                _ => "failed",
            };
            let n = db(tx.execute(
                "update calls set state=? where id=? and turn=? and attempt=? and state='running'",
                params![state, call.id, v.turn, v.attempt],
            ))?;
            Ok(n == 1 && state == "completed")
        })?;
        if accepted {
            Ok(())
        } else {
            Err(Error::Conflict)
        }
    }
    fn record_call_audit(&self, audit: &CallAuditRecord) -> Result<(), Error> {
        self.write(|tx| {
            let has_reason = i64::from(audit.review_reason.is_some());
            db(tx.execute(
                "insert or replace into call_audits(
                    call_id,turn,attempt,role,provider_id,model,input_watermark,
                    started_at,finished_at,outcome_kind,request_id,http_status,
                    prompt_tokens,completion_tokens,total_tokens,
                    dropped_rounds,summarized_rounds,estimated_input_tokens,
                    draft_id,has_reason,config_summary_json
                 ) values(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19,?20,?21)",
                params![
                    audit.call_id,
                    audit.turn,
                    audit.attempt,
                    audit.role.as_str(),
                    audit.provider_id,
                    audit.model,
                    audit.input_watermark,
                    audit.started_at,
                    audit.finished_at,
                    audit.outcome_kind,
                    audit.meta.request_id,
                    audit.meta.http_status.map(i64::from),
                    audit.meta.usage.prompt_tokens.map(|v| v as i64),
                    audit.meta.usage.completion_tokens.map(|v| v as i64),
                    audit.meta.usage.total_tokens.map(|v| v as i64),
                    audit.meta.dropped_rounds as i64,
                    audit.meta.summarized_rounds as i64,
                    i64::from(audit.meta.estimated_input_tokens),
                    audit.draft_id,
                    has_reason,
                    audit.config_summary_json,
                ],
            ))?;
            if let Some(reason) = &audit.review_reason {
                db(tx.execute(
                    "insert or replace into review_reasons(call_id,turn,conversation,reason,created_at)
                     values(?1,?2,?3,?4,?5)",
                    params![
                        audit.call_id,
                        audit.turn,
                        audit.conversation,
                        reason,
                        audit.finished_at,
                    ],
                ))?;
            }
            Ok(())
        })
    }
    fn record_tool_audit(&self, audit: &silian_kernel::ToolAuditRecord) -> Result<(), Error> {
        let hosts_json =
            serde_json::to_string(&audit.meta.result_hosts).unwrap_or_else(|_| "[]".into());
        self.write(|tx| {
            db(tx.execute(
                "insert or replace into tool_audits(
                    audit_id,turn,attempt,conversation,audience_kind,person_id,
                    tool_name,side_effect,via,status,provider,endpoint,http_status,
                    attempts,result_count,elapsed_ms,input_len,input_sha256,
                    result_hosts_json,reason,created_at
                 ) values(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19,?20,?21)",
                params![
                    audit.audit_id,
                    audit.turn,
                    audit.attempt,
                    audit.conversation,
                    audit.audience_kind,
                    audit.person_id,
                    audit.tool_name,
                    audit.side_effect.as_str(),
                    audit.via,
                    audit.status.as_str(),
                    audit.meta.provider,
                    audit.meta.endpoint,
                    audit.meta.http_status.map(i64::from),
                    i64::from(audit.meta.attempts),
                    i64::from(audit.meta.result_count),
                    audit.elapsed_ms,
                    audit.meta.input_len as i64,
                    audit.meta.input_sha256,
                    hosts_json,
                    audit.meta.reason,
                    audit.created_at,
                ],
            ))?;
            Ok(())
        })
    }
    fn load_tool_config(&self) -> Result<ToolConfig, Error> {
        self.load_tools_config_public().map(|(cfg, _, _)| cfg)
    }
    fn is_feature_enabled(&self, scope: &str, feature: &str) -> Result<bool, Error> {
        self.is_plugin_feature_enabled(scope, feature)
    }
    fn load_vision_config(&self) -> Result<VisionConfig, Error> {
        self.load_vision_config_value()
    }
    fn lookup_media_cache_by_md5(
        &self,
        scopes: &[&str],
        md5: &str,
    ) -> Result<Option<silian_kernel::CachedMediaAsset>, Error> {
        self.lookup_media_cache_by_md5_impl(scopes, md5)
    }
    fn lookup_media_cache_by_sha256(
        &self,
        scopes: &[&str],
        sha256: &str,
    ) -> Result<Option<silian_kernel::CachedMediaAsset>, Error> {
        self.lookup_media_cache_by_sha256_impl(scopes, sha256)
    }
    fn lookup_media_cache_dhash_candidates(
        &self,
        scopes: &[&str],
        limit: usize,
    ) -> Result<Vec<silian_kernel::CachedMediaAsset>, Error> {
        self.lookup_media_cache_dhash_candidates_impl(scopes, limit)
    }
    fn record_media_resolution(
        &self,
        v: &TurnView,
        rec: &silian_kernel::MediaResolutionRecord,
    ) -> Result<(), Error> {
        self.write(|tx| super::vision::record_media_resolution_in_tx(tx, self.term, v, rec))?;
        self.invalidate_cache();
        Ok(())
    }
    fn refresh_turn_media_context(
        &self,
        v: &TurnView,
        now: i64,
    ) -> Result<Option<silian_kernel::RefreshedTurnMediaContext>, Error> {
        let g = self.db.lock().map_err(|_| Error::Unavailable)?;
        let tx = db(g.unchecked_transaction())?;
        let history_rounds =
            load_history_rounds(&tx, &v.audience, &v.kind, now, v.tz_offset_ms, &v.turn)?;
        let group_thread_context = if v.kind == "group" {
            super::onebot::build_group_thread_context_in_tx(&tx, &v.audience, now)?
        } else {
            Vec::new()
        };
        let relation_recent_context = if v.kind == "group" {
            let start = group_thread_context.len().saturating_sub(6);
            group_thread_context.get(start..).unwrap_or(&[]).to_vec()
        } else {
            let mut lines: Vec<String> = Vec::new();
            for hr in &history_rounds {
                for msg in &hr.messages {
                    match msg {
                        WireMessage::User { content } => lines.push(format!("user: {content}")),
                        WireMessage::Assistant {
                            content: Some(content),
                            ..
                        } => lines.push(format!("self: {content}")),
                        _ => {}
                    }
                }
            }
            let start = lines.len().saturating_sub(6);
            lines.get(start..).unwrap_or(&[]).to_vec()
        };
        let mut msg_stmt = db(tx.prepare(
            "select e.message_id
             from turn_inputs ti
             join events e on e.input_id = ti.input and e.kind = 'user_message'
             where ti.turn = ?1
             order by ti.position asc",
        ))?;
        let turn_mids: Vec<String> =
            db(db(msg_stmt.query_map([&v.turn], |r| r.get(0)))?.collect())?;
        let mut reply_updates: Vec<(Option<String>, String)> = Vec::new();
        for mid in turn_mids {
            if let Some(res) =
                super::onebot::resolve_reply_structured_in_tx(&tx, &v.audience, &mid, now)?
            {
                reply_updates.push((res.author_label, res.body));
            }
        }
        Ok(Some(silian_kernel::RefreshedTurnMediaContext {
            history_rounds,
            group_thread_context,
            relation_recent_context,
            reply_updates,
        }))
    }
    fn load_recall_sources(
        &self,
        v: &TurnView,
        refs: &[silian_memory::SourceRef],
        now: i64,
    ) -> Result<Vec<(SearchCandidate, String)>, Error> {
        super::memory_infra::load_recall_sources_for_turn(self, v, refs, now)
    }
    fn execute_recall_subquery(
        &self,
        v: &TurnView,
        sub: &silian_kernel::RecallSubQuery,
        offered: &[CandidateFact],
        now: i64,
    ) -> Result<Vec<CandidateFact>, Error> {
        super::memory_infra::execute_recall_subquery_for_turn(self, v, sub, offered, now)
    }
    fn load_memory_source_texts(
        &self,
        v: &TurnView,
        refs: &[silian_memory::SourceRef],
    ) -> Result<Vec<(silian_memory::SourceRef, String, bool)>, Error> {
        if refs.is_empty() {
            return Ok(Vec::new());
        }
        let g = self.db.lock().map_err(|_| Error::Unavailable)?;
        let mut out = Vec::new();
        let mut seen: std::collections::HashSet<silian_memory::SourceKey> =
            std::collections::HashSet::new();
        for src in refs {
            if !seen.insert(src.key.clone()) {
                continue;
            }
            let row: Option<(String, String, i64)> = db(g
                .query_row(
                    "select coalesce(text, ''), scope, rev
                     from memory_sources
                     where instance=?1 and kind=?2 and id=?3 and state='active'",
                    params![src.key.instance, src.key.kind, src.key.id],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .optional())?;
            if let Some((text, scope, rev)) = row {
                let trimmed = text.trim();
                if !trimmed.is_empty() {
                    let is_private =
                        scope == "private" || scope == "original_private" || v.kind == "private";
                    out.push((
                        silian_memory::SourceRef {
                            key: src.key.clone(),
                            rev: u64::try_from(rev.max(1)).unwrap_or(1),
                        },
                        trimmed.to_owned(),
                        is_private,
                    ));
                }
            }
        }
        Ok(out)
    }
    fn quarantine_memory_sources(
        &self,
        v: &TurnView,
        sources: &[silian_memory::SourceRef],
        reason: &str,
        now: i64,
    ) -> Result<usize, Error> {
        if sources.is_empty() {
            return Ok(0);
        }
        let quarantined = self.write(|tx| {
            let mut seen: std::collections::HashSet<silian_memory::SourceKey> =
                std::collections::HashSet::new();
            let mut count = 0usize;
            let mut keys: Vec<String> = Vec::new();
            for src in sources {
                if !seen.insert(src.key.clone()) {
                    continue;
                }
                let changed = db(tx.execute(
                    "update memory_sources
                     set state='quarantined', rev=rev+1
                     where instance=?1 and kind=?2 and id=?3 and state='active'",
                    params![src.key.instance, src.key.kind, src.key.id],
                ))?;
                if changed > 0 {
                    count = count.saturating_add(changed);
                    if keys.len() < 16 {
                        keys.push(format!(
                            "{}:{}:{}",
                            src.key.instance, src.key.kind, src.key.id
                        ));
                    }
                }
            }
            if count > 0 {
                let (_, ri, sid, _, _) = super::onebot::lookup_conversation_route(tx, &v.audience)?;
                db(tx.execute(
                    "insert into channel_anomalies(route_instance,self_id,generation,kind,detail,at_ms)
                     values(?1,?2,0,'memory_source_quarantined',?3,?4)",
                    params![
                        ri,
                        sid,
                        format!(
                            "turn={} conv={} reason={} count={} keys={}",
                            v.turn,
                            v.audience,
                            reason,
                            count,
                            keys.join(",")
                        ),
                        now
                    ],
                ))?;
            }
            Ok(count)
        })?;
        if quarantined > 0 {
            self.invalidate_cache();
        }
        Ok(quarantined)
    }
    fn record_guard_anomaly(
        &self,
        v: &TurnView,
        kind: &str,
        detail: &str,
        now: i64,
    ) -> Result<(), Error> {
        self.write(|tx| {
            let (_, ri, sid, _, _) = super::onebot::lookup_conversation_route(tx, &v.audience)?;
            db(tx.execute(
                "insert into channel_anomalies(route_instance,self_id,generation,kind,detail,at_ms)
                 values(?1,?2,0,?3,?4,?5)",
                params![
                    ri,
                    sid,
                    kind,
                    format!("turn={} conv={} {detail}", v.turn, v.audience),
                    now
                ],
            ))?;
            Ok(())
        })
    }
    fn commit(&self, v: &TurnView, d: &CheckedDecision, now: i64) -> Result<CommitRef, Error> {
        let mut access_changed_route: Option<Route> = None;
        let mut refresh_gid_opt: Option<String> = None;
        let mut debug_toggle_opt: Option<bool> = None;
        let debug_active = self.is_debug_conversation(&v.audience);
        let commit_ref = self.write(|tx| {
            if self.term != v.term {
                return Err(Error::Conflict);
            }
            if let Some(existing) = reference(tx, v)? {
                return Ok(existing);
            }
            verify(tx, v, now)?;
            let mut persisted_summary = false;
            let is_life_cmd = v.presented.first().is_some_and(|s| {
                let t = s.trim();
                t == "/生活"
                    || t.starts_with("/生活 ")
                    || t == "/life"
                    || t.starts_with("/life ")
            });
            let is_debug_cmd = v
                .presented
                .first()
                .is_some_and(|s| is_debug_command(s));
            let is_biz_cmd = v
                .presented
                .first()
                .is_some_and(|s| super::migration::is_business_command(s));
            let command_reply = if is_life_cmd {
                if let Some(wl) = super::world_life::format_life_status_command_in_tx(tx, now)? {
                    Some(wl)
                } else {
                    Some(super::world::life_status_reply(tx, &v.kind, now)?)
                }
            } else if is_debug_cmd {
                let (actor, instance): (String, String) = db(tx.query_row(
                    "select actor, instance from inbox where input_id=?1",
                    [&v.input],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                ))?;
                let is_owner =
                    super::migration::is_owner_actor_for_instance(tx, &actor, &instance)?;
                if !is_owner {
                    None
                } else {
                    let raw = v.presented.first().map(|s| s.trim()).unwrap_or("");
                    let arg = raw
                        .strip_prefix("/debug")
                        .unwrap_or("")
                        .trim()
                        .to_ascii_lowercase();
                    match arg.as_str() {
                        "on" | "开" | "1" | "true" => {
                            debug_toggle_opt = Some(true);
                            Some("已开启本会话调试诊断（本轮静默时将回显拦截环节与原因；服务重启后自动关闭）。".into())
                        }
                        "off" | "关" | "0" | "false" => {
                            debug_toggle_opt = Some(false);
                            Some("已关闭本会话调试诊断。".into())
                        }
                        "" | "status" | "状态" => Some(if debug_active {
                            "当前本会话调试诊断：已开启（发送 /debug off 关闭）。".into()
                        } else {
                            "当前本会话调试诊断：已关闭（发送 /debug on 开启）。".into()
                        }),
                        _ => Some("用法：/debug on | off | status".into()),
                    }
                }
            } else if is_biz_cmd {
                let outcome = super::migration::handle_business_command(tx, v, now)?;
                if outcome.access_changed {
                    let (ck, ri, sid, _, _) =
                        super::onebot::lookup_conversation_route(tx, &v.audience)?;
                    if ck == "onebot" {
                        access_changed_route = Some(Route {
                            instance: ri,
                            self_id: sid,
                        });
                    }
                }
                if let Some(gid) = outcome.refresh_group_id {
                    refresh_gid_opt = Some(gid);
                }
                outcome.reply
            } else if let Some((plan, summary_text)) = d.summary() {
                super::memory::persist_summary(
                    tx,
                    v,
                    plan,
                    summary_text,
                    d.summary_atoms(),
                    d.summary_topics(),
                    now,
                )?;
                persisted_summary = true;
                Some(summary_text.to_owned())
            } else if v.summary_plan.is_some() {
                // Valid summary plan was blocked by Role::Review or failed -> 0 events, 0 actions!
                None
            } else if v.search_plan.is_some() && d.reply().is_some() {
                None
            } else {
                super::memory::apply_command(tx, v, d.relations(), now)?
            };
            let base_reply = command_reply.as_deref().or(d.reply());
            let debug_silent_reply: Option<String> = if base_reply.is_none()
                && debug_active
                && !is_debug_cmd
                && !is_biz_cmd
                && !is_life_cmd
                && !matches!(d.intent(), Intent::Defer { .. })
            {
                let reason = d
                    .silent_reason()
                    .unwrap_or("stage=pipeline | reason=silent_unspecified");
                let short_turn: String = v.turn.chars().take(8).collect();
                Some(format!(
                    "[debug] 本轮静默 | {reason} | turn={short_turn} attempt={}",
                    v.attempt
                ))
            } else {
                None
            };
            let is_debug_reply = debug_silent_reply.is_some();
            let reply_origin = if is_debug_cmd || is_debug_reply {
                ReplyOrigin::Debug
            } else if persisted_summary {
                ReplyOrigin::Summary
            } else if is_life_cmd || is_biz_cmd || command_reply.is_some() || d.is_command_reply() {
                ReplyOrigin::Command
            } else {
                ReplyOrigin::LlmChat
            };
            let reply = base_reply.or(debug_silent_reply.as_deref());
            let mut reservation = None;
            if let Intent::Accept { window } = d.intent() {
                if !window.valid(now) || !free(tx, window)? {
                    return Err(Error::Conflict);
                }
                db(tx.execute(
                    "insert into reservations values(?,?,?,?)",
                    params![v.turn, window.resource, window.start, window.end],
                ))?;
                let actor: String = db(tx.query_row(
                    "select actor from inbox where input_id=?",
                    [&v.input],
                    |r| r.get(0),
                ))?;
                db(tx.execute(
                    "insert or ignore into world_commitments values(?,?,?,?,?,?,?,?,'made',?)",
                    params![
                        format!("res:{}", v.turn),
                        v.turn,
                        actor,
                        v.audience,
                        window.resource,
                        window.start,
                        window.end,
                        v.presented.join("；"),
                        now,
                    ],
                ))?;
                reservation = Some(window);
            }
            let mut message = None;
            let mut action = None;
            let (state, wake) = if let Some(text) = reply {
                let mid = uid();
                let aid = uid();
                db(tx.execute(
                    "update conversations set head=head+1 where id=?",
                    [&v.audience],
                ))?;
                db(tx.execute(
                    "insert into events(message_id,conversation,seq,input_id,kind,body,occurred_at,audience_version)
                     select ?,id,head,?,'assistant_message',?,?,audience_version
                     from conversations
                     where id=?",
                    params![mid, v.input, text, now, v.audience],
                ))?;
                let origin_input_id = if is_debug_reply && !is_debug_cmd {
                    let is_command_bypass = d
                        .silent_reason()
                        .is_some_and(|r| r.contains("stage=command_bypass"));
                    is_command_bypass.then_some(v.input.as_str())
                } else {
                    Some(v.input.as_str())
                };
                record_event_origin_in_tx(tx, &mid, origin_input_id, reply_origin, now)?;
                db(tx.execute(
                    "insert into event_readers
                     select distinct ?1,actor
                     from members
                     where conversation=?2 and since<=?3 and (until is null or until>?3)",
                    params![mid, v.audience, now],
                ))?;
                db(tx.execute(
                    "insert into delivery(action,message,state) values(?,?,'pending')",
                    params![aid, mid],
                ))?;
                super::onebot::record_delivery_route(tx, &aid, &v.audience)?;
                let (route_ck, _, _, _, _) =
                    super::onebot::lookup_conversation_route(tx, &v.audience)?;
                if route_ck == "onebot" {
                    let (seg_cfg, _, _) =
                        super::admin_store::load_segmented_reply_config_in_tx(tx)?;
                    let parts = plan_segmented_reply(&seg_cfg, reply_origin, &v.kind, text, &aid);
                    if parts.len() >= 2 {
                        let part_total = i64::try_from(parts.len()).unwrap_or(1);
                        for part in &parts {
                            let not_before_ms = if part.index == 0 { now } else { 0 };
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
                        tracing::info!(
                            action = %aid,
                            part_total = parts.len(),
                            origin = ?reply_origin,
                            "materialized segmented delivery parts"
                        );
                    }
                }
                db(tx.execute(
                    "insert into memory_action_policy values(?,coalesce((select rev from memory_policy_epoch),0),?)",
                    params![aid, v.valid_until],
                ))?;
                let dep_sources: Vec<&silian_memory::SourceRef> = if d.used_private_context() {
                    v.sources.iter().chain(&v.protected_sources).collect()
                } else {
                    v.sources.iter().collect()
                };
                for source in dep_sources {
                    let rev = i64::try_from(source.rev).unwrap_or(0);
                    db(tx.execute(
                        "insert or ignore into memory_dependencies select ?1,leaf_instance,leaf_kind,leaf_id,leaf_rev from memory_supports where instance=?2 and kind=?3 and id=?4 and rev=?5",
                        params![aid, source.key.instance, source.key.kind, source.key.id, rev],
                    ))?;
                    db(tx.execute(
                        "insert or ignore into memory_dependencies values(?,?,?,?,?)",
                        params![aid, source.key.instance, source.key.kind, source.key.id, rev],
                    ))?;
                }
                if v.kind == "group" && !is_debug_reply {
                    db(tx.execute(
                        "update group_policies set last_reply_at=? where conversation=?",
                        params![now, v.audience],
                    ))?;
                }
                if let Some(rk) = &v.proactive_reason_key {
                    db(tx.execute(
                        "update proactive_reasons set state='consumed_by_inbound',action_id=?,updated_at=? where reason_key=? and state='pending'",
                        params![aid, now, rk],
                    ))?;
                    db(tx.execute(
                        "update world_wakes set state='consumed',updated_at=? where owner=? and kind='proactive_reason' and state='pending'",
                        params![now, rk],
                    ))?;
                }
                message = Some(mid);
                action = Some(aid);
                ("replied", None)
            } else if let Intent::Defer { until } = d.intent() {
                ("deferred", Some(*until))
            } else {
                ("silent", None)
            };
            let persisted_state = if d.provider_filtered() {
                "filtered"
            } else {
                state
            };
            if d.quarantine_prior_history() {
                let prior_anchor: Option<(i64, String)> = db(tx
                    .query_row(
                        "select e.seq, e.message_id
                         from events e
                         where e.conversation = ?1
                           and e.seq < coalesce(
                               (
                                   select min(te.seq) from events te
                                   join turn_inputs ti on ti.input = te.input_id
                                   where ti.turn = ?2 and te.conversation = ?1
                               ),
                               (select coalesce(max(seq), 0) + 1 from events where conversation = ?1)
                           )
                         order by e.seq desc
                         limit 1",
                        params![v.audience, v.turn],
                        |r| Ok((r.get(0)?, r.get(1)?)),
                    )
                    .optional())?;
                if let Some((anchor_seq, anchor_mid)) = prior_anchor {
                    let existing_anchor: i64 = db(tx.query_row(
                        "select coalesce(max(anchor_seq), 0) from history_checkpoints
                         where conversation = ?1 and status = 'anchored'
                           and reason in ('user_reset', 'provider_content_filter')",
                        [&v.audience],
                        |r| r.get(0),
                    ))?;
                    if anchor_seq > existing_anchor {
                        let cp_id = format!("pf:{}:{}", v.turn, v.attempt);
                        db(tx.execute(
                            "insert or ignore into history_checkpoints(
                                source_instance, conversation, checkpoint_id,
                                anchor_message_id, anchor_seq, status, reason, recorded_at
                             ) values('silian:runtime', ?1, ?2, ?3, ?4, 'anchored', 'provider_content_filter', ?5)",
                            params![v.audience, cp_id, anchor_mid, anchor_seq, now],
                        ))?;
                        tracing::warn!(
                            turn_id = %v.turn,
                            conv = %v.audience,
                            anchor_seq,
                            "anchored provider_content_filter checkpoint to quarantine poisoned prior history"
                        );
                    }
                }
            }
            db(tx.execute(
                "update inbox set disposition=?,wake_at=? where input_id in (select input from turn_inputs where turn=?)",
                params![persisted_state, wake, v.turn],
            ))?;
            if command_reply.is_none()
                && !persisted_summary
                && v.search_plan.is_none()
                && !is_life_cmd
                && !is_debug_cmd
                && !is_biz_cmd
                && state != "deferred"
                && !d.provider_filtered()
            {
                super::memory::adopt(tx, v)?;
                super::memory::persist_adopted_relations(tx, v, d.relations(), now)?;
                if !d.memorize().is_empty() && state == "replied" && !is_debug_reply {
                    let _ = super::memory_infra::persist_memorize_proposals_in_tx(
                        tx,
                        v,
                        d.memorize(),
                        now,
                    )?;
                }
                if !d.recalled_sources().is_empty() {
                    super::memory_infra::reinforce_recalled_sources_in_tx(
                        tx,
                        d.recalled_sources(),
                        now,
                    )?;
                }
                if !is_debug_reply && !d.is_command_reply() {
                    super::world_life::apply_chat_hold_after_turn_in_tx(
                        tx,
                        &v.audience,
                        &v.kind,
                        d.chat_hold(),
                        state == "silent",
                        reply,
                        now,
                    )?;
                }
            }
            let version: i64 = db(tx.query_row(
                "update revisions set basis=basis+1 returning basis",
                [],
                |r| r.get(0),
            ))?;
            db(tx.execute(
                "update turns set state=?,reply=?,decision_version=? where id=?",
                params![persisted_state, message, version, v.turn],
            ))?;
            append(
                tx,
                json!({
                    "turn": v.turn,
                    "input": v.input,
                    "state": persisted_state,
                    "message": message,
                    "action": action,
                    "reply": reply,
                    "reservation": reservation,
                    "provider_filtered": d.provider_filtered(),
                    "quarantine_prior_history": d.quarantine_prior_history(),
                    "at": now
                }),
            )?;
            Ok(CommitRef {
                turn: v.turn.clone(),
                decision_version: version,
                message,
                action,
            })
        })?;
        if let Some(en) = debug_toggle_opt {
            self.set_debug_conversation(&v.audience, en);
        }
        if let Some(route) = access_changed_route {
            let _ = self.sync_onebot_route_mirror(&route);
        }
        if let Some(gid) = refresh_gid_opt {
            self.queue_member_refresh(gid);
        }
        Ok(commit_ref)
    }

    fn commit_reflection(
        &self,
        v: &TurnView,
        reflection: Option<&ValidatedReflection>,
        now: i64,
    ) -> Result<(), Error> {
        let wrote_mem = self.write(|tx| {
            if self.term != v.term {
                return Err(Error::Conflict);
            }
            // Leaf-source fence: if any input leaf in this turn was recalled or forgotten
            // between `commit` and `commit_reflection`, abort with 0 writes!
            let leaves_valid: bool = db(tx.query_row(
                "select not exists(
                     select 1 from turn_inputs ti
                     join inbox i on i.input_id=ti.input
                     join events e on e.input_id=i.input_id and e.kind='user_message'
                     left join platform_messages pm on pm.input_id=ti.input
                     left join memory_sources s
                       on s.instance=i.instance and s.kind='message' and s.id=e.message_id
                     where ti.turn=?1
                       and (pm.recalled_at is not null
                            or (s.id is not null and s.state<>'active'))
                 )",
                [&v.turn],
                |r| r.get(0),
            ))?;
            if !leaves_valid {
                tracing::info!(
                    turn_id = %v.turn,
                    conv = %v.audience,
                    "commit_reflection aborted by leaf-source fence (recalled/forgotten leaf)"
                );
                return Ok(false);
            }

            let mut mem_mutated = false;
            if let Some(r) = reflection {
                if !r.relations.is_empty() {
                    super::memory::persist_adopted_relations(tx, v, &r.relations, now)?;
                    mem_mutated = true;
                }
                if v.agentic_memorize_enabled && !r.memorize.is_empty() {
                    let n = super::memory_infra::persist_memorize_proposals_in_tx(
                        tx,
                        v,
                        &r.memorize,
                        now,
                    )?;
                    if n > 0 {
                        mem_mutated = true;
                        // Capture trusted/tagged Reflect memorize items into Living Self evidence inbox.
                        // Stranger/guarded/adversarial/prompt-injection speakers are strictly rejected,
                        // and group/unattributed proposals NEVER fall back to `v.speakers.first()`.
                        let severe_abuse_speakers: std::collections::HashSet<&str> = r
                            .social_grades
                            .iter()
                            .filter(|sg| sg.grade == SocialGrade::SevereAbuse)
                            .map(|sg| sg.speaker_id.as_str())
                            .collect();
                        for prop in r.memorize.iter().take(3) {
                            if prop.evidence_ids.is_empty() {
                                continue;
                            }
                            let Some(subj) = prop
                                .subject_speaker
                                .as_deref()
                                .map(str::trim)
                                .filter(|s| !s.is_empty() && *s != "group")
                            else {
                                continue;
                            };
                            let Some(meta) = v.speakers.iter().find(|s| s.speaker_id == subj)
                            else {
                                continue;
                            };
                            let is_adv = !meta.adversarial_flags.is_empty()
                                || severe_abuse_speakers.contains(meta.speaker_id.as_str());
                            let tier = if meta.is_owner {
                                "owner"
                            } else {
                                match meta.relationship_tier {
                                    Some(silian_world::RelationshipTier::Close) => "close",
                                    Some(silian_world::RelationshipTier::Acquaintance) => {
                                        "acquaintance"
                                    }
                                    Some(silian_world::RelationshipTier::Guarded) => "guarded",
                                    _ => "stranger",
                                }
                            };
                            let spk_id = meta.speaker_id.as_str();
                            let _ = super::living_self::record_evolution_evidence_in_tx(
                                tx,
                                "reflect_memory",
                                &v.turn,
                                spk_id,
                                tier,
                                is_adv,
                                &prop.text,
                                now,
                            )?;
                        }
                    }
                }
                if v.kind == "private" && !r.followups.is_empty() {
                    let _ = super::proactive_companion::record_reflect_followups_in_tx(
                        tx,
                        &v.audience,
                        &v.turn,
                        &r.followups,
                        now,
                    )?;
                }
            }

            // Sole single-writer of `social_observations` + `global_social_states` for LLM turns.
            let mut spk_stmt = db(tx.prepare(
                "select distinct i.actor from turn_inputs ti
                 join inbox i on i.input_id=ti.input
                 where ti.turn=?1",
            ))?;
            let turn_actors: Vec<String> =
                db(db(spk_stmt.query_map([&v.turn], |r| r.get(0)))?.collect())?;
            drop(spk_stmt);
            let speaker_id_for_actor = |actor: &str| -> String {
                if let Some(uid) = actor.rsplit_once(":user:").map(|(_, u)| u) {
                    format!("user:{uid}")
                } else {
                    format!("local:{actor}")
                }
            };
            let mut sid_to_actor: std::collections::BTreeMap<String, String> =
                std::collections::BTreeMap::new();
            for a in &turn_actors {
                sid_to_actor.insert(speaker_id_for_actor(a), a.clone());
            }
            let is_speaker_adversarial = |sid: &str| -> bool {
                v.speakers
                    .iter()
                    .find(|s| s.speaker_id == sid)
                    .is_some_and(|s| !s.adversarial_flags.is_empty())
            };
            let group_scope = if v.kind == "group" {
                v.audience.as_str()
            } else {
                ""
            };

            let turn_replied: bool = db(tx.query_row(
                "select exists(
                     select 1 from events e
                     left join event_origins eo on eo.message_id=e.message_id
                     where e.input_id=?1
                       and e.kind='assistant_message'
                       and coalesce(eo.origin, 'llm_chat')='llm_chat'
                 )",
                [&v.input],
                |r| r.get(0),
            ))?;

            let reflect_grades = reflection.map(|r| r.social_grades.as_slice()).unwrap_or(&[]);
            if !reflect_grades.is_empty() {
                for sg in reflect_grades {
                    let Some(actor) = sid_to_actor.get(&sg.speaker_id) else {
                        continue;
                    };
                    if is_speaker_adversarial(&sg.speaker_id) && sg.grade.is_positive_or_repair() {
                        continue;
                    }
                    let Some((obs_kind, valence, intensity)) = sg.grade.to_observation_params()
                    else {
                        // TrivialNeutral -> skip writing social_observations
                        continue;
                    };
                    let person_id = super::world::resolve_person_id_in_tx(tx, actor)?;
                    let obs_id = if sg.grade == SocialGrade::SevereAbuse {
                        format!("obs:abuse:{}:{}", v.turn, sg.speaker_id)
                    } else {
                        format!("obs:turn:{}:{}", v.turn, sg.speaker_id)
                    };
                    let judgment = format!("reflect:{}", sg.grade.as_str());
                    let inserted = db(tx.execute(
                        "insert or ignore into social_observations(
                            id,person_id,audience,group_scope,kind,valence,intensity,judgment,
                            asserted_by,review_state,support_ref,counter_ref,valid_until,
                            superseded_by,retracted,occurred_at
                         ) values(?1,?2,?3,?4,?5,?6,?7,?8,'reflect','auto',?9,null,null,null,0,?10)",
                        params![
                            obs_id,
                            person_id,
                            v.kind,
                            group_scope,
                            obs_kind,
                            valence,
                            intensity,
                            judgment,
                            format!("turn:{}", v.turn),
                            now
                        ],
                    ))?;
                    if inserted > 0 {
                        let _ = super::world::recompute_global_social_state(tx, &person_id, now)?;
                        let impulse = match sg.grade {
                            SocialGrade::SevereAbuse => Some(MoodImpulse::BoundaryStrike),
                            SocialGrade::SeriousConflict => Some(MoodImpulse::Conflict),
                            SocialGrade::SincereRepair => Some(MoodImpulse::WarmRepair),
                            SocialGrade::WarmPositive | SocialGrade::NormalPositive => {
                                Some(MoodImpulse::PositiveChat)
                            }
                            SocialGrade::TrivialNeutral | SocialGrade::MildFriction => None,
                        };
                        if let Some(imp) = impulse {
                            let _ =
                                super::mood_protection::apply_mood_impulse_in_tx(tx, imp, now)?;
                        }
                        if sg.grade == SocialGrade::SevereAbuse {
                            // Semantic severe abuse confirmed in context by Reflect:
                            // escalate independent self-protection gate (Owner treated identically),
                            // log security anomaly, and escalate group non-owner strike cooldown.
                            let _ = super::mood_protection::escalate_protection_gate_in_tx(
                                tx,
                                &person_id,
                                2,
                                "severe_abuse",
                                now,
                            )?;
                            let (ck, ri, sid, _, _) =
                                super::onebot::lookup_conversation_route(tx, &v.audience)?;
                            db(tx.execute(
                                "insert into channel_anomalies(route_instance,self_id,generation,kind,detail,at_ms)
                                 values(?1,?2,0,'severe_abuse',?3,?4)",
                                params![
                                    ri,
                                    sid,
                                    format!("turn={} conv={} actor={actor}", v.turn, v.audience),
                                    now
                                ],
                            ))?;
                            let is_owner_speaker = v
                                .speakers
                                .iter()
                                .find(|s| s.speaker_id == sg.speaker_id)
                                .is_some_and(|s| s.is_owner)
                                || (ck == "onebot"
                                    && super::migration::is_owner_actor_for_instance(
                                        tx,
                                        actor,
                                        &format!("onebot:{ri}:{sid}"),
                                    )?);
                            if v.kind == "group" && !is_owner_speaker {
                                let cooldown = super::admin_store::record_abuse_strike_in_tx(
                                    tx,
                                    &ri,
                                    &sid,
                                    actor,
                                    "severe_abuse",
                                    now,
                                )?;
                                if cooldown.is_some() {
                                    tracing::warn!(
                                        event = "severe_abuse_cooldown",
                                        instance = %ri,
                                        conv = %v.audience,
                                        actor = %actor,
                                        cooldown_until = ?cooldown,
                                        "actor escalated to automatic cooldown after reflect-confirmed severe abuse"
                                    );
                                }
                            }
                        }
                    }
                }
            } else if turn_replied {
                // Fallback when Reflect failed, was skipped, or returned no social_grades:
                // record default NormalPositive for non-adversarial direct-addressed / primary speaker(s).
                let fallback_actors: Vec<&String> = if !v.direct_addressed_actors.is_empty() {
                    v.direct_addressed_actors.iter().collect()
                } else {
                    vec![&v.primary_actor]
                };
                let mut seen_pids = std::collections::BTreeSet::new();
                let multi = fallback_actors.len() > 1;
                for actor in fallback_actors {
                    let sid = speaker_id_for_actor(actor);
                    if is_speaker_adversarial(&sid) {
                        continue;
                    }
                    let person_id = super::world::resolve_person_id_in_tx(tx, actor)?;
                    if !seen_pids.insert(person_id.clone()) {
                        continue;
                    }
                    let obs_id = if multi {
                        format!("obs:turn:{}:{sid}", v.turn)
                    } else {
                        format!("obs:turn:{}", v.turn)
                    };
                    let inserted = db(tx.execute(
                        "insert or ignore into social_observations(
                            id,person_id,audience,group_scope,kind,valence,intensity,judgment,
                            asserted_by,review_state,support_ref,counter_ref,valid_until,
                            superseded_by,retracted,occurred_at
                         ) values(?1,?2,?3,?4,'interaction',200,300,'turn_interaction','runtime','auto',?5,null,null,null,0,?6)",
                        params![
                            obs_id,
                            person_id,
                            v.kind,
                            group_scope,
                            format!("turn:{}", v.turn),
                            now
                        ],
                    ))?;
                    if inserted > 0 {
                        let _ = super::world::recompute_global_social_state(tx, &person_id, now)?;
                        let _ = super::mood_protection::apply_mood_impulse_in_tx(
                            tx,
                            MoodImpulse::PositiveChat,
                            now,
                        )?;
                    }
                }
            }

            if mem_mutated {
                db(tx.execute("update revisions set basis=basis+1 where id=1", []))?;
            }
            Ok(mem_mutated)
        })?;
        if wrote_mem {
            self.invalidate_cache();
        }
        Ok(())
    }
}

impl silian_kernel::Calendar for Store {
    fn availability(&self, w: &Window) -> Result<bool, Error> {
        let c = self.db.lock().map_err(|_| Error::Unavailable)?;
        free(&c, w)
    }
}
