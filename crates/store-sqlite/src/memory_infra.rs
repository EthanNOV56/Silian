//! v9 memory infrastructure: FTS5 & binary vector sync, normalized 2-hop graph retrieval,
//! 4-source union recall, bounded agentic sub-queries, atom lifecycle decay/reinforcement/archival,
//! day/idle-window reflection with atom extraction, same-domain semantic consolidation, and
//! resumable batched reindexing.
use super::*;
use serde_json::{Value, json};
use silian_kernel::{
    CandidateFact, ExtractedAtom, MemorizeProposal, RecallPrefilterPlan, RecallSubQuery,
    SearchCandidate, SummaryPlan, TurnView, VectorPoolEntry,
};
use silian_memory::{
    AtomType, DecayType, Embedder, SourceKey, SourceRef, build_fts_match_query,
    compute_decay_score, compute_ttl, cosine, decay_importance_bp, decode_vector_f32_le,
    encode_vector_f32_le, tokenize_for_fts,
};
use silian_policy::Scope;
use std::collections::{BTreeMap, BTreeSet, VecDeque};

const MS_PER_DAY: i64 = 86_400_000;
const REINFORCE_DEBOUNCE_MS: i64 = 60_000;

/// Metadata snapshot loaded from `memory_meta` (or safe v9 defaults when absent).
#[derive(Clone, Debug)]
pub(super) struct MetaSnapshot {
    pub atom_type: AtomType,
    pub importance_bp: u16,
    pub decay_type: DecayType,
    pub ttl_days: u32,
    pub last_accessed_at: i64,
    pub pinned: bool,
}

impl MetaSnapshot {
    pub(super) fn default_for(known_at: i64) -> Self {
        Self {
            atom_type: AtomType::Unknown,
            importance_bp: 5000,
            decay_type: DecayType::Exponential,
            ttl_days: 30,
            last_accessed_at: known_at,
            pinned: false,
        }
    }
}

pub(super) fn read_vector_from_row(
    dim: i64,
    vec_text: Option<&str>,
    vec_blob: Option<&[u8]>,
) -> Option<(usize, Vec<f32>)> {
    let d = usize::try_from(dim).ok()?;
    if d == 0 {
        return None;
    }
    if let Some(blob) = vec_blob
        && !blob.is_empty()
        && let Some(v) = decode_vector_f32_le(blob, d)
    {
        return Some((d, v));
    }
    if let Some(txt) = vec_text
        && !txt.is_empty()
        && let Ok(parsed) = serde_json::from_str::<Vec<f32>>(txt)
        && parsed.len() == d
        && parsed.iter().all(|x| x.is_finite())
    {
        return Some((d, parsed));
    }
    None
}

#[allow(clippy::too_many_arguments)]
pub(super) fn write_vector_in_tx(
    tx: &Transaction,
    instance: &str,
    kind: &str,
    id: &str,
    rev: i64,
    fingerprint: &str,
    dim: usize,
    vector: &[f32],
) -> Result<usize, Error> {
    if vector.len() != dim || vector.iter().any(|x| !x.is_finite()) {
        return Err(Error::Invalid);
    }
    let blob = encode_vector_f32_le(vector);
    db(tx.execute(
        "insert or replace into memory_vectors(instance,kind,id,rev,model,dimension,vector,vec_blob)
         select s.instance,s.kind,s.id,s.rev,?1,?2,'',?3
         from memory_sources s
         left join memory_meta mm on mm.instance=s.instance and mm.kind=s.kind and mm.id=s.id
         where s.instance=?4 and s.kind=?5 and s.id=?6 and s.rev=?7 and s.state='active'
           and (mm.status is null or mm.status='active')",
        params![fingerprint, dim as i64, blob, instance, kind, id, rev],
    ))
}

pub(super) fn sync_memory_fts_in_tx(
    tx: &Transaction,
    instance: &str,
    kind: &str,
    id: &str,
    text: &str,
) -> Result<(), Error> {
    db(tx.execute(
        "delete from memory_fts where instance=?1 and kind=?2 and id=?3",
        params![instance, kind, id],
    ))?;
    let tokens = tokenize_for_fts(text);
    if !tokens.is_empty() {
        db(tx.execute(
            "insert into memory_fts(tokens,instance,kind,id) values(?1,?2,?3,?4)",
            params![tokens, instance, kind, id],
        ))?;
    }
    Ok(())
}

pub(super) fn delete_memory_fts_in_tx(
    tx: &Transaction,
    instance: &str,
    kind: &str,
    id: &str,
) -> Result<(), Error> {
    db(tx.execute(
        "delete from memory_fts where instance=?1 and kind=?2 and id=?3",
        params![instance, kind, id],
    ))?;
    Ok(())
}

fn canonicalize_entity_name(raw: &str) -> String {
    raw.trim()
        .chars()
        .filter(|c| !c.is_control())
        .flat_map(char::to_lowercase)
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// Resolve a normalized graph node key (`person:<id>` when bound/person-prefixed, else `entity:<canonical>`)
/// and upsert into `memory_graph_nodes`.
pub(super) fn normalize_graph_node_in_tx(
    tx: &Transaction,
    raw_value: &str,
    now: i64,
) -> Result<String, Error> {
    let display = raw_value.trim();
    let canonical = canonicalize_entity_name(display);
    let (node_key, node_type, canon_val) = if let Some(rest) = display.strip_prefix("person:") {
        let c = canonicalize_entity_name(rest);
        (format!("person:{c}"), "person".to_owned(), c)
    } else {
        // Check if a trusted binding matches this actor or person label.
        let bound: Option<String> = db(tx
            .query_row(
                "select person from memory_bindings where actor=?1 or person=?1 limit 1",
                [display],
                |r| r.get(0),
            )
            .optional())?;
        if let Some(p) = bound {
            let clean = p.strip_prefix("person:").unwrap_or(&p);
            let c = canonicalize_entity_name(clean);
            (format!("person:{c}"), "person".to_owned(), c)
        } else {
            (
                format!("entity:{canonical}"),
                "entity".to_owned(),
                canonical.clone(),
            )
        }
    };
    db(tx.execute(
        "insert into memory_graph_nodes(node_key,node_type,canonical_value,display_value,updated_at)
         values(?1,?2,?3,?4,?5)
         on conflict(node_key) do update set
           display_value=case when excluded.display_value<>'' then excluded.display_value else memory_graph_nodes.display_value end,
           updated_at=max(memory_graph_nodes.updated_at, excluded.updated_at)",
        params![node_key, node_type, canon_val, display, now],
    ))?;
    Ok(node_key)
}

#[allow(clippy::too_many_arguments)]
pub(super) fn upsert_relation_graph_in_tx(
    tx: &Transaction,
    instance: &str,
    kind: &str,
    id: &str,
    rev: i64,
    subject: &str,
    predicate: &str,
    object: &str,
    now: i64,
) -> Result<(), Error> {
    let subj_key = normalize_graph_node_in_tx(tx, subject, now)?;
    let obj_key = normalize_graph_node_in_tx(tx, object, now)?;
    db(tx.execute(
        "insert into memory_relation_meta(
            instance,kind,id,rev,subject,predicate,object,
            subject_node_key,object_node_key,weight_bp,confidence_bp,status
         ) values(?1,?2,?3,?4,?5,?6,?7,?8,?9,10000,8000,'active')
         on conflict(instance,kind,id,rev,subject,predicate,object) do update set
            subject_node_key=excluded.subject_node_key,
            object_node_key=excluded.object_node_key,
            status='active'",
        params![
            instance, kind, id, rev, subject, predicate, object, subj_key, obj_key
        ],
    ))?;
    db(tx.execute(
        "delete from memory_graph_fts
         where instance=?1 and kind=?2 and id=?3 and rev=?4 and subject=?5 and predicate=?6 and object=?7",
        params![instance, kind, id, rev, subject, predicate, object],
    ))?;
    let tokens = tokenize_for_fts(&format!("{subject} {predicate} {object}"));
    if !tokens.is_empty() {
        db(tx.execute(
            "insert into memory_graph_fts(tokens,instance,kind,id,rev,subject,predicate,object)
             values(?1,?2,?3,?4,?5,?6,?7,?8)",
            params![tokens, instance, kind, id, rev, subject, predicate, object],
        ))?;
    }
    Ok(())
}

/// Remove derived FTS, vector, graph FTS, and orphaned graph nodes when a source is forgotten/deleted.
/// Also purges derived FTS/vector rows for any summaries/atoms whose `memory_supports` depend on this leaf.
pub(super) fn cleanup_forgotten_source_derived_in_tx(
    tx: &Transaction,
    instance: &str,
    kind: &str,
    id: &str,
) -> Result<(), Error> {
    // 1. Direct derived rows & disclosure classification
    db(tx.execute(
        "delete from memory_vectors where instance=?1 and kind=?2 and id=?3",
        params![instance, kind, id],
    ))?;
    db(tx.execute(
        "delete from memory_disclosure where instance=?1 and kind=?2 and id=?3",
        params![instance, kind, id],
    ))?;
    delete_memory_fts_in_tx(tx, instance, kind, id)?;
    db(tx.execute(
        "delete from memory_graph_fts where instance=?1 and kind=?2 and id=?3",
        params![instance, kind, id],
    ))?;
    db(tx.execute(
        "update memory_relation_meta set status='deleted'
         where instance=?1 and kind=?2 and id=?3 and status<>'deleted'",
        params![instance, kind, id],
    ))?;

    // 2. Derived summaries/atoms depending on this leaf via `memory_supports` or `memory_meta.parent_*`.
    let mut dep_stmt = db(tx.prepare(
        "select distinct instance,kind,id from memory_supports
         where leaf_instance=?1 and leaf_kind=?2 and leaf_id=?3
         union
         select distinct instance,kind,id from memory_meta
         where parent_instance=?1 and parent_kind=?2 and parent_id=?3",
    ))?;
    let dependents: Vec<(String, String, String)> = db(db(dep_stmt
        .query_map(params![instance, kind, id], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?))
        }))?
    .collect())?;
    drop(dep_stmt);

    for (di, dk, did) in dependents {
        db(tx.execute(
            "delete from memory_vectors where instance=?1 and kind=?2 and id=?3",
            params![di, dk, did],
        ))?;
        db(tx.execute(
            "delete from memory_disclosure where instance=?1 and kind=?2 and id=?3",
            params![di, dk, did],
        ))?;
        delete_memory_fts_in_tx(tx, &di, &dk, &did)?;
        db(tx.execute(
            "delete from memory_graph_fts where instance=?1 and kind=?2 and id=?3",
            params![di, dk, did],
        ))?;
        db(tx.execute(
            "update memory_relation_meta set status='deleted'
             where instance=?1 and kind=?2 and id=?3 and status<>'deleted'",
            params![di, dk, did],
        ))?;
    }

    // 3. Delete orphaned graph nodes that no active relation references.
    prune_orphan_graph_nodes_in_tx(tx)?;
    Ok(())
}

/// Remove `memory_relation_meta` rows referencing deleted edges if needed, and delete any
/// `memory_graph_nodes` with zero active `memory_relation_meta` references.
pub(super) fn prune_orphan_graph_nodes_in_tx(tx: &Transaction) -> Result<usize, Error> {
    // Drop non-active relation_meta rows first so foreign keys on `memory_graph_nodes` release cleanly.
    db(tx.execute(
        "delete from memory_relation_meta where status<>'active'",
        [],
    ))?;
    db(tx.execute(
        "delete from memory_graph_nodes
         where not exists(
             select 1 from memory_relation_meta rm
             where rm.status='active'
               and (rm.subject_node_key=memory_graph_nodes.node_key
                    or rm.object_node_key=memory_graph_nodes.node_key)
         )",
        [],
    ))
}

/// Cleanup all derived rows for a set of sources affected by `forget-scope`.
pub(super) fn cleanup_scope_forgotten_derived_in_tx(
    tx: &Transaction,
    sources: &[(String, String, String)],
) -> Result<(), Error> {
    for (inst, kind, id) in sources {
        cleanup_forgotten_source_derived_in_tx(tx, inst, kind, id)?;
    }
    Ok(())
}

/// Backfill `memory_fts`, `memory_graph_nodes`, `memory_relation_meta`, and `memory_graph_fts`
/// during `v8 -> v9` migration (called after `history::track` so authoritative graph nodes/meta
/// are journaled while derived FTS tables stay outside the journal).
pub(super) fn backfill_v9_in_tx(tx: &Transaction, now: i64) -> Result<(), Error> {
    let mut s_stmt = db(tx.prepare(
        "select s.instance, s.kind, s.id, s.text
         from memory_sources s
         left join memory_meta mm on mm.instance=s.instance and mm.kind=s.kind and mm.id=s.id
         where s.state='active' and s.text is not null
           and (mm.status is null or mm.status='active')
           and not exists(
               select 1 from memory_supports d
               left join memory_sources leaf
                 on leaf.instance=d.leaf_instance and leaf.kind=d.leaf_kind and leaf.id=d.leaf_id
               where d.instance=s.instance and d.kind=s.kind and d.id=s.id and d.rev=s.rev
                 and (leaf.rev is null or leaf.rev<>d.leaf_rev or leaf.state<>'active')
           )",
    ))?;
    let active_rows: Vec<(String, String, String, String)> = db(db(
        s_stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
    )?
    .collect())?;
    drop(s_stmt);
    for (inst, kind, id, text) in &active_rows {
        sync_memory_fts_in_tx(tx, inst, kind, id, text)?;
    }

    let mut r_stmt = db(tx.prepare(
        "select r.instance, r.kind, r.id, r.rev, r.subject, r.predicate, r.object
         from memory_relations r
         join memory_sources s
           on s.instance=r.instance and s.kind=r.kind and s.id=r.id and s.rev=r.rev and s.state='active'
         left join memory_meta mm on mm.instance=s.instance and mm.kind=s.kind and mm.id=s.id
         where mm.status is null or mm.status='active'",
    ))?;
    let rel_rows: Vec<(String, String, String, i64, String, String, String)> = db(db(r_stmt
        .query_map([], |r| {
            Ok((
                r.get(0)?,
                r.get(1)?,
                r.get(2)?,
                r.get(3)?,
                r.get(4)?,
                r.get(5)?,
                r.get(6)?,
            ))
        }))?
    .collect())?;
    drop(r_stmt);
    for (inst, kind, id, rev, subj, pred, obj) in &rel_rows {
        upsert_relation_graph_in_tx(tx, inst, kind, id, *rev, subj, pred, obj, now)?;
    }
    Ok(())
}

type AuthorizedSource = (SourceRef, String, String, String, i64, MetaSnapshot);

type AuthorizedRow = (
    i64,
    String,
    String,
    String,
    Option<String>,
    i64,
    Option<String>,
    Option<i64>,
    Option<String>,
    Option<i64>,
    Option<i64>,
    Option<i64>,
);

/// Shared authorization SQL helper for a single `memory_sources` row given `(now, rooms_json, audience, person)`.
fn is_source_authorized_in_tx(
    tx: &Transaction,
    key: &SourceKey,
    rooms_json: &str,
    rooms_vec: &[String],
    audience: &str,
    person: Option<&str>,
    now: i64,
) -> Result<Option<AuthorizedSource>, Error> {
    let row: Option<AuthorizedRow> = db(tx
        .query_row(
            "select s.rev, s.text, s.room, s.scope, s.person, s.known_at,
                    mm.atom_type, mm.importance_bp, mm.decay_type, mm.ttl_days, mm.last_accessed_at, mm.pinned
             from memory_sources s
             left join memory_meta mm on mm.instance=s.instance and mm.kind=s.kind and mm.id=s.id
             where s.instance=?1 and s.kind=?2 and s.id=?3
               and s.state='active' and s.text is not null and s.known_at<=?4
               and (mm.status is null or mm.status='active')
               and ((s.scope='group' and s.room in (select value from json_each(?5)))
                    or (s.scope in ('private','original_private') and s.person=?6))
               and not exists(select 1 from memory_times t where t.instance=s.instance and t.kind=s.kind and t.id=s.id and (t.valid_from>?4 or t.valid_until<=?4))
               and not exists(select 1 from memory_truncated_domains td join memory_delete_watermarks w on w.domain=td.domain
                   where td.instance=s.instance and td.kind=s.kind and td.id=s.id and td.rev=s.rev and w.watermark>td.delete_watermark)
               and not exists(select 1 from memory_supports d
                   left join memory_sources leaf on leaf.instance=d.leaf_instance and leaf.kind=d.leaf_kind and leaf.id=d.leaf_id
                   left join memory_times lt on lt.instance=leaf.instance and lt.kind=leaf.kind and lt.id=leaf.id
                   where d.instance=s.instance and d.kind=s.kind and d.id=s.id and d.rev=s.rev and
                   (leaf.rev is null or leaf.rev<>d.leaf_rev or leaf.state<>'active' or leaf.known_at>?4 or lt.valid_from>?4 or lt.valid_until<=?4
                    or ((leaf.instance='local:dev' or leaf.instance like 'onebot:%') and leaf.kind='message' and (
                        (leaf.scope='private' and leaf.room<>?7 and not exists(select 1 from event_readers er where er.message_id=leaf.id and er.actor=leaf.speaker))
                        or ((leaf.scope<>'private' or leaf.room=?7) and exists(select actor from members where conversation=?7 and since<=?4 and (until is null or until>?4) except select actor from event_readers where message_id=leaf.id))
                    ))))
               and ((s.instance<>'local:dev' and s.instance not like 'onebot:%') or s.kind<>'message'
                    or (s.scope='private' and s.room<>?7 and exists(select 1 from event_readers er where er.message_id=s.id and er.actor=s.speaker))
                    or ((s.scope<>'private' or s.room=?7) and not exists(select actor from members where conversation=?7 and since<=?4 and (until is null or until>?4)
                        except select actor from event_readers where message_id=s.id)))",
            params![key.instance, key.kind, key.id, now, rooms_json, person, audience],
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
                    r.get(9)?,
                    r.get(10)?,
                    r.get(11)?,
                ))
            },
        )
        .optional())?;
    let Some((
        rev_i64,
        text,
        room,
        scope_str,
        owner,
        known_at,
        atom_type,
        imp,
        decay,
        ttl,
        last_acc,
        pinned,
    )) = row
    else {
        return Ok(None);
    };
    let Some(domain) = Scope::from_metadata(
        if scope_str == "original_private" {
            "private"
        } else {
            &scope_str
        },
        owner.as_deref(),
        Some(&room),
        scope_str == "original_private",
    ) else {
        return Ok(None);
    };
    if !domain.allows_rooms(person.is_some(), person, audience, rooms_vec) {
        return Ok(None);
    }
    let Ok(rev) = u64::try_from(rev_i64) else {
        return Ok(None);
    };
    let def = MetaSnapshot::default_for(known_at);
    let meta = MetaSnapshot {
        atom_type: atom_type
            .as_deref()
            .map(AtomType::parse)
            .unwrap_or(def.atom_type),
        importance_bp: imp
            .map(|v| v.clamp(0, 10_000) as u16)
            .unwrap_or(def.importance_bp),
        decay_type: decay
            .as_deref()
            .map(DecayType::parse)
            .unwrap_or(def.decay_type),
        ttl_days: ttl.map(|v| v.max(1) as u32).unwrap_or(def.ttl_days),
        last_accessed_at: last_acc.filter(|&v| v > 0).unwrap_or(known_at),
        pinned: pinned.unwrap_or(0) != 0,
    };
    Ok(Some((
        SourceRef {
            key: key.clone(),
            rev,
        },
        text,
        room,
        scope_str,
        known_at,
        meta,
    )))
}

type CachedVectorRow = (String, i64, Option<String>, Option<Vec<u8>>);

fn load_cached_vector_in_tx(
    tx: &Transaction,
    source: &SourceRef,
) -> Result<Option<(String, usize, Vec<f32>)>, Error> {
    let rev = i64::try_from(source.rev).unwrap_or(0);
    let row: Option<CachedVectorRow> = db(tx
        .query_row(
            "select model, dimension, vector, vec_blob from memory_vectors
             where instance=?1 and kind=?2 and id=?3 and rev=?4",
            params![source.key.instance, source.key.kind, source.key.id, rev],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .optional())?;
    Ok(row.and_then(|(m, d, vt, vb)| {
        let (dim, vec) = read_vector_from_row(d, vt.as_deref(), vb.as_deref())?;
        Some((m, dim, vec))
    }))
}

fn resolve_fact_room_label_in_tx(
    tx: &Transaction,
    scope_str: &str,
    room: &str,
) -> Result<Option<String>, Error> {
    if scope_str == "group" {
        super::group_metadata::format_group_room_label_in_tx(tx, room)
    } else {
        Ok(None)
    }
}

fn format_display_text_for_source_in_tx(
    tx: &Transaction,
    source: &SourceRef,
    raw_text: &str,
    scope_str: &str,
    room: &str,
) -> Result<(String, Vec<String>, Option<String>), Error> {
    let rev = i64::try_from(source.rev).unwrap_or(0);
    let mut estmt = db(tx.prepare(
        "select subject,predicate,object,asserted_by,attribution from memory_relations
         where instance=?1 and kind=?2 and id=?3 and rev=?4
         order by subject,predicate,object",
    ))?;
    let edges: Vec<(String, String, String, String, String)> = db(db(estmt.query_map(
        params![source.key.instance, source.key.kind, source.key.id, rev],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
    ))?
    .collect())?;
    let mut rel_summaries = Vec::new();
    for (subj, pred, obj, who, attr) in &edges {
        let verb = if attr == "hearsay" {
            "认为"
        } else {
            "说过"
        };
        let summary = format!("{who}说（{who}{verb}）：{subj}{pred}{obj}");
        if !rel_summaries.contains(&summary) {
            rel_summaries.push(summary);
        }
    }
    let room_label = resolve_fact_room_label_in_tx(tx, scope_str, room)?;
    let display_text = if let Some((_, _, _, who, attr)) = edges.first() {
        let verb = if attr == "hearsay" {
            "认为"
        } else {
            "说过"
        };
        format!("{who}说（{who}{verb}）：「{raw_text}」")
    } else if source.key.kind == "message" && scope_str == "group" {
        let speaker_opt: Option<Option<String>> = db(tx
            .query_row(
                "select speaker from memory_sources
                 where instance=?1 and kind=?2 and id=?3 and rev=?4",
                params![source.key.instance, source.key.kind, source.key.id, rev],
                |r| r.get(0),
            )
            .optional())?;
        if let Some(Some(speaker)) = speaker_opt
            && !speaker.trim().is_empty()
        {
            let label =
                super::onebot::resolve_actor_display_label_in_tx(tx, Some(room), &speaker, None)?;
            format!("[{label} 曾说] {raw_text}")
        } else {
            raw_text.to_owned()
        }
    } else {
        raw_text.to_owned()
    };
    Ok((display_text, rel_summaries, room_label))
}

/// Build an expanded retrieval query by prepending up to `query_context_turns` recent authorized
/// user utterances from the same conversation within `query_context_window_ms`.
fn build_expanded_query_in_tx(
    tx: &Transaction,
    audience: &str,
    exclude_turn: &str,
    base_query: &str,
    cfg: &MemoryInfraConfig,
    now: i64,
) -> Result<Option<String>, Error> {
    if cfg.query_context_turns == 0 || cfg.query_context_window_ms <= 0 {
        return Ok(None);
    }
    let cutoff = now.saturating_sub(cfg.query_context_window_ms);
    let lim = i64::try_from(cfg.query_context_turns.min(4)).unwrap_or(2);
    let mut stmt = db(tx.prepare(
        "select e.body from events e
         left join inbox i on i.input_id=e.input_id
         left join memory_sources s on s.instance=coalesce(i.instance,'local:dev') and s.kind='message' and s.id=e.message_id
         where e.conversation=?1 and e.kind='user_message'
           and e.occurred_at>=?2 and e.occurred_at<=?3
           and (e.input_id is null or e.input_id not in (select input from turn_inputs where turn=?4))
           and (s.state is null or s.state='active')
           and ltrim(e.body) not like '/%'
           and not exists(
               select m.actor from members m
               where m.conversation=?1 and m.since<=?3 and (m.until is null or m.until>?3)
               except select r.actor from event_readers r where r.message_id=e.message_id
           )
         order by e.seq desc limit ?5",
    ))?;
    let mut recent: Vec<String> = db(db(stmt
        .query_map(params![audience, cutoff, now, exclude_turn, lim], |r| {
            r.get(0)
        }))?
    .collect())?;
    if recent.is_empty() {
        return Ok(None);
    }
    recent.reverse();
    recent.push(base_query.to_owned());
    Ok(Some(recent.join(" ")))
}

/// Output of the 4-source authorized union retrieval in `begin_attempt`.
pub(super) struct FourSourceRecallResult {
    pub plan: RecallPrefilterPlan,
    pub candidate_facts: Vec<CandidateFact>,
    pub sources: Vec<SourceRef>,
    pub existing_relations: Vec<String>,
}

/// 4-source authorized union retrieval (replaces the legacy 256-row hard truncation):
/// - Source A: FTS5 document index (`memory_fts`) joined with strict authorization predicates
/// - Source B: Recency reserve (`recency_reserve + 16` most recent authorized rows)
/// - Source C: Binary vector scan pool (up to `vector_scan_limit` authorized vectors, scanned outside DB lock)
/// - Source D: 2-hop normalized graph expansion (`memory_graph_fts` + `memory_relation_meta`) strictly over authorized edges
#[allow(clippy::too_many_arguments)]
pub(super) fn build_four_source_recall_in_tx(
    tx: &Transaction,
    rooms_json: &str,
    rooms_vec: &[String],
    audience: &str,
    personal: bool,
    person: Option<&str>,
    exclude_turn: &str,
    base_query: &str,
    commitments: Vec<String>,
    cfg: &MemoryInfraConfig,
    now: i64,
) -> Result<FourSourceRecallResult, Error> {
    let expanded_query =
        build_expanded_query_in_tx(tx, audience, exclude_turn, base_query, cfg, now)?;
    let eff_query = expanded_query.as_deref().unwrap_or(base_query);

    let mut union_keys: Vec<SourceKey> = Vec::new();
    let mut seen_keys: BTreeSet<SourceKey> = BTreeSet::new();
    let mut graph_scores: BTreeMap<SourceKey, f32> = BTreeMap::new();
    let mut graph_hints: Vec<String> = Vec::new();

    let push_key = |k: SourceKey, keys: &mut Vec<SourceKey>, seen: &mut BTreeSet<SourceKey>| {
        if seen.insert(k.clone()) {
            keys.push(k);
        }
    };

    // Source A: FTS5 document path (authorized JOIN, BM25 coarse top-N).
    if let Some(fts_match) = build_fts_match_query(eff_query) {
        let fts_lim = i64::try_from(cfg.fts_candidate_limit.clamp(16, 512)).unwrap_or(128);
        let mut stmt = db(tx.prepare(
            "select f.instance, f.kind, f.id
             from memory_fts f
             join memory_sources s on s.instance=f.instance and s.kind=f.kind and s.id=f.id
             left join memory_meta mm on mm.instance=s.instance and mm.kind=s.kind and mm.id=s.id
             where memory_fts match ?1
               and s.state='active' and s.text is not null and length(trim(s.text))>0 and s.known_at<=?2
               and (mm.status is null or mm.status='active')
               and ((s.scope='group' and s.room in (select value from json_each(?3)))
                    or (s.scope in ('private','original_private') and s.person=?4))
             order by bm25(memory_fts) asc, s.known_at desc
             limit ?5",
        ))?;
        if let Ok(rows) =
            stmt.query_map(params![fts_match, now, rooms_json, person, fts_lim], |r| {
                Ok(SourceKey {
                    instance: r.get(0)?,
                    kind: r.get(1)?,
                    id: r.get(2)?,
                })
            })
        {
            for k in rows.flatten() {
                push_key(k, &mut union_keys, &mut seen_keys);
            }
        }
    }

    // Source B: Recency reserve (always retain newest `recency_reserve + 16` authorized items).
    {
        let rec_lim = i64::try_from(cfg.recency_reserve.saturating_add(16).min(64)).unwrap_or(18);
        let mut stmt = db(tx.prepare(
            "select s.instance, s.kind, s.id
             from memory_sources s
             left join memory_meta mm on mm.instance=s.instance and mm.kind=s.kind and mm.id=s.id
             where s.state='active' and s.text is not null and length(trim(s.text))>0 and s.known_at<=?1
               and (mm.status is null or mm.status='active')
               and ((s.scope='group' and s.room in (select value from json_each(?2)))
                    or (s.scope in ('private','original_private') and s.person=?3))
             order by (s.room=?4) desc, s.known_at desc, s.rowid desc
             limit ?5",
        ))?;
        let keys: Vec<SourceKey> = db(db(stmt.query_map(
            params![now, rooms_json, person, audience, rec_lim],
            |r| {
                Ok(SourceKey {
                    instance: r.get(0)?,
                    kind: r.get(1)?,
                    id: r.get(2)?,
                })
            },
        ))?
        .collect())?;
        for k in keys {
            push_key(k, &mut union_keys, &mut seen_keys);
        }
    }

    // Source D: Normalized 2-hop graph path (strictly over authorized active edges).
    if cfg.graph_candidate_limit > 0
        && let Some(fts_match) = build_fts_match_query(eff_query)
    {
        let g_lim = i64::try_from(cfg.graph_candidate_limit.min(128)).unwrap_or(32);
        let mut seed_stmt = db(tx.prepare(
            "select g.instance, g.kind, g.id, g.rev, g.subject, g.predicate, g.object,
                    rm.subject_node_key, rm.object_node_key
             from memory_graph_fts g
             join memory_sources s on s.instance=g.instance and s.kind=g.kind and s.id=g.id and s.rev=g.rev
             join memory_relation_meta rm
               on rm.instance=g.instance and rm.kind=g.kind and rm.id=g.id and rm.rev=g.rev
              and rm.subject=g.subject and rm.predicate=g.predicate and rm.object=g.object
              and rm.status='active'
             left join memory_meta mm on mm.instance=s.instance and mm.kind=s.kind and mm.id=s.id
             where memory_graph_fts match ?1
               and s.state='active' and s.text is not null and length(trim(s.text))>0 and s.known_at<=?2
               and (mm.status is null or mm.status='active')
               and ((s.scope='group' and s.room in (select value from json_each(?3)))
                    or (s.scope in ('private','original_private') and s.person=?4))
             order by bm25(memory_graph_fts) asc, s.known_at desc
             limit ?5",
        ))?;
        type SeedEdge = (
            String,
            String,
            String,
            i64,
            String,
            String,
            String,
            String,
            String,
        );
        let seeds: Vec<SeedEdge> = seed_stmt
            .query_map(params![fts_match, now, rooms_json, person, g_lim], |r| {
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
            })
            .ok()
            .map(|iter| iter.flatten().collect())
            .unwrap_or_default();
        drop(seed_stmt);

        let mut seed_nodes: BTreeSet<String> = BTreeSet::new();
        let mut seen_edges: BTreeSet<(String, String, String)> = BTreeSet::new();
        for (inst, kind, id, _rev, subj, pred, obj, snk, onk) in seeds {
            let k = SourceKey {
                instance: inst,
                kind,
                id,
            };
            if is_source_authorized_in_tx(tx, &k, rooms_json, rooms_vec, audience, person, now)?
                .is_none()
            {
                continue;
            }
            *graph_scores.entry(k.clone()).or_default() += 1.0;
            push_key(k, &mut union_keys, &mut seen_keys);
            seed_nodes.insert(snk);
            seed_nodes.insert(onk);
            if seen_edges.insert((subj.clone(), pred.clone(), obj.clone())) && graph_hints.len() < 8
            {
                graph_hints.push(format!("图谱关系：{subj} {pred} {obj}"));
            }
        }

        // Hop 2: expand authorized active neighbors of seed nodes.
        if !seed_nodes.is_empty() {
            let nodes_json = serde_json::to_string(&seed_nodes.into_iter().collect::<Vec<_>>())
                .map_err(|_| Error::Invalid)?;
            let mut hop2_stmt = db(tx.prepare(
                "select rm.instance, rm.kind, rm.id, rm.subject, rm.predicate, rm.object
                 from memory_relation_meta rm
                 join memory_sources s on s.instance=rm.instance and s.kind=rm.kind and s.id=rm.id and s.rev=rm.rev
                 left join memory_meta mm on mm.instance=s.instance and mm.kind=s.kind and mm.id=s.id
                 where rm.status='active'
                   and (rm.subject_node_key in (select value from json_each(?1))
                        or rm.object_node_key in (select value from json_each(?1)))
                   and s.state='active' and s.text is not null and length(trim(s.text))>0 and s.known_at<=?2
                   and (mm.status is null or mm.status='active')
                   and ((s.scope='group' and s.room in (select value from json_each(?3)))
                        or (s.scope in ('private','original_private') and s.person=?4))
                 order by s.known_at desc
                 limit ?5",
            ))?;
            let hop2_rows: Vec<(String, String, String, String, String, String)> = db(db(
                hop2_stmt.query_map(params![nodes_json, now, rooms_json, person, g_lim], |r| {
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
            drop(hop2_stmt);
            for (inst, kind, id, subj, pred, obj) in hop2_rows {
                let k = SourceKey {
                    instance: inst,
                    kind,
                    id,
                };
                if is_source_authorized_in_tx(tx, &k, rooms_json, rooms_vec, audience, person, now)?
                    .is_none()
                {
                    continue;
                }
                *graph_scores.entry(k.clone()).or_default() += 0.5;
                push_key(k, &mut union_keys, &mut seen_keys);
                if seen_edges.insert((subj.clone(), pred.clone(), obj.clone()))
                    && graph_hints.len() < 8
                {
                    graph_hints.push(format!("图谱关系(2跳)：{subj} {pred} {obj}"));
                }
            }
        }
    }

    // Source C: Authorized binary vector scan pool (up to `vector_scan_limit`, zero text copying here).
    let mut vector_pool: Vec<VectorPoolEntry> = Vec::new();
    {
        let v_lim = i64::try_from(cfg.vector_scan_limit.clamp(64, 16_384)).unwrap_or(4096);
        let mut v_stmt = db(tx.prepare(
            "select s.instance, s.kind, s.id, s.rev, s.room, s.scope, s.person, s.known_at,
                    v.model, v.dimension, v.vector, v.vec_blob
             from memory_vectors v
             join memory_sources s on s.instance=v.instance and s.kind=v.kind and s.id=v.id and s.rev=v.rev
             left join memory_meta mm on mm.instance=s.instance and mm.kind=s.kind and mm.id=s.id
             where s.state='active' and s.text is not null and length(trim(s.text))>0 and s.known_at<=?1
               and (mm.status is null or mm.status='active')
               and ((s.scope='group' and s.room in (select value from json_each(?2)))
                    or (s.scope in ('private','original_private') and s.person=?3))
               and not exists(select 1 from memory_times t where t.instance=s.instance and t.kind=s.kind and t.id=s.id and (t.valid_from>?1 or t.valid_until<=?1))
               and not exists(select 1 from memory_truncated_domains td join memory_delete_watermarks w on w.domain=td.domain
                   where td.instance=s.instance and td.kind=s.kind and td.id=s.id and td.rev=s.rev and w.watermark>td.delete_watermark)
               and not exists(select 1 from memory_supports d
                   left join memory_sources leaf on leaf.instance=d.leaf_instance and leaf.kind=d.leaf_kind and leaf.id=d.leaf_id
                   left join memory_times lt on lt.instance=leaf.instance and lt.kind=leaf.kind and lt.id=leaf.id
                   where d.instance=s.instance and d.kind=s.kind and d.id=s.id and d.rev=s.rev and
                   (leaf.rev is null or leaf.rev<>d.leaf_rev or leaf.state<>'active' or leaf.known_at>?1 or lt.valid_from>?1 or lt.valid_until<=?1))
               and ((s.instance<>'local:dev' and s.instance not like 'onebot:%') or s.kind<>'message'
                    or (s.scope='private' and s.room<>?4 and exists(select 1 from event_readers er where er.message_id=s.id and er.actor=s.speaker))
                    or ((s.scope<>'private' or s.room=?4) and not exists(select actor from members where conversation=?4 and since<=?1 and (until is null or until>?1)
                        except select actor from event_readers where message_id=s.id)))
             order by coalesce(mm.last_accessed_at, s.known_at) desc, s.known_at desc, s.rowid desc
             limit ?5",
        ))?;
        let mut rows = db(v_stmt.query(params![now, rooms_json, person, audience, v_lim]))?;
        while let Some(r) = db(rows.next())? {
            let inst: String = db(r.get(0))?;
            let kind: String = db(r.get(1))?;
            let id: String = db(r.get(2))?;
            let rev_i64: i64 = db(r.get(3))?;
            let room: String = db(r.get(4))?;
            let scope_str: String = db(r.get(5))?;
            let owner: Option<String> = db(r.get(6))?;
            let known_at: i64 = db(r.get(7))?;
            let model: String = db(r.get(8))?;
            let dim: i64 = db(r.get(9))?;
            let vtext: Option<String> = db(r.get(10))?;
            let vblob: Option<Vec<u8>> = db(r.get(11))?;

            let Some(domain) = Scope::from_metadata(
                if scope_str == "original_private" {
                    "private"
                } else {
                    &scope_str
                },
                owner.as_deref(),
                Some(&room),
                scope_str == "original_private",
            ) else {
                continue;
            };
            if !domain.allows_rooms(person.is_some(), person, audience, rooms_vec) {
                continue;
            }
            let Ok(rev) = u64::try_from(rev_i64) else {
                continue;
            };
            if let Some((d, vec)) = read_vector_from_row(dim, vtext.as_deref(), vblob.as_deref()) {
                let is_private = scope_str == "private" || scope_str == "original_private";
                vector_pool.push(VectorPoolEntry {
                    source: SourceRef {
                        key: SourceKey {
                            instance: inst,
                            kind,
                            id,
                        },
                        rev,
                    },
                    is_private,
                    scope: scope_str,
                    known_at,
                    model,
                    dimension: d,
                    vector: vec,
                });
            }
        }
    }

    // Materialize authorized candidates from union_keys (Sources A + B + D) with full authorization verification.
    let mut pre_candidates: Vec<SearchCandidate> = Vec::with_capacity(union_keys.len());
    let mut pre_scopes: Vec<String> = Vec::with_capacity(union_keys.len());
    let mut candidate_facts: Vec<CandidateFact> = Vec::with_capacity(union_keys.len());
    let mut sources: Vec<SourceRef> = Vec::with_capacity(union_keys.len());
    let mut existing_relations: Vec<String> = Vec::new();

    let mut fact_rows: Vec<(bool, i64, CandidateFact)> = Vec::with_capacity(union_keys.len());

    for key in union_keys {
        let Some((sref, raw_text, room, scope_str, known_at, meta)) =
            is_source_authorized_in_tx(tx, &key, rooms_json, rooms_vec, audience, person, now)?
        else {
            continue;
        };
        let cached_vector = load_cached_vector_in_tx(tx, &sref)?;
        let (display_text, rels, room_label) =
            format_display_text_for_source_in_tx(tx, &sref, &raw_text, &scope_str, &room)?;
        for rs in rels {
            if !existing_relations.contains(&rs) {
                existing_relations.push(rs);
            }
        }
        let g_score = graph_scores.get(&key).copied().unwrap_or(0.0);
        let is_private = scope_str == "private" || scope_str == "original_private";
        sources.push(sref.clone());
        fact_rows.push((
            room == audience,
            known_at,
            CandidateFact {
                source: Some(sref.clone()),
                text: display_text.clone(),
                scope: scope_str.clone(),
                known_at,
                room_label: room_label.clone(),
            },
        ));
        pre_scopes.push(scope_str);
        pre_candidates.push(SearchCandidate {
            source: sref,
            text: display_text,
            known_at,
            is_private,
            cached_vector,
            last_accessed_at: meta.last_accessed_at,
            importance_bp: meta.importance_bp,
            ttl_days: meta.ttl_days,
            decay_type: meta.decay_type,
            pinned: meta.pinned,
            graph_score: g_score,
            room_label,
        });
    }
    fact_rows.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    candidate_facts.extend(fact_rows.into_iter().map(|(_, _, cf)| cf));

    let plan = RecallPrefilterPlan {
        query: base_query.to_owned(),
        expanded_query,
        is_private_reader: personal,
        top_k: cfg.hybrid_prefilter_k.clamp(4, 64),
        mmr_lambda: cfg.mmr_lambda,
        recency_reserve: cfg.recency_reserve,
        protect_importance_bp: cfg.protect_importance_bp,
        candidates: pre_candidates,
        candidate_scopes: pre_scopes,
        vector_pool,
        graph_hints,
        commitments,
    };

    Ok(FourSourceRecallResult {
        plan,
        candidate_facts,
        sources,
        existing_relations,
    })
}

fn working_memory_char_bigrams(text: &str) -> std::collections::BTreeSet<(char, char)> {
    let chars: Vec<char> = text
        .chars()
        .filter(|c| !c.is_whitespace() && !c.is_ascii_punctuation())
        .collect();
    let mut out = std::collections::BTreeSet::new();
    for pair in chars.windows(2) {
        if let [a, b] = pair {
            out.insert((*a, *b));
        }
    }
    out
}

fn is_near_duplicate_wm(existing_raw: &[String], candidate: &str) -> bool {
    let cand = candidate.trim();
    if cand.is_empty() {
        return true;
    }
    let cand_chars = cand.chars().count();
    let cand_bg = working_memory_char_bigrams(cand);
    for prev in existing_raw {
        let p = prev.trim();
        if p == cand {
            return true;
        }
        let min_len = cand_chars.min(p.chars().count());
        if min_len >= 8 && (p.contains(cand) || cand.contains(p)) {
            return true;
        }
        if !cand_bg.is_empty() {
            let prev_bg = working_memory_char_bigrams(p);
            if !prev_bg.is_empty() {
                let inter = cand_bg.intersection(&prev_bg).count();
                let union = cand_bg.len() + prev_bg.len() - inter;
                if union > 0 && (inter * 100) / union >= 65 {
                    return true;
                }
            }
        }
    }
    false
}

/// Deterministically load a bounded, strictly same-audience authorized structured working-memory
/// snapshot (recent active atoms + pending private follow-ups + latest room summary) shared across
/// `Deliberate`, `Express`, and `Review` (as well as proactive companion turns).
///
/// ACL invariant:
/// - In group conversations (`conv_kind == "group"`), ONLY `scope='group'` rows in `room == audience`
///   whose supporting leaves are visible to all current room members are returned (never private
///   memories or follow-ups).
/// - In private conversations (`conv_kind == "private"`), ONLY same-room rows authorized for
///   `bound_person` plus pending `follow_up` items for `conversation == audience` are returned.
pub(super) fn load_working_memory_in_tx(
    tx: &Transaction,
    audience: &str,
    conv_kind: &str,
    bound_person: Option<&str>,
    now: i64,
    tz_offset_ms: i64,
    max_items: usize,
) -> Result<Vec<silian_kernel::WorkingMemoryItem>, Error> {
    if max_items == 0 {
        return Ok(Vec::new());
    }
    const WORKING_MEMORY_WINDOW_MS: i64 = 14 * 86_400_000;
    const MAX_ATOM_ITEMS: usize = 5;
    const MAX_FOLLOWUP_ITEMS: usize = 2;
    const MAX_ITEM_CHARS: usize = 240;
    const MAX_SUMMARY_CHARS: usize = 260;

    let is_group = conv_kind == "group";
    let cutoff = now.saturating_sub(WORKING_MEMORY_WINDOW_MS);
    let mut items: Vec<silian_kernel::WorkingMemoryItem> = Vec::with_capacity(max_items);
    let mut seen_raw: Vec<String> = Vec::with_capacity(max_items);

    let format_entry = |known_at: i64, tag: &str, raw_text: &str, char_cap: usize| -> String {
        let clipped: String = raw_text.trim().chars().take(char_cap).collect();
        if let Some(time_tag) = silian_world::format_memory_time_tag(known_at, now, tz_offset_ms) {
            format!("[{time_tag}]{tag} {clipped}")
        } else {
            format!("{tag} {clipped}")
        }
    };

    // Bucket 1: Active recent structured atoms (`kind='atom'`) in the same audience.
    {
        let mut stmt = db(tx.prepare(
            "select s.instance, s.kind, s.id, s.rev, s.scope, s.text, s.known_at,
                    coalesce(mm.atom_type, 'unknown')
             from memory_sources s
             left join memory_meta mm
               on mm.instance=s.instance and mm.kind=s.kind and mm.id=s.id
             where s.kind='atom'
               and s.room=?1
               and s.state='active'
               and s.text is not null
               and length(trim(s.text))>0
               and s.known_at<=?2
               and (mm.status is null or mm.status='active')
               and (s.known_at>=?3 or coalesce(mm.pinned, 0)=1)
               and coalesce(mm.atom_type, 'unknown') in ('planned','episodic','factual','preference','relational')
               and (
                   (?4 = 1 and s.scope='group')
                   or (?4 = 0 and (
                       s.scope='group'
                       or (s.scope in ('private','original_private') and (?5 is null or s.person=?5))
                   ))
               )
               and not exists(
                   select 1 from memory_times t
                   where t.instance=s.instance and t.kind=s.kind and t.id=s.id
                     and (t.valid_from>?2 or t.valid_until<=?2)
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
                   left join memory_times lt
                     on lt.instance=leaf.instance and lt.kind=leaf.kind and lt.id=leaf.id
                   where d.instance=s.instance and d.kind=s.kind and d.id=s.id and d.rev=s.rev
                     and (
                         leaf.rev is null
                         or leaf.rev<>d.leaf_rev
                         or leaf.state<>'active'
                         or leaf.known_at>?2
                         or lt.valid_from>?2
                         or lt.valid_until<=?2
                         or (
                             (leaf.instance='local:dev' or leaf.instance like 'onebot:%')
                             and leaf.kind='message'
                             and exists(
                                 select actor from members
                                 where conversation=?1 and since<=?2 and (until is null or until>?2)
                                 except select actor from event_readers where message_id=leaf.id
                             )
                         )
                     )
               )
             order by
               case coalesce(mm.atom_type, 'unknown')
                 when 'planned' then 0
                 when 'episodic' then 1
                 else case when coalesce(mm.pinned, 0)=1 then 2 else 3 end
               end asc,
               s.known_at desc,
               coalesce(mm.importance_bp, 5000) desc,
               s.rowid desc
             limit 16",
        ))?;
        type AtomRow = (String, String, String, i64, String, String, i64, String);
        let rows: Vec<AtomRow> = db(db(stmt.query_map(
            params![audience, now, cutoff, i64::from(is_group), bound_person],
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
        let atom_limit = MAX_ATOM_ITEMS.min(max_items);
        let mut added_atoms = 0usize;
        for (inst, kind, id, rev, scope, text, known_at, atom_type) in rows {
            if added_atoms >= atom_limit || items.len() >= max_items {
                break;
            }
            if is_near_duplicate_wm(&seen_raw, &text) {
                continue;
            }
            let tag = match atom_type.as_str() {
                "planned" => "[日程]",
                "episodic" => "[近况]",
                "preference" => "[偏好]",
                "relational" => "[关系]",
                _ => "[事实]",
            };
            let rendered = format_entry(known_at, tag, &text, MAX_ITEM_CHARS);
            seen_raw.push(text);
            items.push(silian_kernel::WorkingMemoryItem {
                source: Some(SourceRef {
                    key: SourceKey {
                        instance: inst,
                        kind,
                        id,
                    },
                    rev: rev.max(1) as u64,
                }),
                text: rendered,
                is_private: scope == "private" || scope == "original_private" || !is_group,
            });
            added_atoms += 1;
        }
    }

    // Bucket 2: Pending follow-ups from `proactive_candidates` (strictly private conversations ONLY).
    if !is_group && items.len() < max_items {
        let mut stmt = db(tx.prepare(
            "select topic, context_fact, created_at_ms
             from proactive_candidates
             where conversation=?1
               and trigger_kind='follow_up'
               and state='pending'
               and expires_at_ms>?2
               and created_at_ms<=?2
             order by due_at_ms asc, created_at_ms desc
             limit 6",
        ))?;
        let rows: Vec<(String, String, i64)> = db(db(stmt
            .query_map(params![audience, now], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?))
            }))?
        .collect())?;
        let mut added_fu = 0usize;
        for (topic, context_fact, created_at_ms) in rows {
            if added_fu >= MAX_FOLLOWUP_ITEMS || items.len() >= max_items {
                break;
            }
            let combined = if topic.trim().is_empty() || context_fact.contains(topic.trim()) {
                context_fact.trim().to_owned()
            } else {
                format!("{}：{}", topic.trim(), context_fact.trim())
            };
            if is_near_duplicate_wm(&seen_raw, &combined) {
                continue;
            }
            let rendered = format_entry(created_at_ms, "[跟进]", &combined, MAX_ITEM_CHARS);
            seen_raw.push(combined);
            items.push(silian_kernel::WorkingMemoryItem {
                source: None,
                text: rendered,
                is_private: true,
            });
            added_fu += 1;
        }
    }

    // Bucket 3: Latest active same-room summary (`kind='summary'`, within 14 days, max 1 item).
    if items.len() < max_items {
        let mut stmt = db(tx.prepare(
            "select s.instance, s.kind, s.id, s.rev, s.scope, s.text, s.known_at
             from memory_sources s
             left join memory_meta mm
               on mm.instance=s.instance and mm.kind=s.kind and mm.id=s.id
             where s.kind='summary'
               and s.room=?1
               and s.state='active'
               and s.text is not null
               and length(trim(s.text))>0
               and s.known_at<=?2
               and s.known_at>=?3
               and (mm.status is null or mm.status='active')
               and (
                   (?4 = 1 and s.scope='group')
                   or (?4 = 0 and (
                       s.scope='group'
                       or (s.scope in ('private','original_private') and (?5 is null or s.person=?5))
                   ))
               )
               and not exists(
                   select 1 from memory_times t
                   where t.instance=s.instance and t.kind=s.kind and t.id=s.id
                     and (t.valid_from>?2 or t.valid_until<=?2)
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
                   left join memory_times lt
                     on lt.instance=leaf.instance and lt.kind=leaf.kind and lt.id=leaf.id
                   where d.instance=s.instance and d.kind=s.kind and d.id=s.id and d.rev=s.rev
                     and (
                         leaf.rev is null
                         or leaf.rev<>d.leaf_rev
                         or leaf.state<>'active'
                         or leaf.known_at>?2
                         or lt.valid_from>?2
                         or lt.valid_until<=?2
                         or (
                             (leaf.instance='local:dev' or leaf.instance like 'onebot:%')
                             and leaf.kind='message'
                             and exists(
                                 select actor from members
                                 where conversation=?1 and since<=?2 and (until is null or until>?2)
                                 except select actor from event_readers where message_id=leaf.id
                             )
                         )
                     )
               )
             order by s.known_at desc, s.rowid desc
             limit 1",
        ))?;
        type SumRow = (String, String, String, i64, String, String, i64);
        let sum_opt: Option<SumRow> = db(stmt
            .query_row(
                params![audience, now, cutoff, i64::from(is_group), bound_person],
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
            .optional())?;
        if let Some((inst, kind, id, rev, scope, text, known_at)) = sum_opt
            && !is_near_duplicate_wm(&seen_raw, &text)
        {
            let rendered = format_entry(known_at, "[摘要]", &text, MAX_SUMMARY_CHARS);
            items.push(silian_kernel::WorkingMemoryItem {
                source: Some(SourceRef {
                    key: SourceKey {
                        instance: inst,
                        kind,
                        id,
                    },
                    rev: rev.max(1) as u64,
                }),
                text: rendered,
                is_private: scope == "private" || scope == "original_private" || !is_group,
            });
        }
    }

    Ok(items)
}

/// Lazily load authorized candidate texts & metadata for vector-pool winners outside the write lock.
pub(super) fn load_recall_sources_for_turn(
    store: &Store,
    v: &TurnView,
    refs: &[SourceRef],
    now: i64,
) -> Result<Vec<(SearchCandidate, String)>, Error> {
    if refs.is_empty() {
        return Ok(Vec::new());
    }
    let rooms_json = serde_json::to_string(&v.recall_rooms).map_err(|_| Error::Invalid)?;
    let mut conn = store.db.lock().map_err(|_| Error::Unavailable)?;
    let tx = db(conn.transaction())?;
    let mut out = Vec::with_capacity(refs.len());
    for sref in refs {
        let Some((cur_ref, raw_text, room, scope_str, known_at, meta)) =
            is_source_authorized_in_tx(
                &tx,
                &sref.key,
                &rooms_json,
                &v.recall_rooms,
                &v.audience,
                v.bound_person.as_deref(),
                now,
            )?
        else {
            continue;
        };
        if cur_ref.rev != sref.rev {
            continue;
        }
        let cached_vector = load_cached_vector_in_tx(&tx, &cur_ref)?;
        let (display_text, _, room_label) =
            format_display_text_for_source_in_tx(&tx, &cur_ref, &raw_text, &scope_str, &room)?;
        let is_private = scope_str == "private" || scope_str == "original_private";
        out.push((
            SearchCandidate {
                source: cur_ref,
                text: display_text,
                known_at,
                is_private,
                cached_vector,
                last_accessed_at: meta.last_accessed_at,
                importance_bp: meta.importance_bp,
                ttl_days: meta.ttl_days,
                decay_type: meta.decay_type,
                pinned: meta.pinned,
                graph_score: 0.0,
                room_label,
            },
            scope_str,
        ));
    }
    Ok(out)
}

/// Execute a bounded read-only follow-up recall sub-query strictly inside the turn's authorized domain.
pub(super) fn execute_recall_subquery_for_turn(
    store: &Store,
    v: &TurnView,
    sub: &RecallSubQuery,
    offered: &[CandidateFact],
    now: i64,
) -> Result<Vec<CandidateFact>, Error> {
    let rooms_json = serde_json::to_string(&v.recall_rooms).map_err(|_| Error::Invalid)?;
    let mut conn = store.db.lock().map_err(|_| Error::Unavailable)?;
    let tx = db(conn.transaction())?;
    let person = v.bound_person.as_deref();

    match sub {
        RecallSubQuery::Search {
            query,
            speaker_only,
            after_ms,
            before_ms,
            group,
        } => {
            let group_filter = group.as_deref().map(str::trim).filter(|s| !s.is_empty());
            let (effective_rooms, effective_rooms_json, group_only) = if let Some(gf) = group_filter
            {
                let matched = super::group_metadata::resolve_matching_group_rooms_in_tx(
                    &tx,
                    &v.recall_rooms,
                    gf,
                )?;
                if matched.is_empty() {
                    return Ok(Vec::new());
                }
                let matched_json = serde_json::to_string(&matched).map_err(|_| Error::Invalid)?;
                (matched, matched_json, true)
            } else {
                (v.recall_rooms.clone(), rooms_json.clone(), false)
            };
            let turn_speaker: Option<String> = if *speaker_only {
                db(tx
                    .query_row(
                        "select actor from inbox where input_id=?1",
                        [&v.input],
                        |r| r.get(0),
                    )
                    .optional())?
            } else {
                None
            };
            let mut keys: Vec<SourceKey> = Vec::new();
            let mut seen = BTreeSet::new();
            let sql_person = if group_only { None } else { person };
            if let Some(fts_match) = build_fts_match_query(query) {
                let mut stmt = db(tx.prepare(
                    "select f.instance, f.kind, f.id
                     from memory_fts f
                     join memory_sources s on s.instance=f.instance and s.kind=f.kind and s.id=f.id
                     left join memory_meta mm on mm.instance=s.instance and mm.kind=s.kind and mm.id=s.id
                     where memory_fts match ?1
                       and s.state='active' and s.text is not null and s.known_at<=?2
                       and (mm.status is null or mm.status='active')
                       and (?3 is null or s.speaker=?3)
                       and (?4 is null or s.known_at>=?4)
                       and (?5 is null or s.known_at<=?5)
                       and ((s.scope='group' and s.room in (select value from json_each(?6)))
                            or (?7 is not null and s.scope in ('private','original_private') and s.person=?7))
                     order by bm25(memory_fts) asc, s.known_at desc
                     limit 16",
                ))?;
                if let Ok(rows) = stmt.query_map(
                    params![
                        fts_match,
                        now,
                        turn_speaker.as_deref(),
                        after_ms,
                        before_ms,
                        effective_rooms_json,
                        sql_person
                    ],
                    |r| {
                        Ok(SourceKey {
                            instance: r.get(0)?,
                            kind: r.get(1)?,
                            id: r.get(2)?,
                        })
                    },
                ) {
                    for k in rows.flatten() {
                        if seen.insert(k.clone()) {
                            keys.push(k);
                        }
                    }
                }
            }
            // Fallback substring search within authorized domain if FTS returned nothing.
            if keys.is_empty() {
                let like = format!("%{}%", query.trim());
                let mut stmt = db(tx.prepare(
                    "select s.instance, s.kind, s.id
                     from memory_sources s
                     left join memory_meta mm on mm.instance=s.instance and mm.kind=s.kind and mm.id=s.id
                     where s.state='active' and s.text is not null and s.known_at<=?1
                       and (mm.status is null or mm.status='active')
                       and s.text like ?2
                       and (?3 is null or s.speaker=?3)
                       and (?4 is null or s.known_at>=?4)
                       and (?5 is null or s.known_at<=?5)
                       and ((s.scope='group' and s.room in (select value from json_each(?6)))
                            or (?7 is not null and s.scope in ('private','original_private') and s.person=?7))
                     order by s.known_at desc limit 16",
                ))?;
                let found: Vec<SourceKey> = db(db(stmt.query_map(
                    params![
                        now,
                        like,
                        turn_speaker.as_deref(),
                        after_ms,
                        before_ms,
                        effective_rooms_json,
                        sql_person
                    ],
                    |r| {
                        Ok(SourceKey {
                            instance: r.get(0)?,
                            kind: r.get(1)?,
                            id: r.get(2)?,
                        })
                    },
                ))?
                .collect())?;
                for k in found {
                    if seen.insert(k.clone()) {
                        keys.push(k);
                    }
                }
            }
            let mut out = Vec::new();
            for k in keys {
                if out.len() >= 8 {
                    break;
                }
                if let Some((sref, raw_text, room, scope_str, known_at, _meta)) =
                    is_source_authorized_in_tx(
                        &tx,
                        &k,
                        &effective_rooms_json,
                        &effective_rooms,
                        &v.audience,
                        person,
                        now,
                    )?
                {
                    if group_only && (scope_str != "group" || !effective_rooms.contains(&room)) {
                        continue;
                    }
                    let (display_text, _, room_label) = format_display_text_for_source_in_tx(
                        &tx, &sref, &raw_text, &scope_str, &room,
                    )?;
                    out.push(CandidateFact {
                        source: Some(sref),
                        text: display_text,
                        scope: scope_str,
                        known_at,
                        room_label,
                    });
                }
            }
            Ok(out)
        }
        RecallSubQuery::ReadSource { id } => {
            // Only permit expanding an already-offered `eN` candidate from this turn!
            let idx_opt = id
                .strip_prefix('e')
                .and_then(|s| s.parse::<usize>().ok())
                .and_then(|n| n.checked_sub(1));
            let Some(cf) = idx_opt.and_then(|i| offered.get(i)) else {
                return Ok(Vec::new());
            };
            let Some(sref) = &cf.source else {
                return Ok(Vec::new());
            };
            let rev = i64::try_from(sref.rev).unwrap_or(0);
            // Expand leaf supports of a summary or atom, strictly verifying authorization of every leaf.
            let mut stmt = db(tx.prepare(
                "select leaf_instance, leaf_kind, leaf_id, leaf_rev from memory_supports
                 where instance=?1 and kind=?2 and id=?3 and rev=?4
                 order by leaf_instance, leaf_kind, leaf_id limit 8",
            ))?;
            let leaves: Vec<(SourceKey, i64)> = db(db(stmt.query_map(
                params![sref.key.instance, sref.key.kind, sref.key.id, rev],
                |r| {
                    Ok((
                        SourceKey {
                            instance: r.get(0)?,
                            kind: r.get(1)?,
                            id: r.get(2)?,
                        },
                        r.get(3)?,
                    ))
                },
            ))?
            .collect())?;
            drop(stmt);
            let mut out = Vec::new();
            for (lk, lrev) in leaves {
                if let Some((lref, raw_text, room, scope_str, known_at, _meta)) =
                    is_source_authorized_in_tx(
                        &tx,
                        &lk,
                        &rooms_json,
                        &v.recall_rooms,
                        &v.audience,
                        person,
                        now,
                    )?
                    && i64::try_from(lref.rev).ok() == Some(lrev)
                {
                    let room_label = resolve_fact_room_label_in_tx(&tx, &scope_str, &room)?;
                    out.push(CandidateFact {
                        source: Some(lref),
                        text: raw_text,
                        scope: scope_str,
                        known_at,
                        room_label,
                    });
                }
            }
            Ok(out)
        }
        RecallSubQuery::GraphNeighbors { entity } => {
            let canon = canonicalize_entity_name(entity);
            if canon.is_empty() {
                return Ok(Vec::new());
            }
            let mut stmt = db(tx.prepare(
                "select rm.instance, rm.kind, rm.id, rm.subject, rm.predicate, rm.object
                 from memory_relation_meta rm
                 join memory_graph_nodes sn on sn.node_key=rm.subject_node_key
                 join memory_graph_nodes onode on onode.node_key=rm.object_node_key
                 join memory_sources s on s.instance=rm.instance and s.kind=rm.kind and s.id=rm.id and s.rev=rm.rev
                 left join memory_meta mm on mm.instance=s.instance and mm.kind=s.kind and mm.id=s.id
                 where rm.status='active'
                   and (sn.canonical_value=?1 or onode.canonical_value=?1 or rm.subject=?2 or rm.object=?2)
                   and s.state='active' and s.text is not null and s.known_at<=?3
                   and (mm.status is null or mm.status='active')
                   and ((s.scope='group' and s.room in (select value from json_each(?4)))
                        or (s.scope in ('private','original_private') and s.person=?5))
                 order by s.known_at desc limit 16",
            ))?;
            let rows: Vec<(String, String, String, String, String, String)> = db(db(stmt
                .query_map(
                    params![canon, entity.trim(), now, rooms_json, person],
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
                ))?
            .collect())?;
            drop(stmt);
            let mut out = Vec::new();
            let mut seen = BTreeSet::new();
            for (inst, kind, id, subj, pred, obj) in rows {
                if out.len() >= 8 {
                    break;
                }
                let k = SourceKey {
                    instance: inst,
                    kind,
                    id,
                };
                if !seen.insert(k.clone()) {
                    continue;
                }
                if let Some((sref, raw_text, room, scope_str, known_at, _meta)) =
                    is_source_authorized_in_tx(
                        &tx,
                        &k,
                        &rooms_json,
                        &v.recall_rooms,
                        &v.audience,
                        person,
                        now,
                    )?
                {
                    let room_label = resolve_fact_room_label_in_tx(&tx, &scope_str, &room)?;
                    out.push(CandidateFact {
                        source: Some(sref),
                        text: format!("{raw_text}（关系：{subj} {pred} {obj}）"),
                        scope: scope_str,
                        known_at,
                        room_label,
                    });
                }
            }
            Ok(out)
        }
    }
}

/// Debounced access reinforcement for sources actually selected by `Role::Recall` in a committed turn.
pub(super) fn reinforce_recalled_sources_in_tx(
    tx: &Transaction,
    recalled: &[SourceRef],
    now: i64,
) -> Result<(), Error> {
    for src in recalled {
        let existing: Option<(String, i64, i64, Option<i64>, i64)> = db(tx
            .query_row(
                "select atom_type, importance_bp, reinforcement_count, last_reinforced_at, pinned
                 from memory_meta where instance=?1 and kind=?2 and id=?3",
                params![src.key.instance, src.key.kind, src.key.id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
            )
            .optional())?;
        if let Some((at_str, imp_i64, reinf_i64, last_reinf, _pinned)) = existing {
            let should_bump =
                last_reinf.is_none_or(|ts| now.saturating_sub(ts) >= REINFORCE_DEBOUNCE_MS);
            if should_bump {
                let next_reinf = reinf_i64.saturating_add(1).max(1) as u32;
                let imp = imp_i64.clamp(0, 10_000) as u16;
                let (next_ttl, next_decay) =
                    compute_ttl(AtomType::parse(&at_str), imp, next_reinf, None, now);
                db(tx.execute(
                    "update memory_meta
                     set reinforcement_count=?1,
                         ttl_days=?2,
                         decay_type=?3,
                         last_accessed_at=?4,
                         last_reinforced_at=?4
                     where instance=?5 and kind=?6 and id=?7",
                    params![
                        i64::from(next_reinf),
                        i64::from(next_ttl),
                        next_decay.as_str(),
                        now,
                        src.key.instance,
                        src.key.kind,
                        src.key.id
                    ],
                ))?;
            } else {
                db(tx.execute(
                    "update memory_meta set last_accessed_at=?1
                     where instance=?2 and kind=?3 and id=?4",
                    params![now, src.key.instance, src.key.kind, src.key.id],
                ))?;
            }
        } else {
            // Only create metadata row if source is currently active.
            let active: bool = db(tx.query_row(
                "select exists(select 1 from memory_sources where instance=?1 and kind=?2 and id=?3 and state='active')",
                params![src.key.instance, src.key.kind, src.key.id],
                |r| r.get(0),
            ))?;
            if active {
                let (ttl, decay) = compute_ttl(AtomType::Unknown, 5000, 1, None, now);
                db(tx.execute(
                    "insert or ignore into memory_meta(
                        instance,kind,id,atom_type,importance_bp,confidence_bp,decay_type,ttl_days,
                        status,reinforcement_count,last_accessed_at,last_reinforced_at,last_decayed_at,pinned
                     ) values(?1,?2,?3,'unknown',5000,7000,?4,?5,'active',1,?6,?6,?6,0)",
                    params![
                        src.key.instance,
                        src.key.kind,
                        src.key.id,
                        decay.as_str(),
                        i64::from(ttl),
                        now
                    ],
                ))?;
            }
        }
    }
    Ok(())
}

/// Persist approved `memorize` proposals atomically inside `DecisionStore::commit`, strictly scoped
/// to the current conversation domain and supported by the turn's adopted user message leaves.
pub(super) fn persist_memorize_proposals_in_tx(
    tx: &Transaction,
    v: &TurnView,
    proposals: &[MemorizeProposal],
    now: i64,
) -> Result<usize, Error> {
    if proposals.is_empty() {
        return Ok(0);
    }
    // Resolve adopted user message leaf sources for this turn.
    let mut stmt = db(tx.prepare(
        "select s.instance, s.kind, s.id, s.rev, s.scope, s.room, s.speaker, s.person
         from turn_inputs ti
         join inbox i on i.input_id=ti.input
         join events e on e.input_id=i.input_id and e.kind='user_message'
         join memory_sources s on s.instance=i.instance and s.kind='message' and s.id=e.message_id and s.state='active'
         where ti.turn=?1
         order by ti.position",
    ))?;
    type LeafRow = (
        String,
        String,
        String,
        i64,
        String,
        String,
        Option<String>,
        Option<String>,
    );
    let leaves: Vec<LeafRow> = db(db(stmt.query_map([&v.turn], |r| {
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
    }))?
    .collect())?;
    drop(stmt);
    if leaves.is_empty() {
        return Ok(0);
    }
    let speaker_id_for_actor = |actor: &str| -> String {
        if let Some(uid) = actor.rsplit_once(":user:").map(|(_, u)| u) {
            format!("user:{uid}")
        } else {
            format!("local:{actor}")
        }
    };
    let mut alias_to_msg_id: std::collections::BTreeMap<String, &str> =
        std::collections::BTreeMap::new();
    for (i, ev) in v.presented_evidence.iter().enumerate() {
        alias_to_msg_id.insert(format!("m{}", i + 1), ev.message_id.as_str());
    }
    let mut written = 0usize;
    for (idx, prop) in proposals.iter().take(3).enumerate() {
        let text = prop.text.trim();
        if text.is_empty() || prop.evidence_ids.is_empty() {
            continue;
        }
        let mut seen_leaf_ids: std::collections::BTreeSet<&str> = std::collections::BTreeSet::new();
        let mut cited_leaves: Vec<&LeafRow> = Vec::with_capacity(prop.evidence_ids.len());
        for raw_eid in &prop.evidence_ids {
            let eid = raw_eid.trim();
            if eid.is_empty() {
                continue;
            }
            let target_msg_id = alias_to_msg_id.get(eid).copied().unwrap_or(eid);
            if let Some(leaf) = leaves.iter().find(|l| l.2 == target_msg_id)
                && seen_leaf_ids.insert(leaf.2.as_str())
            {
                cited_leaves.push(leaf);
            }
        }
        let Some(first_cited) = cited_leaves.first().copied() else {
            continue;
        };
        let (inst, scope, room, speaker, person, support_leaves, allow_disclosure): (
            String,
            String,
            String,
            Option<String>,
            Option<String>,
            Vec<&LeafRow>,
            bool,
        ) = match prop.subject_speaker.as_deref() {
            Some("group") => (
                first_cited.0.clone(),
                "group".to_owned(),
                first_cited.5.clone(),
                Some(v.primary_actor.clone()).or_else(|| first_cited.6.clone()),
                None,
                cited_leaves,
                false,
            ),
            Some(sid) => {
                let chosen = cited_leaves
                    .iter()
                    .copied()
                    .find(|l| {
                        l.6.as_deref()
                            .is_some_and(|actor| speaker_id_for_actor(actor) == sid)
                    })
                    .unwrap_or(first_cited);
                (
                    chosen.0.clone(),
                    chosen.4.clone(),
                    chosen.5.clone(),
                    chosen.6.clone(),
                    chosen.7.clone(),
                    cited_leaves,
                    true,
                )
            }
            None => {
                let chosen = cited_leaves
                    .iter()
                    .copied()
                    .find(|l| l.6.as_deref() == Some(v.primary_actor.as_str()))
                    .unwrap_or(first_cited);
                (
                    chosen.0.clone(),
                    chosen.4.clone(),
                    chosen.5.clone(),
                    chosen.6.clone(),
                    chosen.7.clone(),
                    cited_leaves,
                    true,
                )
            }
        };
        let digest = silian_memory::sha256_hex(format!("{}:{idx}:{text}", v.turn).as_bytes());
        let atom_id = format!("mem:{}:{idx}", digest.get(..16).unwrap_or(&digest));
        let inserted = db(tx.execute(
            "insert or ignore into memory_sources(instance,kind,id,rev,scope,room,speaker,person,known_at,state,text)
             values(?1,'atom',?2,1,?3,?4,?5,?6,?7,'active',?8)",
            params![inst, atom_id, scope, room, speaker, person, now, text],
        ))?;
        if inserted == 0 {
            continue;
        }
        let (ttl_days, decay_type) = compute_ttl(
            prop.atom_type,
            prop.importance_bp,
            0,
            prop.valid_until_ms,
            now,
        );
        db(tx.execute(
            "insert or replace into memory_meta(
                instance,kind,id,atom_type,importance_bp,confidence_bp,decay_type,ttl_days,
                status,reinforcement_count,last_accessed_at,last_reinforced_at,last_decayed_at,pinned
             ) values(?1,'atom',?2,?3,?4,8500,?5,?6,'active',0,?7,null,?7,0)",
            params![
                inst,
                atom_id,
                prop.atom_type.as_str(),
                i64::from(prop.importance_bp.min(10_000)),
                decay_type.as_str(),
                i64::from(ttl_days),
                now
            ],
        ))?;
        if let Some(until_ms) = prop.valid_until_ms {
            db(tx.execute(
                "insert or replace into memory_times(instance,kind,id,occurred_at,valid_from,valid_until)
                 values(?1,'atom',?2,?3,null,?4)",
                params![inst, atom_id, now, until_ms],
            ))?;
        }
        for (li, lk, lid, lrev, _, _, _, _) in support_leaves {
            db(tx.execute(
                "insert or ignore into memory_supports values(?1,'atom',?2,1,?3,?4,?5,?6)",
                params![inst, atom_id, li, lk, lid, lrev],
            ))?;
        }
        sync_memory_fts_in_tx(tx, &inst, "atom", &atom_id, text)?;
        if allow_disclosure {
            persist_atom_disclosure_in_tx(
                tx,
                &inst,
                &atom_id,
                &scope,
                &room,
                person.as_deref(),
                prop.disclosure_level,
                prop.profile_category,
                text,
                "deliberate",
                now,
            )?;
        }
        written += 1;
    }
    Ok(written)
}

#[allow(clippy::too_many_arguments)]
pub(super) fn persist_atom_disclosure_in_tx(
    tx: &Transaction,
    instance: &str,
    atom_id: &str,
    scope_str: &str,
    room: &str,
    person: Option<&str>,
    requested: Option<DisclosureLevel>,
    category: Option<ProfileCategory>,
    text: &str,
    classified_by: &str,
    now: i64,
) -> Result<(), Error> {
    let Some(person_id) = person.filter(|p| !p.trim().is_empty()) else {
        return Ok(());
    };
    let domain = Scope::from_metadata(
        if scope_str == "original_private" {
            "private"
        } else {
            scope_str
        },
        Some(person_id),
        Some(room),
        scope_str == "original_private",
    );
    let final_level = match domain {
        Some(dom) => {
            silian_policy::effective_disclosure_level(&dom, "atom", requested, text, false)
        }
        None => DisclosureLevel::PrivateStrict,
    };
    if requested == Some(DisclosureLevel::ShareableProfile)
        && final_level != DisclosureLevel::ShareableProfile
    {
        tracing::warn!(
            source_id = atom_id,
            person_id,
            classified_by,
            reason = "sensitive_or_scope_downgrade",
            "downgraded proposed shareable_profile atom to private_strict"
        );
    }
    let cat = category.unwrap_or_default();
    db(tx.execute(
        "insert or replace into memory_disclosure(
            instance,kind,id,person_id,disclosure_level,category,classified_by,updated_at
         ) values(?1,'atom',?2,?3,?4,?5,?6,?7)",
        params![
            instance,
            atom_id,
            person_id,
            final_level.as_str(),
            cat.as_str(),
            classified_by,
            now
        ],
    ))?;
    Ok(())
}

/// Re-evaluate an existing `memory_disclosure` row after text correction:
/// if the new text triggers the deterministic sensitive-content blocker, immediately downgrade to `private_strict`.
pub(super) fn downgrade_disclosure_if_sensitive_in_tx(
    tx: &Transaction,
    instance: &str,
    kind: &str,
    id: &str,
    new_text: &str,
    now: i64,
) -> Result<(), Error> {
    if silian_policy::is_sensitive_for_group_share(new_text) {
        db(tx.execute(
            "update memory_disclosure
             set disclosure_level='private_strict', updated_at=?4
             where instance=?1 and kind=?2 and id=?3 and disclosure_level='shareable_profile'",
            params![instance, kind, id, now],
        ))?;
    }
    Ok(())
}

/// Write summary metadata, FTS row, and extracted `kind='atom'` rows sharing the summary's leaf lineage.
#[allow(clippy::too_many_arguments)]
pub(super) fn persist_summary_meta_and_atoms_in_tx(
    tx: &Transaction,
    instance: &str,
    audience_kind: &str,
    room: &str,
    speaker: Option<&str>,
    person: Option<&str>,
    summary_id: &str,
    summary_text: &str,
    leaves: &[SourceRef],
    key_facts: &[ExtractedAtom],
    topics: &[String],
    now: i64,
) -> Result<usize, Error> {
    let topics_json = serde_json::to_string(topics).unwrap_or_else(|_| "[]".into());
    let (sum_ttl, sum_decay) = compute_ttl(AtomType::Summary, 6000, 0, None, now);
    db(tx.execute(
        "insert or replace into memory_meta(
            instance,kind,id,atom_type,importance_bp,confidence_bp,decay_type,ttl_days,
            status,reinforcement_count,last_accessed_at,last_reinforced_at,last_decayed_at,pinned,topics_json
         ) values(?1,'summary',?2,'summary',6000,8000,?3,?4,'active',0,?5,null,?5,0,?6)",
        params![
            instance,
            summary_id,
            sum_decay.as_str(),
            i64::from(sum_ttl),
            now,
            topics_json
        ],
    ))?;
    sync_memory_fts_in_tx(tx, instance, "summary", summary_id, summary_text)?;

    let mut atoms_written = 0usize;
    for (idx, atom) in key_facts.iter().take(8).enumerate() {
        let text = atom.text.trim();
        if text.is_empty() {
            continue;
        }
        let digest = silian_memory::sha256_hex(format!("{summary_id}:{idx}:{text}").as_bytes());
        let atom_id = format!("atom:{}:{idx}", digest.get(..16).unwrap_or(&digest));
        let inserted = db(tx.execute(
            "insert or ignore into memory_sources(instance,kind,id,rev,scope,room,speaker,person,known_at,state,text)
             values(?1,'atom',?2,1,?3,?4,?5,?6,?7,'active',?8)",
            params![
                instance,
                atom_id,
                audience_kind,
                room,
                speaker,
                person,
                now,
                text
            ],
        ))?;
        if inserted == 0 {
            continue;
        }
        let (ttl_days, decay_type) = compute_ttl(
            atom.atom_type,
            atom.importance_bp,
            0,
            atom.valid_until_ms,
            now,
        );
        let entities_json = serde_json::to_string(&atom.entities).unwrap_or_else(|_| "[]".into());
        db(tx.execute(
            "insert or replace into memory_meta(
                instance,kind,id,atom_type,importance_bp,confidence_bp,decay_type,ttl_days,
                status,reinforcement_count,last_accessed_at,last_reinforced_at,last_decayed_at,pinned,
                parent_instance,parent_kind,parent_id,entities_json,topics_json
             ) values(?1,'atom',?2,?3,?4,8000,?5,?6,'active',0,?7,null,?7,0,?1,'summary',?8,?9,?10)",
            params![
                instance,
                atom_id,
                atom.atom_type.as_str(),
                i64::from(atom.importance_bp.min(10_000)),
                decay_type.as_str(),
                i64::from(ttl_days),
                now,
                summary_id,
                entities_json,
                topics_json
            ],
        ))?;
        if let Some(until_ms) = atom.valid_until_ms {
            db(tx.execute(
                "insert or replace into memory_times(instance,kind,id,occurred_at,valid_from,valid_until)
                 values(?1,'atom',?2,?3,null,?4)",
                params![instance, atom_id, now, until_ms],
            ))?;
        }
        for leaf in leaves {
            let lrev = i64::try_from(leaf.rev).map_err(|_| Error::Invalid)?;
            db(tx.execute(
                "insert or ignore into memory_supports values(?1,'atom',?2,1,?3,?4,?5,?6)",
                params![
                    instance,
                    atom_id,
                    leaf.key.instance,
                    leaf.key.kind,
                    leaf.key.id,
                    lrev
                ],
            ))?;
        }
        sync_memory_fts_in_tx(tx, instance, "atom", &atom_id, text)?;
        persist_atom_disclosure_in_tx(
            tx,
            instance,
            &atom_id,
            audience_kind,
            room,
            person,
            atom.disclosure_level,
            atom.profile_category,
            text,
            "summarize",
            now,
        )?;
        atoms_written += 1;
    }
    Ok(atoms_written)
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DecayMaintenanceStats {
    pub expired: usize,
    pub decayed: usize,
    pub archived: usize,
}

#[derive(Clone, Debug)]
pub struct ConsolidationCandidate {
    pub instance: String,
    pub scope: String,
    pub room: String,
    pub person: Option<String>,
    pub member_refs: Vec<SourceRef>,
    pub member_texts: Vec<String>,
    pub member_known_at_ms: Vec<i64>,
    pub expanded_leaves: Vec<SourceRef>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ReindexStepResult {
    pub batch_scanned: usize,
    pub indexed: usize,
    pub completed: bool,
    pub pruned_old_fingerprint: usize,
}

fn local_day_index(ts_ms: i64, tz_offset_ms: i64) -> i64 {
    ts_ms.saturating_add(tz_offset_ms).div_euclid(MS_PER_DAY)
}

impl Store {
    /// Return the persisted world timezone offset in milliseconds (defaulting to Asia/Shanghai).
    pub fn world_tz_offset_ms(&self) -> i64 {
        let Ok(c) = self.db.lock() else {
            return silian_world::SHANGHAI_OFFSET_MS;
        };
        c.query_row("select tz_offset_ms from world_head where id=1", [], |r| {
            r.get(0)
        })
        .optional()
        .ok()
        .flatten()
        .unwrap_or(silian_world::SHANGHAI_OFFSET_MS)
    }

    /// Synchronously rebuild all derived FTS5 indices (`memory_fts`, `memory_graph_fts`) and missing
    /// graph node/meta entries from authoritative tables (zero network I/O).
    pub fn rebuild_fts_all(&self, now: i64) -> Result<(usize, usize), Error> {
        let res = self.write(|tx| {
            db(tx.execute("delete from memory_fts", []))?;
            db(tx.execute("delete from memory_graph_fts", []))?;

            let mut s_stmt = db(tx.prepare(
                "select s.instance, s.kind, s.id, s.text
                 from memory_sources s
                 left join memory_meta mm on mm.instance=s.instance and mm.kind=s.kind and mm.id=s.id
                 where s.state='active' and s.text is not null
                   and (mm.status is null or mm.status='active')
                   and not exists(
                       select 1 from memory_supports d
                       left join memory_sources leaf
                         on leaf.instance=d.leaf_instance and leaf.kind=d.leaf_kind and leaf.id=d.leaf_id
                       where d.instance=s.instance and d.kind=s.kind and d.id=s.id and d.rev=s.rev
                         and (leaf.rev is null or leaf.rev<>d.leaf_rev or leaf.state<>'active')
                   )",
            ))?;
            let active_rows: Vec<(String, String, String, String)> =
                db(db(s_stmt.query_map([], |r| {
                    Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
                }))?
                .collect())?;
            drop(s_stmt);
            let mut fts_count = 0usize;
            for (inst, kind, id, text) in &active_rows {
                sync_memory_fts_in_tx(tx, inst, kind, id, text)?;
                fts_count += 1;
            }

            let mut r_stmt = db(tx.prepare(
                "select r.instance, r.kind, r.id, r.rev, r.subject, r.predicate, r.object
                 from memory_relations r
                 join memory_sources s
                   on s.instance=r.instance and s.kind=r.kind and s.id=r.id and s.rev=r.rev and s.state='active'
                 left join memory_meta mm on mm.instance=s.instance and mm.kind=s.kind and mm.id=s.id
                 where mm.status is null or mm.status='active'",
            ))?;
            let rel_rows: Vec<(String, String, String, i64, String, String, String)> =
                db(db(r_stmt.query_map([], |r| {
                    Ok((
                        r.get(0)?,
                        r.get(1)?,
                        r.get(2)?,
                        r.get(3)?,
                        r.get(4)?,
                        r.get(5)?,
                        r.get(6)?,
                    ))
                }))?
                .collect())?;
            drop(r_stmt);
            let mut g_count = 0usize;
            for (inst, kind, id, rev, subj, pred, obj) in &rel_rows {
                upsert_relation_graph_in_tx(tx, inst, kind, id, *rev, subj, pred, obj, now)?;
                g_count += 1;
            }
            // Also index standalone active migrated graph relations (`memory_relation_meta`)
            // that are not tied to a `memory_sources` row.
            let mut standalone_stmt = db(tx.prepare(
                "select rm.instance, rm.kind, rm.id, rm.rev, rm.subject, rm.predicate, rm.object
                 from memory_relation_meta rm
                 where rm.status='active'
                   and not exists(
                       select 1 from memory_graph_fts gf
                       where gf.instance=rm.instance and gf.kind=rm.kind and gf.id=rm.id
                         and gf.rev=rm.rev and gf.subject=rm.subject
                         and gf.predicate=rm.predicate and gf.object=rm.object
                   )",
            ))?;
            let standalone_rows: Vec<(String, String, String, i64, String, String, String)> =
                db(db(standalone_stmt.query_map([], |r| {
                    Ok((
                        r.get(0)?,
                        r.get(1)?,
                        r.get(2)?,
                        r.get(3)?,
                        r.get(4)?,
                        r.get(5)?,
                        r.get(6)?,
                    ))
                }))?
                .collect())?;
            drop(standalone_stmt);
            for (inst, kind, id, rev, subj, pred, obj) in &standalone_rows {
                let tokens = tokenize_for_fts(&format!("{subj} {pred} {obj}"));
                if !tokens.is_empty() {
                    db(tx.execute(
                        "insert into memory_graph_fts(tokens,instance,kind,id,rev,subject,predicate,object)
                         values(?1,?2,?3,?4,?5,?6,?7,?8)",
                        params![tokens, inst, kind, id, rev, subj, pred, obj],
                    ))?;
                }
                g_count += 1;
            }
            let _ = prune_orphan_graph_nodes_in_tx(tx)?;

            db(tx.execute(
                "insert or replace into memory_index_state(
                    index_name,model_fingerprint,dimension,cursor_rowid,state,processed_count,total_count,last_error,updated_at
                 ) values('fts','fts5:unicode61',0,0,'completed',?1,?1,null,?2)",
                params![fts_count as i64, now],
            ))?;
            db(tx.execute(
                "insert or replace into memory_index_state(
                    index_name,model_fingerprint,dimension,cursor_rowid,state,processed_count,total_count,last_error,updated_at
                 ) values('graph_fts','fts5:unicode61',0,0,'completed',?1,?1,null,?2)",
                params![g_count as i64, now],
            ))?;
            let _ = crate::knowledge::rebuild_kb_fts_in_tx(tx)?;
            Ok((fts_count, g_count))
        })?;
        self.invalidate_cache();
        Ok(res)
    }

    /// Non-blocking incremental FTS consistency repair step (at most `batch_limit` rows per call, 0 network I/O).
    ///
    /// Uses O(N) in-memory `HashSet` diffs against the FTS5 virtual tables (whose key columns are
    /// `UNINDEXED` and would otherwise force an O(N^2) correlated virtual-table scan in SQLite),
    /// skips un-tokenizable rows whose `tokenize_for_fts` is empty (preventing infinite phantom
    /// repairs on punctuation/emoji-only messages), and only opens a write transaction when at
    /// least one missing index entry is actually found.
    pub fn repair_fts_batch(&self, batch_limit: usize, now: i64) -> Result<(usize, usize), Error> {
        let lim = batch_limit.clamp(1, 256);
        let (missing_docs, missing_rels) = {
            let g = self.db.lock().map_err(|_| Error::Unavailable)?;

            let mut existing_fts: std::collections::HashSet<(String, String, String)> =
                std::collections::HashSet::new();
            {
                let mut f_stmt = db(g.prepare("select instance, kind, id from memory_fts"))?;
                let rows = db(f_stmt.query_map([], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                    ))
                }))?;
                for row in rows {
                    existing_fts.insert(db(row)?);
                }
            }

            let mut missing_docs: Vec<(String, String, String, String)> = Vec::new();
            {
                let mut s_stmt = db(g.prepare(
                    "select s.instance, s.kind, s.id, s.text
                     from memory_sources s
                     left join memory_meta mm on mm.instance=s.instance and mm.kind=s.kind and mm.id=s.id
                     where s.state='active' and s.text is not null and length(trim(s.text))>0
                       and (mm.status is null or mm.status='active')
                       and not exists(
                           select 1 from memory_supports d
                           left join memory_sources leaf
                             on leaf.instance=d.leaf_instance and leaf.kind=d.leaf_kind and leaf.id=d.leaf_id
                           where d.instance=s.instance and d.kind=s.kind and d.id=s.id and d.rev=s.rev
                             and (leaf.rev is null or leaf.rev<>d.leaf_rev or leaf.state<>'active')
                       )
                     order by s.rowid asc",
                ))?;
                let rows = db(s_stmt.query_map([], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, String>(3)?,
                    ))
                }))?;
                for row in rows {
                    let (inst, kind, id, text) = db(row)?;
                    if existing_fts.contains(&(inst.clone(), kind.clone(), id.clone())) {
                        continue;
                    }
                    if tokenize_for_fts(&text).is_empty() {
                        continue;
                    }
                    missing_docs.push((inst, kind, id, text));
                    if missing_docs.len() >= lim {
                        break;
                    }
                }
            }

            type GraphFtsKey = (String, String, String, i64, String, String, String);
            let mut existing_graph_fts: std::collections::HashSet<GraphFtsKey> =
                std::collections::HashSet::new();
            {
                let mut g_stmt = db(g.prepare(
                    "select instance, kind, id, cast(rev as integer), subject, predicate, object
                     from memory_graph_fts",
                ))?;
                let rows = db(g_stmt.query_map([], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, i64>(3)?,
                        r.get::<_, String>(4)?,
                        r.get::<_, String>(5)?,
                        r.get::<_, String>(6)?,
                    ))
                }))?;
                for row in rows {
                    existing_graph_fts.insert(db(row)?);
                }
            }

            let mut missing_rels: Vec<GraphFtsKey> = Vec::new();
            {
                let mut r_stmt = db(g.prepare(
                    "select r.instance, r.kind, r.id, r.rev, r.subject, r.predicate, r.object
                     from memory_relations r
                     join memory_sources s
                       on s.instance=r.instance and s.kind=r.kind and s.id=r.id and s.rev=r.rev and s.state='active'
                     left join memory_meta mm on mm.instance=s.instance and mm.kind=s.kind and mm.id=s.id
                     where (mm.status is null or mm.status='active')
                     order by r.rowid asc",
                ))?;
                let rows = db(r_stmt.query_map([], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, i64>(3)?,
                        r.get::<_, String>(4)?,
                        r.get::<_, String>(5)?,
                        r.get::<_, String>(6)?,
                    ))
                }))?;
                for row in rows {
                    let key = db(row)?;
                    if existing_graph_fts.contains(&key) {
                        continue;
                    }
                    if tokenize_for_fts(&format!("{} {} {}", key.4, key.5, key.6)).is_empty() {
                        continue;
                    }
                    missing_rels.push(key);
                    if missing_rels.len() >= lim {
                        break;
                    }
                }
            }

            (missing_docs, missing_rels)
        };

        if missing_docs.is_empty() && missing_rels.is_empty() {
            return Ok((0, 0));
        }

        self.write(|tx| {
            let mut docs_fixed = 0usize;
            for (inst, kind, id, text) in &missing_docs {
                sync_memory_fts_in_tx(tx, inst, kind, id, text)?;
                docs_fixed += 1;
            }
            let mut rels_fixed = 0usize;
            for (inst, kind, id, rev, subj, pred, obj) in &missing_rels {
                upsert_relation_graph_in_tx(tx, inst, kind, id, *rev, subj, pred, obj, now)?;
                rels_fixed += 1;
            }
            if docs_fixed > 0 || rels_fixed > 0 {
                let total_fts: i64 =
                    db(tx.query_row("select count(*) from memory_fts", [], |r| r.get(0)))?;
                let total_g: i64 =
                    db(tx.query_row("select count(*) from memory_graph_fts", [], |r| r.get(0)))?;
                db(tx.execute(
                    "insert or replace into memory_index_state(
                        index_name,model_fingerprint,dimension,cursor_rowid,state,processed_count,total_count,last_error,updated_at
                     ) values('fts','fts5:unicode61',0,0,'completed',?1,?1,null,?2)",
                    params![total_fts, now],
                ))?;
                db(tx.execute(
                    "insert or replace into memory_index_state(
                        index_name,model_fingerprint,dimension,cursor_rowid,state,processed_count,total_count,last_error,updated_at
                     ) values('graph_fts','fts5:unicode61',0,0,'completed',?1,?1,null,?2)",
                    params![total_g, now],
                ))?;
            }
            Ok((docs_fixed, rels_fixed))
        })
    }

    /// Execute one resumable batched vector indexing step (lock-free network embedder call).
    /// Automatically detects embedding fingerprint/dimension switches, tracks `cursor_rowid`,
    /// preserves progress on errors, and prunes stale-fingerprint vectors upon completion.
    pub fn reindex_memory_step(
        &self,
        embedder: &dyn Embedder,
        batch_size: usize,
        reset: bool,
        now: i64,
    ) -> Result<ReindexStepResult, Error> {
        let bs = batch_size.clamp(1, 32);
        let fp = embedder.fingerprint();
        let dim = embedder.dimension();
        let allows_private = embedder.allows_private();

        // 1. Inspect / initialize cursor & detect fingerprint switch in a short transaction.
        let (cursor_rowid, batch): (i64, Vec<(i64, SourceRef, String)>) = self.write(|tx| {
            let total: i64 = db(tx.query_row(
                "select count(*) from memory_sources s
                 left join memory_meta mm on mm.instance=s.instance and mm.kind=s.kind and mm.id=s.id
                 where s.state='active' and s.text is not null and length(trim(s.text))>0
                   and (mm.status is null or mm.status='active')
                   and (?1 = 1 or s.scope not in ('private','original_private'))",
                [i64::from(allows_private)],
                |r| r.get(0),
            ))?;
            let existing: Option<(String, i64, i64, String, i64)> = db(tx
                .query_row(
                    "select model_fingerprint, dimension, cursor_rowid, state, processed_count
                     from memory_index_state where index_name='vector'",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
                )
                .optional())?;

            let cursor = match existing {
                Some((old_fp, old_dim, cur, state, proc_cnt))
                    if !reset && old_fp == fp && old_dim == dim as i64 =>
                {
                    // If previously completed, check if any new unindexed rows exist beyond or before cursor.
                    let next_cur = if state == "completed" { 0 } else { cur };
                    db(tx.execute(
                        "update memory_index_state
                         set state='running', total_count=?1, last_error=null, updated_at=?2, cursor_rowid=?3, processed_count=?4
                         where index_name='vector'",
                        params![
                            total,
                            now,
                            next_cur,
                            if state == "completed" { 0 } else { proc_cnt }
                        ],
                    ))?;
                    next_cur
                }
                _ => {
                    if reset {
                        db(tx.execute("delete from memory_vectors", []))?;
                    }
                    db(tx.execute(
                        "insert or replace into memory_index_state(
                            index_name,model_fingerprint,dimension,cursor_rowid,state,processed_count,total_count,last_error,updated_at
                         ) values('vector',?1,?2,0,'running',0,?3,null,?4)",
                        params![fp, dim as i64, total, now],
                    ))?;
                    0i64
                }
            };

            let mut stmt = db(tx.prepare(
                "select s.rowid, s.instance, s.kind, s.id, s.rev, s.text
                 from memory_sources s
                 left join memory_meta mm on mm.instance=s.instance and mm.kind=s.kind and mm.id=s.id
                 left join memory_vectors v
                   on v.instance=s.instance and v.kind=s.kind and v.id=s.id and v.rev=s.rev
                  and v.model=?1 and v.dimension=?2 and v.vec_blob is not null
                 where s.rowid > ?3
                   and s.state='active' and s.text is not null and length(trim(s.text))>0
                   and (mm.status is null or mm.status='active')
                   and (?4 = 1 or s.scope not in ('private','original_private'))
                   and v.id is null
                 order by s.rowid asc
                 limit ?5",
            ))?;
            let rows: Vec<(i64, SourceRef, String)> = db(db(stmt.query_map(
                params![fp, dim as i64, cursor, i64::from(allows_private), bs as i64],
                |r| {
                    let rev: i64 = r.get(4)?;
                    Ok((
                        r.get(0)?,
                        SourceRef {
                            key: SourceKey {
                                instance: r.get(1)?,
                                kind: r.get(2)?,
                                id: r.get(3)?,
                            },
                            rev: rev.max(1) as u64,
                        },
                        r.get(5)?,
                    ))
                },
            ))?
            .collect())?;
            Ok((cursor, rows))
        })?;

        if batch.is_empty() {
            let pruned = self.write(|tx| {
                let pruned = db(tx.execute(
                    "delete from memory_vectors where model<>?1 or dimension<>?2",
                    params![fp, dim as i64],
                ))?;
                let active_vec: i64 = db(tx.query_row(
                    "select count(*) from memory_vectors where model=?1 and dimension=?2",
                    params![fp, dim as i64],
                    |r| r.get(0),
                ))?;
                db(tx.execute(
                    "update memory_index_state
                     set state='completed', processed_count=?1, last_error=null, updated_at=?2
                     where index_name='vector'",
                    params![active_vec, now],
                ))?;
                Ok(pruned)
            })?;
            return Ok(ReindexStepResult {
                batch_scanned: 0,
                indexed: 0,
                completed: true,
                pruned_old_fingerprint: pruned,
            });
        }

        // 2. Execute batch embedding OUTSIDE the SQLite lock!
        let texts: Vec<&str> = batch.iter().map(|(_, _, t)| t.as_str()).collect();
        let encoded = match embedder.embed(&texts) {
            Ok(v) if v.len() == batch.len() => v,
            Ok(_) => {
                let _ = self.write(|tx| {
                    db(tx.execute(
                        "update memory_index_state set state='failed', last_error='mismatched_vector_count', updated_at=?1
                         where index_name='vector'",
                        [now],
                    ))?;
                    Ok(())
                });
                return Err(Error::Invalid);
            }
            Err(err) => {
                let err_msg = format!("{err:?}");
                let _ = self.write(|tx| {
                    db(tx.execute(
                        "update memory_index_state set state='failed', last_error=?1, updated_at=?2
                         where index_name='vector'",
                        params![err_msg, now],
                    ))?;
                    Ok(())
                });
                return Err(Error::Unavailable);
            }
        };

        // 3. Persist vectors & advance cursor_rowid atomically.
        let last_rowid = batch.last().map(|(rid, _, _)| *rid).unwrap_or(cursor_rowid);
        let batch_len = batch.len();
        let indexed = self.write(|tx| {
            let mut saved = 0usize;
            for ((_, sref, _), vec_opt) in batch.iter().zip(encoded) {
                if let Some(vec) = vec_opt
                    && vec.len() == dim
                    && vec.iter().all(|x| x.is_finite())
                {
                    let rev = i64::try_from(sref.rev).map_err(|_| Error::Invalid)?;
                    saved += write_vector_in_tx(
                        tx,
                        &sref.key.instance,
                        &sref.key.kind,
                        &sref.key.id,
                        rev,
                        fp,
                        dim,
                        &vec,
                    )?;
                }
            }
            db(tx.execute(
                "update memory_index_state
                 set cursor_rowid=?1,
                     processed_count=processed_count+?2,
                     state='running',
                     last_error=null,
                     updated_at=?3
                 where index_name='vector'",
                params![last_rowid, batch_len as i64, now],
            ))?;
            Ok(saved)
        })?;

        Ok(ReindexStepResult {
            batch_scanned: batch_len,
            indexed,
            completed: false,
            pruned_old_fingerprint: 0,
        })
    }

    /// Run resumable batched vector reindexing to completion (or stop cleanly at the failing batch
    /// with the checkpoint preserved in `memory_index_state` so the next call resumes without
    /// re-encoding already completed rows).
    pub fn reindex_memory_resumable(
        &self,
        embedder: &dyn Embedder,
        batch_size: usize,
        reset: bool,
        now: i64,
    ) -> Result<usize, Error> {
        let mut total_indexed = 0usize;
        let mut first = reset;
        loop {
            let step = self.reindex_memory_step(embedder, batch_size, first, now)?;
            first = false;
            total_indexed += step.indexed;
            if step.completed {
                break;
            }
        }
        Ok(total_indexed)
    }

    /// Run periodic lifecycle maintenance (expiration, daily importance decay, auto-archival; 0 network I/O).
    pub fn run_memory_decay_maintenance(&self, now: i64) -> Result<DecayMaintenanceStats, Error> {
        let cfg = self.memory_config();
        if !cfg.decay_enabled {
            return Ok(DecayMaintenanceStats::default());
        }
        let stats = self.write(|tx| {
            let mut stats = DecayMaintenanceStats::default();

            // 1. Expire sources whose `memory_times.valid_until <= now` (unless pinned).
            let mut exp_time_stmt = db(tx.prepare(
                "select s.instance, s.kind, s.id, s.known_at
                 from memory_sources s
                 join memory_times t on t.instance=s.instance and t.kind=s.kind and t.id=s.id
                 left join memory_meta mm on mm.instance=s.instance and mm.kind=s.kind and mm.id=s.id
                 where s.state='active' and t.valid_until is not null and t.valid_until<=?1
                   and coalesce(mm.status,'active')='active'
                   and coalesce(mm.pinned,0)=0",
            ))?;
            let time_expired: Vec<(String, String, String, i64)> = db(db(exp_time_stmt
                .query_map([now], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))))?
            .collect())?;
            drop(exp_time_stmt);
            for (inst, kind, id, known_at) in time_expired {
                db(tx.execute(
                    "insert into memory_meta(
                        instance,kind,id,status,last_accessed_at,last_decayed_at
                     ) values(?1,?2,?3,'expired',?4,?5)
                     on conflict(instance,kind,id) do update set status='expired', last_decayed_at=?5",
                    params![inst, kind, id, known_at, now],
                ))?;
                delete_memory_fts_in_tx(tx, &inst, &kind, &id)?;
                db(tx.execute(
                    "delete from memory_vectors where instance=?1 and kind=?2 and id=?3",
                    params![inst, kind, id],
                ))?;
                stats.expired += 1;
            }

            // 2. Evaluate active `memory_meta` rows for TTL step expiration, daily importance decay, and auto-archival.
            let mut meta_stmt = db(tx.prepare(
                "select mm.instance, mm.kind, mm.id, mm.atom_type, mm.importance_bp,
                        mm.decay_type, mm.ttl_days, mm.reinforcement_count,
                        mm.last_accessed_at, mm.last_decayed_at, mm.pinned, s.known_at
                 from memory_meta mm
                 join memory_sources s on s.instance=mm.instance and s.kind=mm.kind and s.id=mm.id
                 where s.state='active' and mm.status='active'",
            ))?;
            type MetaRow = (
                String,
                String,
                String,
                String,
                i64,
                String,
                i64,
                i64,
                i64,
                Option<i64>,
                i64,
                i64,
            );
            let meta_rows: Vec<MetaRow> = db(db(meta_stmt.query_map([], |r| {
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
                    r.get(11)?,
                ))
            }))?
            .collect())?;
            drop(meta_stmt);

            let archive_age_ms = i64::from(cfg.archive_min_age_days).saturating_mul(MS_PER_DAY);
            for (
                inst,
                kind,
                id,
                _at_str,
                imp_i64,
                decay_str,
                ttl_i64,
                reinf_i64,
                last_acc,
                last_dec,
                pinned_i64,
                known_at,
            ) in meta_rows
            {
                let pinned = pinned_i64 != 0;
                let imp = imp_i64.clamp(0, 10_000) as u16;
                let decay_type = DecayType::parse(&decay_str);
                let ttl_days = ttl_i64.max(1) as u32;
                let reinf = reinf_i64.max(0) as u32;
                let ref_acc = if last_acc > 0 { last_acc } else { known_at };
                let days_since_access =
                    now.saturating_sub(ref_acc).max(0) as f32 / MS_PER_DAY as f32;

                // Step-decay TTL expiry (e.g. Planned atoms past deadline).
                let d_score = compute_decay_score(
                    decay_type,
                    ttl_days,
                    days_since_access,
                    pinned,
                    imp,
                    cfg.protect_importance_bp,
                );
                if d_score <= 0.0 && !pinned && imp < cfg.protect_importance_bp {
                    db(tx.execute(
                        "update memory_meta set status='expired', last_decayed_at=?1
                         where instance=?2 and kind=?3 and id=?4",
                        params![now, inst, kind, id],
                    ))?;
                    delete_memory_fts_in_tx(tx, &inst, &kind, &id)?;
                    db(tx.execute(
                        "delete from memory_vectors where instance=?1 and kind=?2 and id=?3",
                        params![inst, kind, id],
                    ))?;
                    stats.expired += 1;
                    continue;
                }

                // Daily importance decay.
                let ref_dec = last_dec.unwrap_or(ref_acc);
                let mut cur_imp = imp;
                if now.saturating_sub(ref_dec) >= MS_PER_DAY {
                    let elapsed_days =
                        now.saturating_sub(ref_dec).max(0) as f32 / MS_PER_DAY as f32;
                    let next_imp = decay_importance_bp(
                        imp,
                        elapsed_days,
                        cfg.daily_decay_rate,
                        reinf,
                        pinned,
                        cfg.protect_importance_bp,
                    );
                    db(tx.execute(
                        "update memory_meta set importance_bp=?1, last_decayed_at=?2
                         where instance=?3 and kind=?4 and id=?5",
                        params![i64::from(next_imp), now, inst, kind, id],
                    ))?;
                    cur_imp = next_imp;
                    stats.decayed += 1;
                }

                // Auto-archive low-value old unpinned memories (never physical delete).
                if !pinned
                    && cur_imp < cfg.archive_importance_bp
                    && now.saturating_sub(known_at) >= archive_age_ms
                {
                    db(tx.execute(
                        "update memory_meta set status='archived', last_decayed_at=?1
                         where instance=?2 and kind=?3 and id=?4",
                        params![now, inst, kind, id],
                    ))?;
                    delete_memory_fts_in_tx(tx, &inst, &kind, &id)?;
                    db(tx.execute(
                        "delete from memory_vectors where instance=?1 and kind=?2 and id=?3",
                        params![inst, kind, id],
                    ))?;
                    stats.archived += 1;
                }
            }

            if stats.expired > 0 || stats.archived > 0 {
                db(tx.execute("update revisions set basis=basis+1 where id=1", []))?;
            }
            Ok(stats)
        })?;
        if stats.expired > 0 || stats.archived > 0 {
            self.invalidate_cache();
        }
        Ok(stats)
    }

    /// Day-boundary & idle-gap windowed candidate selection for background reflection & atom extraction.
    pub fn find_auto_summary_candidate_windowed(
        &self,
        min_rounds: usize,
        idle_gap_ms: i64,
        split_by_day: bool,
        allows_private: bool,
    ) -> Result<Option<(String, String, String, SummaryPlan)>, Error> {
        if min_rounds == 0 {
            return Ok(None);
        }
        let c = self.db.lock().map_err(|_| Error::Unavailable)?;
        let tz_offset_ms: i64 = db(c
            .query_row("select tz_offset_ms from world_head where id=1", [], |r| {
                r.get(0)
            })
            .optional())?
        .unwrap_or(silian_world::SHANGHAI_OFFSET_MS);

        // Scan rooms having at least 4 uncovered active messages, oldest first.
        let mut r_stmt = db(c.prepare(
            "select s.instance, s.room, c.kind
             from memory_sources s
             join conversations c on c.id=s.room
             left join memory_meta mm on mm.instance=s.instance and mm.kind=s.kind and mm.id=s.id
             where s.kind='message' and s.state='active' and s.text is not null
               and (mm.status is null or mm.status='active')
               and (?1 = 1 or c.kind <> 'private')
               and not exists(
                   select 1 from memory_leaves ml
                   join memory_sources ms on ms.kind='summary' and ms.id=ml.summary and ms.state='active'
                   where ml.instance=s.instance and ml.kind=s.kind and ml.id=s.id and ml.rev=s.rev
               )
             group by s.instance, s.room, c.kind
             having count(*) >= 4
             order by min(s.known_at) asc",
        ))?;
        let rooms: Vec<(String, String, String)> = db(db(r_stmt
            .query_map([i64::from(allows_private)], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?))
            }))?
        .collect())?;
        drop(r_stmt);

        for (inst, room, audience_kind) in rooms {
            let mut stmt = db(c.prepare(
                "select s.id, s.rev, s.text, coalesce(s.speaker, ''), e.seq, s.known_at
                 from memory_sources s
                 left join events e on e.message_id=s.id
                 left join memory_meta mm on mm.instance=s.instance and mm.kind=s.kind and mm.id=s.id
                 where s.instance=?1 and s.room=?2 and s.kind='message' and s.state='active' and s.text is not null
                   and (mm.status is null or mm.status='active')
                   and not exists(
                       select 1 from memory_leaves ml
                       join memory_sources ms on ms.kind='summary' and ms.id=ml.summary and ms.state='active'
                       where ml.instance=s.instance and ml.kind=s.kind and ml.id=s.id and ml.rev=s.rev
                   )
                 order by s.known_at asc, s.rowid asc
                 limit 128",
            ))?;
            type MsgRow = (String, i64, String, String, Option<i64>, i64);
            let rows: Vec<MsgRow> = db(db(stmt.query_map(params![inst, room], |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                ))
            }))?
            .collect())?;
            drop(stmt);
            if rows.is_empty() {
                continue;
            }

            // Partition into contiguous windows split by local day boundary or idle gap >= idle_gap_ms.
            let mut windows: Vec<Vec<MsgRow>> = Vec::new();
            let mut cur: Vec<MsgRow> = Vec::new();
            for row in rows {
                if let Some(prev) = cur.last() {
                    let day_split = split_by_day
                        && local_day_index(row.5, tz_offset_ms)
                            != local_day_index(prev.5, tz_offset_ms);
                    let gap_split = idle_gap_ms > 0 && row.5.saturating_sub(prev.5) >= idle_gap_ms;
                    if day_split || gap_split {
                        windows.push(std::mem::take(&mut cur));
                    }
                }
                cur.push(row);
            }
            if !cur.is_empty() {
                windows.push(cur);
            }

            let num_windows = windows.len();
            for (w_idx, mut win) in windows.into_iter().enumerate() {
                let is_closed_window = w_idx + 1 < num_windows;
                let eligible = if is_closed_window {
                    win.len() >= 4
                } else {
                    win.len() >= min_rounds
                };
                if !eligible {
                    continue;
                }
                if win.len() > 32 {
                    win.truncate(32);
                }
                let mut leaves = Vec::with_capacity(win.len());
                let mut texts = Vec::with_capacity(win.len());
                let mut source_times_ms = Vec::with_capacity(win.len());
                let mut first_seq: Option<i64> = None;
                let mut last_seq: Option<i64> = None;
                let mut speaker = String::new();
                for (id, rev, text, spk, seq_opt, known_at) in win {
                    if speaker.is_empty() && !spk.is_empty() {
                        speaker = spk.clone();
                    }
                    if let Some(seq) = seq_opt {
                        first_seq = Some(first_seq.map_or(seq, |c| c.min(seq)));
                        last_seq = Some(last_seq.map_or(seq, |c| c.max(seq)));
                    }
                    leaves.push(SourceRef {
                        key: SourceKey {
                            instance: inst.clone(),
                            kind: "message".into(),
                            id,
                        },
                        rev: rev.max(1) as u64,
                    });
                    let formatted_text = if !spk.is_empty() {
                        let priv_nick = (audience_kind == "private")
                            .then(|| self.lookup_private_nick(&spk))
                            .flatten();
                        let label = super::onebot::resolve_actor_display_label_in_tx(
                            &c,
                            (audience_kind == "group").then_some(room.as_str()),
                            &spk,
                            priv_nick.as_deref(),
                        )?;
                        format!("{label}: {text}")
                    } else {
                        text
                    };
                    texts.push(formatted_text);
                    source_times_ms.push(known_at);
                }
                leaves.sort();
                let key = silian_memory::sha256_hex(
                    &(serde_json::to_vec(&leaves).map_err(|_| Error::Invalid)?),
                );
                return Ok(Some((
                    inst,
                    audience_kind,
                    speaker,
                    SummaryPlan {
                        key,
                        room,
                        first_seq,
                        last_seq,
                        leaves,
                        texts,
                        source_times_ms,
                    },
                )));
            }
        }
        Ok(None)
    }

    /// Commit a background summary along with extracted `key_facts` atoms and `topics` atomically.
    #[allow(clippy::too_many_arguments)]
    pub fn commit_auto_summary_with_atoms(
        &self,
        instance: &str,
        audience_kind: &str,
        speaker: &str,
        plan: &SummaryPlan,
        summary_text: &str,
        key_facts: &[ExtractedAtom],
        topics: &[String],
        now: i64,
    ) -> Result<bool, Error> {
        let committed = self.write(|tx| {
            for leaf in &plan.leaves {
                let rev = i64::try_from(leaf.rev).map_err(|_| Error::Invalid)?;
                let alive: bool = db(tx.query_row(
                    "select exists(select 1 from memory_sources
                     where instance=?1 and kind=?2 and id=?3 and rev=?4 and state='active' and room=?5)",
                    params![
                        leaf.key.instance,
                        leaf.key.kind,
                        leaf.key.id,
                        rev,
                        plan.room
                    ],
                    |r| r.get(0),
                ))?;
                if !alive {
                    return Ok(false);
                }
            }
            let person: Option<String> = if audience_kind == "private" && !speaker.is_empty() {
                Some(db(tx.query_row(
                    "select coalesce((select person from memory_bindings where actor=?1),'person:'||?1)",
                    [speaker],
                    |r| r.get(0),
                ))?)
            } else {
                None
            };
            let speaker_opt = (!speaker.is_empty()).then_some(speaker);
            let inserted = db(tx.execute(
                "insert or ignore into memory_sources(instance,kind,id,rev,scope,room,speaker,person,known_at,state,text)
                 values(?1,'summary',?2,1,?3,?4,?5,?6,?7,'active',?8)",
                params![
                    instance,
                    plan.key,
                    audience_kind,
                    plan.room,
                    speaker_opt,
                    person,
                    now,
                    summary_text
                ],
            ))?;
            if inserted == 0 {
                return Ok(false);
            }
            db(tx.execute(
                "insert or ignore into memory_summaries values(?,?,?,?,?)",
                params![
                    plan.key,
                    plan.room,
                    plan.first_seq,
                    plan.last_seq,
                    summary_text
                ],
            ))?;
            for leaf in &plan.leaves {
                let rev = i64::try_from(leaf.rev).map_err(|_| Error::Invalid)?;
                db(tx.execute(
                    "insert or ignore into memory_leaves values(?,?,?,?,?)",
                    params![plan.key, leaf.key.instance, leaf.key.kind, leaf.key.id, rev],
                ))?;
                db(tx.execute(
                    "insert or ignore into memory_supports values(?1,'summary',?2,1,?3,?4,?5,?6)",
                    params![
                        instance,
                        plan.key,
                        leaf.key.instance,
                        leaf.key.kind,
                        leaf.key.id,
                        rev
                    ],
                ))?;
            }
            persist_summary_meta_and_atoms_in_tx(
                tx,
                instance,
                audience_kind,
                &plan.room,
                speaker_opt,
                person.as_deref(),
                &plan.key,
                summary_text,
                &plan.leaves,
                key_facts,
                topics,
                now,
            )?;
            db(tx.execute("update revisions set basis=basis+1 where id=1", []))?;
            Ok(true)
        })?;
        if committed {
            self.invalidate_cache();
        }
        Ok(committed)
    }

    /// Find at most one same-domain semantic cluster of old, low-importance, unpinned summaries/atoms
    /// eligible for consolidation (never mixes across `(instance, scope, room, person)` buckets!).
    pub fn find_consolidation_candidate(
        &self,
        now: i64,
        allows_private: bool,
    ) -> Result<Option<ConsolidationCandidate>, Error> {
        let cfg = self.memory_config();
        if !cfg.consolidation_enabled {
            return Ok(None);
        }
        let cutoff = now.saturating_sub(i64::from(cfg.consolidation_min_age_days) * MS_PER_DAY);
        let max_imp = i64::from(cfg.consolidation_max_importance_bp);

        let mut conn = self.db.lock().map_err(|_| Error::Unavailable)?;
        let tx = db(conn.transaction())?;
        let mut stmt = db(tx.prepare(
            "select s.instance, s.kind, s.id, s.rev, s.scope, s.room, s.person, s.known_at, s.text,
                    v.dimension, v.vector, v.vec_blob
             from memory_sources s
             left join memory_meta mm on mm.instance=s.instance and mm.kind=s.kind and mm.id=s.id
             left join memory_vectors v
               on v.instance=s.instance and v.kind=s.kind and v.id=s.id and v.rev=s.rev
             where s.kind in ('summary','atom')
               and s.state='active' and s.text is not null
               and s.known_at <= ?1
               and coalesce(mm.status,'active')='active'
               and coalesce(mm.pinned,0)=0
               and coalesce(mm.importance_bp,5000) <= ?2
               and (?3 = 1 or s.scope not in ('private','original_private'))
             order by s.known_at asc, s.rowid asc
             limit 256",
        ))?;

        struct Item {
            sref: SourceRef,
            known_at: i64,
            text: String,
            vec: Option<Vec<f32>>,
        }
        type BucketKey = (String, String, String, Option<String>);
        let mut buckets: BTreeMap<BucketKey, Vec<Item>> = BTreeMap::new();
        let mut rows = db(stmt.query(params![cutoff, max_imp, i64::from(allows_private)]))?;
        while let Some(r) = db(rows.next())? {
            let inst: String = db(r.get(0))?;
            let kind: String = db(r.get(1))?;
            let id: String = db(r.get(2))?;
            let rev: i64 = db(r.get(3))?;
            let scope: String = db(r.get(4))?;
            let room: String = db(r.get(5))?;
            let person: Option<String> = db(r.get(6))?;
            let known_at: i64 = db(r.get(7))?;
            let text: String = db(r.get(8))?;
            let dim_opt: Option<i64> = db(r.get(9))?;
            let vtext: Option<String> = db(r.get(10))?;
            let vblob: Option<Vec<u8>> = db(r.get(11))?;
            let vec = dim_opt
                .and_then(|d| read_vector_from_row(d, vtext.as_deref(), vblob.as_deref()))
                .map(|(_, v)| v);
            let bkey = (inst.clone(), scope, room, person);
            buckets.entry(bkey).or_default().push(Item {
                sref: SourceRef {
                    key: SourceKey {
                        instance: inst,
                        kind,
                        id,
                    },
                    rev: rev.max(1) as u64,
                },
                known_at,
                text,
                vec,
            });
        }
        drop(rows);
        drop(stmt);

        let min_group = cfg.consolidation_min_group.clamp(2, 16);
        let sim_thresh = cfg.consolidation_similarity;

        for ((inst, scope, room, person), items) in buckets {
            if items.len() < min_group {
                continue;
            }
            // Build connected components inside this single strict domain bucket.
            let n = items.len();
            let mut visited = vec![false; n];
            let mut chosen_cluster: Option<Vec<usize>> = None;
            for start in 0..n {
                if visited.get(start).copied().unwrap_or(true) {
                    continue;
                }
                let mut comp = Vec::new();
                let mut q = VecDeque::new();
                if let Some(slot) = visited.get_mut(start) {
                    *slot = true;
                }
                q.push_back(start);
                while let Some(u) = q.pop_front() {
                    comp.push(u);
                    if comp.len() >= 16 {
                        break;
                    }
                    let Some(item_u) = items.get(u) else {
                        continue;
                    };
                    for v_idx in 0..n {
                        if visited.get(v_idx).copied().unwrap_or(true) {
                            continue;
                        }
                        let Some(item_v) = items.get(v_idx) else {
                            continue;
                        };
                        let linked = match (&item_u.vec, &item_v.vec) {
                            (Some(va), Some(vb)) if va.len() == vb.len() => {
                                cosine(va, vb) >= sim_thresh
                            }
                            (None, None) => {
                                (item_u.known_at - item_v.known_at).abs() <= 7 * MS_PER_DAY
                            }
                            _ => false,
                        };
                        if linked {
                            if let Some(slot) = visited.get_mut(v_idx) {
                                *slot = true;
                            }
                            q.push_back(v_idx);
                        }
                    }
                }
                if comp.len() >= min_group {
                    chosen_cluster = Some(comp);
                    break;
                }
            }
            let Some(cluster) = chosen_cluster else {
                continue;
            };

            let mut member_refs = Vec::with_capacity(cluster.len());
            let mut member_texts = Vec::with_capacity(cluster.len());
            let mut member_known_at_ms = Vec::with_capacity(cluster.len());
            let mut leaf_set: BTreeSet<SourceRef> = BTreeSet::new();
            for idx in cluster {
                let Some(it) = items.get(idx) else {
                    continue;
                };
                member_refs.push(it.sref.clone());
                member_texts.push(it.text.clone());
                member_known_at_ms.push(it.known_at);
                let rev = i64::try_from(it.sref.rev).unwrap_or(1);
                let mut lstmt = db(tx.prepare(
                    "select leaf_instance, leaf_kind, leaf_id, leaf_rev from memory_supports
                     where instance=?1 and kind=?2 and id=?3 and rev=?4",
                ))?;
                let supports: Vec<SourceRef> = db(db(lstmt.query_map(
                    params![it.sref.key.instance, it.sref.key.kind, it.sref.key.id, rev],
                    |r| {
                        let lr: i64 = r.get(3)?;
                        Ok(SourceRef {
                            key: SourceKey {
                                instance: r.get(0)?,
                                kind: r.get(1)?,
                                id: r.get(2)?,
                            },
                            rev: lr.max(1) as u64,
                        })
                    },
                ))?
                .collect())?;
                drop(lstmt);
                if supports.is_empty() {
                    leaf_set.insert(it.sref.clone());
                } else {
                    for s in supports {
                        leaf_set.insert(s);
                    }
                }
            }

            return Ok(Some(ConsolidationCandidate {
                instance: inst,
                scope,
                room,
                person,
                member_refs,
                member_texts,
                member_known_at_ms,
                expanded_leaves: leaf_set.into_iter().collect(),
            }));
        }

        Ok(None)
    }

    /// Atomically commit a consolidated summary inheriting all underlying leaves, and archive the
    /// merged old members (removing their derived FTS & vector rows without physical deletion).
    pub fn commit_consolidation(
        &self,
        cand: &ConsolidationCandidate,
        merged_text: &str,
        topics: &[String],
        now: i64,
    ) -> Result<Option<String>, Error> {
        let merged_id = self.write(|tx| {
            // Re-verify all cluster members and expanded leaves are still active at exact revisions.
            for m in &cand.member_refs {
                let rev = i64::try_from(m.rev).map_err(|_| Error::Invalid)?;
                let ok: bool = db(tx.query_row(
                    "select exists(
                        select 1 from memory_sources s
                        left join memory_meta mm on mm.instance=s.instance and mm.kind=s.kind and mm.id=s.id
                        where s.instance=?1 and s.kind=?2 and s.id=?3 and s.rev=?4 and s.state='active'
                          and coalesce(mm.status,'active')='active'
                     )",
                    params![m.key.instance, m.key.kind, m.key.id, rev],
                    |r| r.get(0),
                ))?;
                if !ok {
                    return Ok(None);
                }
            }
            for leaf in &cand.expanded_leaves {
                let rev = i64::try_from(leaf.rev).map_err(|_| Error::Invalid)?;
                let ok: bool = db(tx.query_row(
                    "select exists(
                        select 1 from memory_sources
                        where instance=?1 and kind=?2 and id=?3 and rev=?4 and state='active'
                     )",
                    params![leaf.key.instance, leaf.key.kind, leaf.key.id, rev],
                    |r| r.get(0),
                ))?;
                if !ok {
                    return Ok(None);
                }
            }

            let cons_digest = silian_memory::sha256_hex(
                &(serde_json::to_vec(&cand.member_refs).map_err(|_| Error::Invalid)?),
            );
            let key = format!("cons:{}", cons_digest.get(..24).unwrap_or(&cons_digest));
            let inserted = db(tx.execute(
                "insert or ignore into memory_sources(instance,kind,id,rev,scope,room,speaker,person,known_at,state,text)
                 values(?1,'summary',?2,1,?3,?4,null,?5,?6,'active',?7)",
                params![
                    cand.instance,
                    key,
                    cand.scope,
                    cand.room,
                    cand.person,
                    now,
                    merged_text
                ],
            ))?;
            if inserted == 0 {
                return Ok(None);
            }
            db(tx.execute(
                "insert or ignore into memory_summaries values(?1,?2,null,null,?3)",
                params![key, cand.room, merged_text],
            ))?;
            for leaf in &cand.expanded_leaves {
                let lrev = i64::try_from(leaf.rev).map_err(|_| Error::Invalid)?;
                db(tx.execute(
                    "insert or ignore into memory_leaves values(?1,?2,?3,?4,?5)",
                    params![key, leaf.key.instance, leaf.key.kind, leaf.key.id, lrev],
                ))?;
                db(tx.execute(
                    "insert or ignore into memory_supports values(?1,'summary',?2,1,?3,?4,?5,?6)",
                    params![
                        cand.instance,
                        key,
                        leaf.key.instance,
                        leaf.key.kind,
                        leaf.key.id,
                        lrev
                    ],
                ))?;
            }
            let topics_json = serde_json::to_string(topics).unwrap_or_else(|_| "[]".into());
            let (ttl, decay) = compute_ttl(AtomType::Summary, 6500, 0, None, now);
            db(tx.execute(
                "insert or replace into memory_meta(
                    instance,kind,id,atom_type,importance_bp,confidence_bp,decay_type,ttl_days,
                    status,reinforcement_count,last_accessed_at,last_reinforced_at,last_decayed_at,pinned,topics_json
                 ) values(?1,'summary',?2,'summary',6500,8500,?3,?4,'active',0,?5,null,?5,0,?6)",
                params![cand.instance, key, decay.as_str(), i64::from(ttl), now, topics_json],
            ))?;
            sync_memory_fts_in_tx(tx, &cand.instance, "summary", &key, merged_text)?;

            // Archive old members (never physical delete) and remove their derived FTS/vector rows.
            for m in &cand.member_refs {
                db(tx.execute(
                    "insert into memory_meta(instance,kind,id,status,last_accessed_at,last_decayed_at)
                     values(?1,?2,?3,'archived',?4,?4)
                     on conflict(instance,kind,id) do update set status='archived', last_decayed_at=?4",
                    params![m.key.instance, m.key.kind, m.key.id, now],
                ))?;
                delete_memory_fts_in_tx(tx, &m.key.instance, &m.key.kind, &m.key.id)?;
                db(tx.execute(
                    "delete from memory_vectors where instance=?1 and kind=?2 and id=?3",
                    params![m.key.instance, m.key.kind, m.key.id],
                ))?;
            }
            db(tx.execute("update revisions set basis=basis+1 where id=1", []))?;
            Ok(Some(key))
        })?;
        if merged_id.is_some() {
            self.invalidate_cache();
        }
        Ok(merged_id)
    }

    /// Detailed memory & index status report shared by `silian memory status` CLI and Admin WebUI.
    pub fn memory_status_report(&self) -> Result<Value, Error> {
        let c = self.db.lock().map_err(|_| Error::Unavailable)?;
        let active_sources: i64 = db(c.query_row(
            "select count(*) from memory_sources s
             left join memory_meta mm on mm.instance=s.instance and mm.kind=s.kind and mm.id=s.id
             where s.state='active' and coalesce(mm.status,'active')='active'",
            [],
            |r| r.get(0),
        ))?;
        let archived_sources: i64 = db(c.query_row(
            "select count(*) from memory_sources s
             join memory_meta mm on mm.instance=s.instance and mm.kind=s.kind and mm.id=s.id
             where s.state='active' and mm.status='archived'",
            [],
            |r| r.get(0),
        ))?;
        let expired_sources: i64 = db(c.query_row(
            "select count(*) from memory_sources s
             join memory_meta mm on mm.instance=s.instance and mm.kind=s.kind and mm.id=s.id
             where s.state='active' and mm.status='expired'",
            [],
            |r| r.get(0),
        ))?;
        let deleted_sources: i64 = db(c.query_row(
            "select count(*) from memory_sources where state='deleted'",
            [],
            |r| r.get(0),
        ))?;
        let atoms: i64 = db(c.query_row(
            "select count(*) from memory_sources s
             left join memory_meta mm on mm.instance=s.instance and mm.kind=s.kind and mm.id=s.id
             where s.kind='atom' and s.state='active' and coalesce(mm.status,'active')='active'",
            [],
            |r| r.get(0),
        ))?;
        let summaries: i64 = db(c.query_row(
            "select count(*) from memory_sources s
             left join memory_meta mm on mm.instance=s.instance and mm.kind=s.kind and mm.id=s.id
             where s.kind='summary' and s.state='active' and coalesce(mm.status,'active')='active'",
            [],
            |r| r.get(0),
        ))?;
        let graph_nodes: i64 =
            db(c.query_row("select count(*) from memory_graph_nodes", [], |r| r.get(0)))?;
        let relations: i64 =
            db(c.query_row("select count(*) from memory_relations", [], |r| r.get(0)))?;
        let fts_rows: i64 = db(c.query_row("select count(*) from memory_fts", [], |r| r.get(0)))?;
        let graph_fts_rows: i64 =
            db(c.query_row("select count(*) from memory_graph_fts", [], |r| r.get(0)))?;
        let active_vectors: i64 = db(c.query_row(
            "select count(*) from memory_vectors v
             join memory_sources s on s.instance=v.instance and s.kind=v.kind and s.id=v.id and s.rev=v.rev and s.state='active'
             left join memory_meta mm on mm.instance=s.instance and mm.kind=s.kind and mm.id=s.id
             where coalesce(mm.status,'active')='active'",
            [],
            |r| r.get(0),
        ))?;
        let coverage = if active_sources > 0 {
            (active_vectors as f64) / (active_sources as f64)
        } else {
            1.0
        };
        let mut stmt = db(c.prepare(
            "select index_name, model_fingerprint, dimension, cursor_rowid, state, processed_count, total_count, last_error, updated_at
             from memory_index_state order by index_name",
        ))?;
        let index_state: Vec<Value> = db(db(stmt.query_map([], |r| {
            Ok(json!({
                "index_name": r.get::<_, String>(0)?,
                "model_fingerprint": r.get::<_, String>(1)?,
                "dimension": r.get::<_, i64>(2)?,
                "cursor_rowid": r.get::<_, i64>(3)?,
                "state": r.get::<_, String>(4)?,
                "processed_count": r.get::<_, i64>(5)?,
                "total_count": r.get::<_, i64>(6)?,
                "last_error": r.get::<_, Option<String>>(7)?,
                "updated_at": r.get::<_, i64>(8)?,
            }))
        }))?
        .collect())?;
        Ok(json!({
            "active_sources": active_sources,
            "archived_sources": archived_sources,
            "expired_sources": expired_sources,
            "deleted_sources": deleted_sources,
            "atoms": atoms,
            "summaries": summaries,
            "graph_nodes": graph_nodes,
            "relations": relations,
            "fts_rows": fts_rows,
            "graph_fts_rows": graph_fts_rows,
            "active_vectors": active_vectors,
            "vector_coverage": coverage,
            "index_state": index_state,
        }))
    }

    // ---------- Admin WebUI v9 Memory Endpoints ----------

    pub fn admin_memory_archive(
        &self,
        req: &AdminMemoryTargetReq,
        now: i64,
    ) -> Result<Value, Error> {
        let res = self.write(|tx| {
            let known_at: Option<i64> = db(tx
                .query_row(
                    "select known_at from memory_sources
                     where instance=?1 and kind=?2 and id=?3 and state='active'",
                    params![req.instance, req.kind, req.id],
                    |r| r.get(0),
                )
                .optional())?;
            let Some(known_at) = known_at else {
                return Err(Error::Missing);
            };
            db(tx.execute(
                "insert into memory_meta(instance,kind,id,status,last_accessed_at,last_decayed_at)
                 values(?1,?2,?3,'archived',?4,?5)
                 on conflict(instance,kind,id) do update set status='archived', last_decayed_at=?5",
                params![req.instance, req.kind, req.id, known_at, now],
            ))?;
            delete_memory_fts_in_tx(tx, &req.instance, &req.kind, &req.id)?;
            db(tx.execute(
                "delete from memory_vectors where instance=?1 and kind=?2 and id=?3",
                params![req.instance, req.kind, req.id],
            ))?;
            db(tx.execute("update revisions set basis=basis+1 where id=1", []))?;
            Ok(json!({"ok": true, "status": "archived"}))
        })?;
        self.invalidate_cache();
        Ok(res)
    }

    pub fn admin_memory_restore(
        &self,
        req: &AdminMemoryTargetReq,
        now: i64,
    ) -> Result<Value, Error> {
        let res = self.write(|tx| {
            let row: Option<(i64, String)> = db(tx
                .query_row(
                    "select rev, text from memory_sources
                     where instance=?1 and kind=?2 and id=?3 and state='active' and text is not null",
                    params![req.instance, req.kind, req.id],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional())?;
            let Some((rev, text)) = row else {
                return Err(Error::Missing);
            };
            // Verify all leaf supports are still active at exact revision before restoring!
            let broken_leaf: bool = db(tx.query_row(
                "select exists(
                    select 1 from memory_supports d
                    left join memory_sources leaf
                      on leaf.instance=d.leaf_instance and leaf.kind=d.leaf_kind and leaf.id=d.leaf_id
                    where d.instance=?1 and d.kind=?2 and d.id=?3 and d.rev=?4
                      and (leaf.rev is null or leaf.rev<>d.leaf_rev or leaf.state<>'active')
                 )",
                params![req.instance, req.kind, req.id, rev],
                |r| r.get(0),
            ))?;
            if broken_leaf {
                return Err(Error::Conflict);
            }
            db(tx.execute(
                "insert into memory_meta(instance,kind,id,status,last_accessed_at,last_decayed_at)
                 values(?1,?2,?3,'active',?4,?4)
                 on conflict(instance,kind,id) do update set status='active', last_accessed_at=?4, last_decayed_at=?4",
                params![req.instance, req.kind, req.id, now],
            ))?;
            sync_memory_fts_in_tx(tx, &req.instance, &req.kind, &req.id, &text)?;
            db(tx.execute("update revisions set basis=basis+1 where id=1", []))?;
            Ok(json!({"ok": true, "status": "active"}))
        })?;
        self.invalidate_cache();
        Ok(res)
    }

    pub fn admin_memory_pin(&self, req: &AdminMemoryPinReq, now: i64) -> Result<Value, Error> {
        let res = self.write(|tx| {
            let known_at: Option<i64> = db(tx
                .query_row(
                    "select known_at from memory_sources
                     where instance=?1 and kind=?2 and id=?3 and state='active'",
                    params![req.instance, req.kind, req.id],
                    |r| r.get(0),
                )
                .optional())?;
            let Some(known_at) = known_at else {
                return Err(Error::Missing);
            };
            let pin_i = i64::from(req.pinned);
            db(tx.execute(
                "insert into memory_meta(instance,kind,id,pinned,last_accessed_at,last_decayed_at)
                 values(?1,?2,?3,?4,?5,?6)
                 on conflict(instance,kind,id) do update set pinned=?4",
                params![req.instance, req.kind, req.id, pin_i, known_at, now],
            ))?;
            db(tx.execute("update revisions set basis=basis+1 where id=1", []))?;
            Ok(json!({"ok": true, "pinned": req.pinned}))
        })?;
        self.invalidate_cache();
        Ok(res)
    }

    pub fn admin_memory_graph(&self, q: Option<&str>, limit: usize) -> Result<Value, Error> {
        let c = self.db.lock().map_err(|_| Error::Unavailable)?;
        let lim = i64::try_from(limit.clamp(1, 200)).unwrap_or(100);
        let q_like = q
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| format!("%{s}%"));

        let mut n_stmt = db(c.prepare(
            "select node_key, node_type, canonical_value, display_value, updated_at
             from memory_graph_nodes
             where (?1 is null or display_value like ?1 or canonical_value like ?1 or node_key like ?1)
             order by updated_at desc, node_key asc limit ?2",
        ))?;
        let nodes: Vec<Value> = db(db(n_stmt.query_map(params![q_like.as_deref(), lim], |r| {
            Ok(json!({
                "node_key": r.get::<_, String>(0)?,
                "node_type": r.get::<_, String>(1)?,
                "canonical_value": r.get::<_, String>(2)?,
                "display_value": r.get::<_, String>(3)?,
                "updated_at": r.get::<_, i64>(4)?,
            }))
        }))?
        .collect())?;
        drop(n_stmt);

        let mut r_stmt = db(c.prepare(
            "select r.instance, r.kind, r.id, r.rev, r.subject, r.predicate, r.object,
                    r.asserted_by, r.attribution, rm.subject_node_key, rm.object_node_key, rm.weight_bp
             from memory_relations r
             join memory_sources s on s.instance=r.instance and s.kind=r.kind and s.id=r.id and s.rev=r.rev and s.state='active'
             left join memory_relation_meta rm
               on rm.instance=r.instance and rm.kind=r.kind and rm.id=r.id and rm.rev=r.rev
              and rm.subject=r.subject and rm.predicate=r.predicate and rm.object=r.object
             where coalesce(rm.status,'active')='active'
               and (?1 is null or r.subject like ?1 or r.predicate like ?1 or r.object like ?1 or r.asserted_by like ?1)
             order by r.rowid desc limit ?2",
        ))?;
        let edges: Vec<Value> = db(db(r_stmt.query_map(params![q_like.as_deref(), lim], |r| {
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
                "subject_node_key": r.get::<_, Option<String>>(9)?,
                "object_node_key": r.get::<_, Option<String>>(10)?,
                "weight_bp": r.get::<_, Option<i64>>(11)?,
            }))
        }))?
        .collect())?;
        Ok(json!({ "nodes": nodes, "edges": edges }))
    }
}
