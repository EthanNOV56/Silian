use super::*;
use silian_kernel::{SummaryPlan, TurnView};
use silian_memory::{
    Attribution, Basis, Change, Command, Embedder, Hit, Material, MemoryError, MemoryStore, Query,
    RankItem, Selection, SourceKey, SourceRef, WriteBasis, command, rank_candidates,
};
use silian_policy::{Membership, MembershipError, MembershipProof, Purpose, Reader, Scope};
use std::collections::BTreeMap;

pub(super) struct Fact {
    pub source: SourceRef,
    pub text: String,
    pub room: String,
    pub scope: String,
    pub known_at: i64,
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct CacheKey {
    actor: String,
    person: Option<String>,
    conversation: String,
    platform: String,
    purpose: u8,
    route: String,
    policy_rev: u64,
    memory_rev: u64,
    group_epochs: Vec<(String, u64)>,
    query_tag: String,
    limit: usize,
}

#[derive(Clone)]
struct CacheEntry {
    selection: Selection,
    valid_until: Option<i64>,
}

#[derive(Default)]
pub(super) struct MemoryCache {
    entries: BTreeMap<CacheKey, CacheEntry>,
}

impl Store {
    pub(super) fn invalidate_cache(&self) {
        if let Ok(mut c) = self.cache.lock() {
            c.entries.clear();
        }
    }
}

impl MemoryCache {
    fn get(&self, key: &CacheKey, now: i64) -> Option<Selection> {
        let entry = self.entries.get(key)?;
        if entry.valid_until.is_none_or(|until| now < until) {
            Some(entry.selection.clone())
        } else {
            None
        }
    }
    fn insert(&mut self, key: CacheKey, selection: Selection, valid_until: Option<i64>) {
        if self.entries.len() >= 256 {
            self.entries.clear();
        }
        self.entries.insert(
            key,
            CacheEntry {
                selection,
                valid_until,
            },
        );
    }
}

fn purpose_code(p: Purpose) -> u8 {
    match p {
        Purpose::Recall => 0,
        Purpose::Deliberate => 1,
        Purpose::Express => 2,
        Purpose::Review => 3,
        Purpose::Summarize => 4,
        Purpose::Embed => 5,
        Purpose::Tool => 6,
        Purpose::Deliver => 7,
    }
}

fn bump_watermark(tx: &Transaction, domain: &str) -> Result<i64, Error> {
    db(tx.query_row(
        "insert into memory_delete_watermarks values(?1,1)
         on conflict(domain) do update set watermark=watermark+1
         returning watermark",
        [domain],
        |r| r.get(0),
    ))
}

pub(super) fn parse_source_key_with_default(id: &str, default_instance: &str) -> Option<SourceKey> {
    if id.starts_with('{') {
        serde_json::from_str::<SourceKey>(id).ok()
    } else {
        Some(SourceKey {
            instance: default_instance.to_owned(),
            kind: "message".into(),
            id: id.into(),
        })
    }
}

pub(super) fn select_with_instance(
    tx: &Transaction,
    rooms: &str,
    audience: &str,
    now: i64,
    target: Option<&str>,
    default_instance: &str,
) -> Result<Vec<Fact>, Error> {
    let key = target.map(|id| parse_source_key_with_default(id, default_instance));
    if matches!(key, Some(None)) {
        return Ok(Vec::new());
    }
    let found = select_by_key(tx, rooms, audience, now, key.flatten().as_ref())?;
    if found.is_empty()
        && let Some(id) = target
        && !id.starts_with('{')
        && default_instance != "local:dev"
    {
        let fallback = SourceKey {
            instance: "local:dev".into(),
            kind: "message".into(),
            id: id.into(),
        };
        return select_by_key(tx, rooms, audience, now, Some(&fallback));
    }
    Ok(found)
}

pub(super) fn select(
    tx: &Transaction,
    rooms: &str,
    audience: &str,
    now: i64,
    target: Option<&str>,
) -> Result<Vec<Fact>, Error> {
    select_with_instance(tx, rooms, audience, now, target, "local:dev")
}

pub(super) fn select_by_key(
    tx: &Transaction,
    rooms: &str,
    audience: &str,
    now: i64,
    key: Option<&SourceKey>,
) -> Result<Vec<Fact>, Error> {
    let rooms_vec: Vec<String> = serde_json::from_str(rooms).map_err(|_| Error::Invalid)?;
    let person: Option<String> = db(tx
        .query_row(
            "select coalesce(b.person,'person:'||m.actor) from members m
        join conversations c on c.id=m.conversation left join memory_bindings b on b.actor=m.actor
        where c.id=?1 and c.kind='private' and m.since<=?2 and (m.until is null or m.until>?2)
        group by c.id having count(distinct m.actor)=1",
            params![audience, now],
            |r| r.get(0),
        )
        .optional())?;
    let mut stmt = db(tx.prepare(
        "select s.instance,s.kind,s.id,s.rev,s.text,s.room,s.scope,s.person,s.known_at from memory_sources s
        where s.state='active' and s.text is not null and s.known_at<=?1
        and not exists(select 1 from memory_meta mm where mm.instance=s.instance and mm.kind=s.kind and mm.id=s.id and mm.status<>'active')
        and ((s.scope='group' and s.room in (select value from json_each(?2)))
             or (s.scope in ('private','original_private') and s.person=?5))
        and (?4 is null or (s.instance=?6 and s.kind=?7 and s.id=?4))
        and not exists(select 1 from memory_times t where t.instance=s.instance and t.kind=s.kind and t.id=s.id and (t.valid_from>?1 or t.valid_until<=?1))
        and not exists(select 1 from memory_truncated_domains td join memory_delete_watermarks w on w.domain=td.domain
            where td.instance=s.instance and td.kind=s.kind and td.id=s.id and td.rev=s.rev and w.watermark>td.delete_watermark)
        and not exists(select 1 from memory_supports d
            left join memory_sources leaf on leaf.instance=d.leaf_instance and leaf.kind=d.leaf_kind and leaf.id=d.leaf_id
            left join memory_times lt on lt.instance=leaf.instance and lt.kind=leaf.kind and lt.id=leaf.id
            where d.instance=s.instance and d.kind=s.kind and d.id=s.id and d.rev=s.rev and
            (leaf.rev is null or leaf.rev<>d.leaf_rev or leaf.state<>'active' or leaf.known_at>?1 or lt.valid_from>?1 or lt.valid_until<=?1
             or ((leaf.instance='local:dev' or leaf.instance like 'onebot:%') and leaf.kind='message' and (
                 (leaf.scope='private' and leaf.room<>?3 and not exists(select 1 from event_readers er where er.message_id=leaf.id and er.actor=leaf.speaker))
                 or ((leaf.scope<>'private' or leaf.room=?3) and exists(select actor from members where conversation=?3 and since<=?1 and (until is null or until>?1) except select actor from event_readers where message_id=leaf.id))
             ))))
        and ((s.instance<>'local:dev' and s.instance not like 'onebot:%') or s.kind<>'message'
             or (s.scope='private' and s.room<>?3 and exists(select 1 from event_readers er where er.message_id=s.id and er.actor=s.speaker))
             or ((s.scope<>'private' or s.room=?3) and not exists(select actor from members where conversation=?3 and since<=?1 and (until is null or until>?1)
                 except select actor from event_readers where message_id=s.id)))
        order by (s.room=?3) desc,s.known_at desc,s.rowid desc",
    ))?;
    let mut rows = db(stmt.query(params![
        now,
        rooms,
        audience,
        key.map(|k| &k.id),
        person,
        key.map(|k| &k.instance),
        key.map(|k| &k.kind)
    ]))?;
    let mut facts = Vec::new();
    while let Some(r) = db(rows.next())? {
        let room: String = db(r.get(5))?;
        let scope_str: String = db(r.get(6))?;
        let owner: Option<String> = db(r.get(7))?;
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
        if domain.allows_rooms(person.is_some(), person.as_deref(), audience, &rooms_vec) {
            let rev_i64: i64 = db(r.get(3))?;
            let Ok(rev) = u64::try_from(rev_i64) else {
                continue;
            };
            facts.push(Fact {
                source: SourceRef {
                    key: SourceKey {
                        instance: db(r.get(0))?,
                        kind: db(r.get(1))?,
                        id: db(r.get(2))?,
                    },
                    rev,
                },
                text: db(r.get(4))?,
                room,
                scope: scope_str,
                known_at: db(r.get(8))?,
            });
        }
    }
    facts.reverse();
    Ok(facts)
}

fn expand_leaves(tx: &Transaction, source: &SourceRef) -> Result<Vec<SourceRef>, Error> {
    let rev = i64::try_from(source.rev).map_err(|_| Error::Invalid)?;
    let mut stmt = db(tx.prepare(
        "select leaf_instance,leaf_kind,leaf_id,leaf_rev from memory_supports
         where instance=?1 and kind=?2 and id=?3 and rev=?4
         order by leaf_instance,leaf_kind,leaf_id",
    ))?;
    let children: Vec<SourceRef> = db(db(stmt.query_map(
        params![source.key.instance, source.key.kind, source.key.id, rev],
        |r| {
            let r_i64: i64 = r.get(3)?;
            Ok(SourceRef {
                key: SourceKey {
                    instance: r.get(0)?,
                    kind: r.get(1)?,
                    id: r.get(2)?,
                },
                rev: r_i64.max(0) as u64,
            })
        },
    ))?
    .collect())?;
    if children.is_empty() {
        Ok(vec![source.clone()])
    } else {
        Ok(children)
    }
}

pub(super) fn prepare_summary(
    tx: &Transaction,
    rooms: &str,
    audience: &str,
    now: i64,
    ids: &[&str],
    default_instance: &str,
) -> Result<Option<SummaryPlan>, Error> {
    if ids.is_empty() || ids.len() > 32 {
        return Ok(None);
    }
    let mut leaf_refs: Vec<SourceRef> = Vec::new();
    let mut leaf_texts: BTreeMap<SourceRef, String> = BTreeMap::new();
    let mut leaf_times: BTreeMap<SourceRef, i64> = BTreeMap::new();
    for id in ids {
        let Some(fact) =
            select_with_instance(tx, rooms, audience, now, Some(id), default_instance)?.pop()
        else {
            return Ok(None);
        };
        if fact.room != audience {
            return Ok(None);
        }
        let expanded = expand_leaves(tx, &fact.source)?;
        if matches!(expanded.as_slice(), [only] if *only == fact.source) {
            leaf_refs.push(fact.source.clone());
            leaf_times.insert(fact.source.clone(), fact.known_at);
            leaf_texts.insert(fact.source, fact.text);
        } else {
            for leaf in expanded {
                let Some(lf) = select_by_key(tx, rooms, audience, now, Some(&leaf.key))?.pop()
                else {
                    return Ok(None);
                };
                if lf.room != audience || lf.source.rev != leaf.rev {
                    return Ok(None);
                }
                leaf_refs.push(lf.source.clone());
                leaf_times.insert(lf.source.clone(), lf.known_at);
                leaf_texts.insert(lf.source, lf.text);
            }
        }
    }
    leaf_refs.sort();
    leaf_refs.dedup();
    if leaf_refs.is_empty() {
        return Ok(None);
    }
    let key =
        silian_memory::sha256_hex(&(serde_json::to_vec(&leaf_refs).map_err(|_| Error::Invalid)?));
    let mut first_seq: Option<i64> = None;
    let mut last_seq: Option<i64> = None;
    let mut texts = Vec::with_capacity(leaf_refs.len());
    let mut source_times_ms = Vec::with_capacity(leaf_refs.len());
    for r in &leaf_refs {
        if (r.key.instance == "local:dev" || r.key.instance.starts_with("onebot:"))
            && r.key.kind == "message"
        {
            let seq = db(tx
                .query_row(
                    "select seq from events where message_id=?",
                    [&r.key.id],
                    |row| row.get::<_, i64>(0),
                )
                .optional())?;
            if let Some(s) = seq {
                first_seq = Some(first_seq.map_or(s, |cur| cur.min(s)));
                last_seq = Some(last_seq.map_or(s, |cur| cur.max(s)));
            }
        }
        if let Some(t) = leaf_texts.get(r) {
            texts.push(t.clone());
            source_times_ms.push(leaf_times.get(r).copied().unwrap_or(0));
        }
    }
    Ok(Some(SummaryPlan {
        key,
        room: audience.to_owned(),
        first_seq,
        last_seq,
        leaves: leaf_refs,
        texts,
        source_times_ms,
    }))
}

#[allow(clippy::too_many_arguments)]
pub(super) fn persist_summary(
    tx: &Transaction,
    v: &TurnView,
    plan: &SummaryPlan,
    summary_text: &str,
    key_facts: &[silian_kernel::ExtractedAtom],
    topics: &[String],
    now: i64,
) -> Result<(), Error> {
    for leaf in &plan.leaves {
        let rev = i64::try_from(leaf.rev).map_err(|_| Error::Invalid)?;
        let alive: bool = db(tx.query_row(
            "select exists(select 1 from memory_sources where instance=?1 and kind=?2 and id=?3 and rev=?4 and state='active' and room=?5)",
            params![leaf.key.instance, leaf.key.kind, leaf.key.id, rev, v.audience],
            |r| r.get(0),
        ))?;
        if !alive {
            return Err(Error::Conflict);
        }
    }
    let (actor, inst): (String, String) = db(tx.query_row(
        "select actor,instance from inbox where input_id=?",
        [&v.input],
        |r| Ok((r.get(0)?, r.get(1)?)),
    ))?;
    let person: String = db(tx.query_row(
        "select coalesce((select person from memory_bindings where actor=?1),'person:'||?1)",
        [&actor],
        |r| r.get(0),
    ))?;
    db(tx.execute(
        "insert or ignore into memory_sources(instance,kind,id,rev,scope,room,speaker,person,known_at,state,text)
         values(?1,'summary',?2,1,?3,?4,?5,?6,?7,'active',?8)",
        params![
            inst,
            plan.key,
            v.kind,
            v.audience,
            actor,
            person,
            now,
            summary_text
        ],
    ))?;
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
                inst,
                plan.key,
                leaf.key.instance,
                leaf.key.kind,
                leaf.key.id,
                rev
            ],
        ))?;
    }
    super::memory_infra::persist_summary_meta_and_atoms_in_tx(
        tx,
        &inst,
        &v.kind,
        &v.audience,
        Some(&actor),
        Some(&person),
        &plan.key,
        summary_text,
        &plan.leaves,
        key_facts,
        topics,
        now,
    )?;
    Ok(())
}

type RelationRow = (String, String, String, String, Attribution, SourceRef);

fn resolve_person_synonyms_in_tx(
    tx: &Transaction,
    conv_opt: Option<&str>,
    query_name: &str,
) -> Result<
    (
        std::collections::BTreeSet<String>,
        std::collections::BTreeSet<String>,
    ),
    Error,
> {
    let mut names = std::collections::BTreeSet::new();
    let mut person_ids = std::collections::BTreeSet::new();
    let trimmed = query_name.trim();
    if trimmed.is_empty() {
        return Ok((names, person_ids));
    }
    names.insert(trimmed.to_owned());
    let mut matched_actors = std::collections::BTreeSet::new();

    // 1. Direct match against memory_bindings (person or actor)
    {
        let mut stmt = db(
            tx.prepare("select actor, person from memory_bindings where person=?1 or actor=?1")
        )?;
        let rows: Vec<(String, String)> =
            db(db(stmt.query_map([trimmed], |r| Ok((r.get(0)?, r.get(1)?))))?.collect())?;
        for (a, p) in rows {
            matched_actors.insert(a);
            person_ids.insert(p.clone());
            names.insert(p);
        }
    }
    // 2. Match against actors table (exact id or QQ short id suffix `%:user:<id>`)
    {
        let suffix = format!("%:user:{trimmed}");
        let mut stmt = db(tx.prepare("select id from actors where id=?1 or id like ?2"))?;
        let rows: Vec<String> =
            db(db(stmt.query_map(params![trimmed, suffix], |r| r.get(0)))?.collect())?;
        for a in rows {
            matched_actors.insert(a);
        }
    }
    // 3. Match against group_member_roles (card / nick / user_id)
    {
        let mut stmt = db(tx.prepare(
            "select distinct user_id, card, nick from group_member_roles
             where card=?1 or nick=?1 or user_id=?1",
        ))?;
        let rows: Vec<(String, String, String)> = db(db(
            stmt.query_map([trimmed], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        )?
        .collect())?;
        for (uid, card, nick) in rows {
            if !uid.trim().is_empty() {
                names.insert(uid.trim().to_owned());
                names.insert(format!("u:{}", uid.trim()));
            }
            if !card.trim().is_empty() {
                names.insert(card.trim().to_owned());
            }
            if !nick.trim().is_empty() {
                names.insert(nick.trim().to_owned());
            }
            let suffix = format!("%:user:{uid}");
            let mut astmt = db(tx.prepare("select id from actors where id=?1 or id like ?2"))?;
            let actors: Vec<String> =
                db(db(astmt.query_map(params![uid, suffix], |r| r.get(0)))?.collect())?;
            for a in actors {
                matched_actors.insert(a);
            }
        }
    }
    // 4. Match against `person:<actor>` prefix directly
    if let Some(rest) = trimmed.strip_prefix("person:") {
        person_ids.insert(trimmed.to_owned());
        if !rest.is_empty() {
            matched_actors.insert(rest.to_owned());
        }
    }
    // 5. Expand every matched actor to its bound person_id, display label, and aliases
    for actor in &matched_actors {
        let pid = super::world::resolve_person_id_in_tx(tx, actor)?;
        person_ids.insert(pid.clone());
        names.insert(pid.clone());
        names.insert(actor.clone());
        names.insert(format!("person:{actor}"));
        let short_id = super::onebot::short_actor_label(actor);
        if !short_id.is_empty() {
            names.insert(short_id.to_owned());
            names.insert(format!("u:{short_id}"));
        }
        let disp = super::onebot::resolve_actor_display_label_in_tx(tx, conv_opt, actor, None)?;
        names.insert(disp);
        for al in super::onebot::resolve_actor_aliases_in_tx(tx, conv_opt, actor, None)? {
            names.insert(al);
        }
        // If actor is bound to a shared person, include sibling actors bound to the same person.
        let mut sstmt = db(tx.prepare("select actor from memory_bindings where person=?1"))?;
        let siblings: Vec<String> = db(db(sstmt.query_map([&pid], |r| r.get(0)))?.collect())?;
        for sib in siblings {
            names.insert(sib.clone());
            let sib_short = super::onebot::short_actor_label(&sib);
            if !sib_short.is_empty() {
                names.insert(sib_short.to_owned());
            }
            for al in super::onebot::resolve_actor_aliases_in_tx(tx, conv_opt, &sib, None)? {
                names.insert(al);
            }
        }
    }
    // 6. Include matching memory_graph_nodes display/canonical values
    {
        let lower = trimmed.to_lowercase();
        let mut gstmt = db(tx.prepare(
            "select node_key, canonical_value, display_value from memory_graph_nodes
             where lower(display_value)=?1 or canonical_value=?1 or node_key=?2",
        ))?;
        let grows: Vec<(String, String, String)> = db(db(gstmt
            .query_map(params![lower, trimmed], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?))
            }))?
        .collect())?;
        for (nk, cv, dv) in grows {
            if !nk.is_empty() {
                names.insert(nk);
            }
            if !cv.is_empty() {
                names.insert(cv);
            }
            if !dv.is_empty() {
                names.insert(dv);
            }
        }
    }
    Ok((names, person_ids))
}

fn query_relations_for_sources_by_names(
    tx: &Transaction,
    sources: &[SourceRef],
    names: &std::collections::BTreeSet<String>,
) -> Result<Vec<RelationRow>, Error> {
    if names.is_empty() {
        return Ok(Vec::new());
    }
    let names_vec: Vec<&String> = names.iter().collect();
    let names_json = serde_json::to_string(&names_vec).map_err(|_| Error::Invalid)?;
    let mut rows_out = Vec::new();
    for r in sources {
        let rev = i64::try_from(r.rev).map_err(|_| Error::Invalid)?;
        let mut stmt = db(tx.prepare(
            "select asserted_by,subject,predicate,object,attribution from memory_relations
             where instance=?1 and kind=?2 and id=?3 and rev=?4
               and (subject in (select value from json_each(?5))
                    or object in (select value from json_each(?5)))
             order by subject,predicate,object,asserted_by",
        ))?;
        let mut rows = db(stmt.query(params![
            r.key.instance,
            r.key.kind,
            r.key.id,
            rev,
            names_json
        ]))?;
        while let Some(row) = db(rows.next())? {
            let asserted_by: String = db(row.get(0))?;
            let subject: String = db(row.get(1))?;
            let predicate: String = db(row.get(2))?;
            let object: String = db(row.get(3))?;
            let attr = Attribution::parse(&db(row.get::<_, String>(4))?);
            rows_out.push((asserted_by, subject, predicate, object, attr, r.clone()));
        }
    }
    rows_out.sort_by(|a, b| (&a.1, &a.2, &a.3, &a.0, &a.5).cmp(&(&b.1, &b.2, &b.3, &b.0, &b.5)));
    rows_out.dedup();
    Ok(rows_out)
}

pub(super) fn apply_command(
    tx: &Transaction,
    v: &TurnView,
    relations: &[silian_kernel::AdoptedRelation],
    now: i64,
) -> Result<Option<String>, Error> {
    let Some(cmd) = v.presented.first().and_then(|t| command(t)) else {
        return Ok(None);
    };
    let missing = "找不到可操作的来源";
    let turn_instance: String = db(tx
        .query_row(
            "select instance from inbox where input_id=?",
            [&v.input],
            |r| r.get(0),
        )
        .optional())?
    .unwrap_or_else(|| "local:dev".into());
    let (id, text) = match cmd {
        Command::Forget(id) => (id, None),
        Command::Correct(id, body) => (id, Some(body)),
        Command::Read(id) => {
            let rooms = serde_json::to_string(&v.recall_rooms).map_err(|_| Error::Invalid)?;
            let mut found =
                select_with_instance(tx, &rooms, &v.audience, now, Some(id), &turn_instance)?;
            if found.is_empty() && !id.starts_with('{') {
                let sum_key = SourceKey {
                    instance: turn_instance.clone(),
                    kind: "summary".into(),
                    id: id.into(),
                };
                found = select_by_key(tx, &rooms, &v.audience, now, Some(&sum_key))?;
            }
            if found.is_empty() && !id.starts_with('{') && turn_instance != "local:dev" {
                let sum_key = SourceKey {
                    instance: "local:dev".into(),
                    kind: "summary".into(),
                    id: id.into(),
                };
                found = select_by_key(tx, &rooms, &v.audience, now, Some(&sum_key))?;
            }
            return Ok(Some(found.pop().map_or_else(|| missing.into(), |f| f.text)));
        }
        Command::Expand(id) => {
            let rooms = serde_json::to_string(&v.recall_rooms).map_err(|_| Error::Invalid)?;
            let summary_ref: Option<(String, String)> = {
                let mut found_ref = None;
                for inst in [turn_instance.as_str(), "local:dev"] {
                    let direct_key = SourceKey {
                        instance: inst.to_owned(),
                        kind: "summary".into(),
                        id: id.into(),
                    };
                    if !select_by_key(tx, &rooms, &v.audience, now, Some(&direct_key))?.is_empty() {
                        found_ref = Some((inst.to_owned(), id.to_owned()));
                        break;
                    }
                }
                if found_ref.is_some() {
                    found_ref
                } else {
                    db(tx
                        .query_row(
                            "select s.instance, l.summary from memory_leaves l
                             join memory_sources s on s.kind='summary' and s.id=l.summary and s.state='active'
                             where l.id=?1 and s.instance in (?2, 'local:dev')
                             order by (s.instance=?2) desc, s.rowid desc limit 1",
                            params![id, turn_instance],
                            |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
                        )
                        .optional())?
                }
            };
            let Some((sum_inst, sid)) = summary_ref else {
                return Ok(Some(missing.into()));
            };
            let sum_key = SourceKey {
                instance: sum_inst,
                kind: "summary".into(),
                id: sid.clone(),
            };
            let Some(sum_fact) = select_by_key(tx, &rooms, &v.audience, now, Some(&sum_key))?.pop()
            else {
                return Ok(Some(missing.into()));
            };
            let (first_seq, last_seq): (Option<i64>, Option<i64>) = db(tx.query_row(
                "select first_seq,last_seq from memory_summaries where id=?",
                [&sid],
                |r| Ok((r.get(0)?, r.get(1)?)),
            ))?;
            let leaves = expand_leaves(tx, &sum_fact.source)?;
            let mut parts = Vec::new();
            for leaf in &leaves {
                let Some(lf) = select_by_key(tx, &rooms, &v.audience, now, Some(&leaf.key))?.pop()
                else {
                    return Ok(Some(missing.into()));
                };
                if lf.source.rev != leaf.rev {
                    return Ok(Some(missing.into()));
                }
                parts.push(format!(
                    "{}@r{}:{}",
                    lf.source.key.id, lf.source.rev, lf.text
                ));
            }
            let span = match (first_seq, last_seq) {
                (Some(a), Some(b)) => format!("seq[{a}..{b}]"),
                _ => "seq[-]".into(),
            };
            return Ok(Some(format!(
                "摘要({sid}) {span}：{} | 叶来源：{}",
                sum_fact.text,
                parts.join("；")
            )));
        }
        Command::Summary(_) => {
            return Ok(Some(missing.into()));
        }
        Command::Card(name) => {
            let conv_opt = (v.kind == "group").then_some(v.audience.as_str());
            let (synonyms, person_ids) = resolve_person_synonyms_in_tx(tx, conv_opt, name)?;
            let rels = query_relations_for_sources_by_names(tx, &v.sources, &synonyms)?;

            // Collect authorized profile / atom memories for the resolved person(s) with strict
            // group privacy boundary (0 PrivateStrict leak in group chats!).
            let mut profile_items: Vec<String> = Vec::new();
            if !person_ids.is_empty() {
                let pids_vec: Vec<&String> = person_ids.iter().collect();
                let pids_json = serde_json::to_string(&pids_vec).map_err(|_| Error::Invalid)?;
                if v.kind == "group" {
                    // 1) Sensitive-filtered ShareableProfile atoms
                    let mut sp_stmt = db(tx.prepare(
                        "select s.text, md.category
                         from memory_disclosure md
                         join memory_sources s on s.instance=md.instance and s.kind=md.kind and s.id=md.id
                         left join memory_meta mm on mm.instance=s.instance and mm.kind=s.kind and mm.id=s.id
                         where md.person_id in (select value from json_each(?1))
                           and md.disclosure_level='shareable_profile'
                           and s.scope='private'
                           and s.state='active' and s.text is not null and s.known_at<=?2
                           and (mm.status is null or mm.status='active')
                           and not exists(
                               select 1 from memory_times mt
                               where mt.instance=s.instance and mt.kind=s.kind and mt.id=s.id
                                 and (mt.valid_from>?2 or mt.valid_until<=?2)
                           )
                           and not exists(
                               select 1 from memory_supports d
                               left join memory_sources leaf
                                 on leaf.instance=d.leaf_instance and leaf.kind=d.leaf_kind and leaf.id=d.leaf_id
                               where d.instance=s.instance and d.kind=s.kind and d.id=s.id and d.rev=s.rev
                                 and (leaf.rev is null or leaf.rev<>d.leaf_rev or leaf.state<>'active')
                           )
                         order by coalesce(mm.pinned,0) desc, coalesce(mm.importance_bp,5000) desc, md.updated_at desc
                         limit 6",
                    ))?;
                    let sp_rows: Vec<(String, String)> =
                        db(db(sp_stmt
                            .query_map(params![pids_json, now], |r| Ok((r.get(0)?, r.get(1)?))))?
                        .collect())?;
                    for (txt, cat_str) in sp_rows {
                        if silian_policy::is_sensitive_for_group_share(&txt) {
                            continue;
                        }
                        let cat = ProfileCategory::parse(&cat_str).unwrap_or_default();
                        let item = format!("[公开画像/{}] {txt}", cat.label_zh());
                        if !profile_items.contains(&item) {
                            profile_items.push(item);
                        }
                    }
                    // 2) Current-group authorized atoms for this person
                    let mut gp_stmt = db(tx.prepare(
                        "select s.text
                         from memory_sources s
                         left join memory_meta mm on mm.instance=s.instance and mm.kind=s.kind and mm.id=s.id
                         where s.kind='atom' and s.scope='group' and s.room=?1
                           and s.person in (select value from json_each(?2))
                           and s.state='active' and s.text is not null and s.known_at<=?3
                           and (mm.status is null or mm.status='active')
                           and not exists(
                               select 1 from memory_supports d
                               left join memory_sources leaf
                                 on leaf.instance=d.leaf_instance and leaf.kind=d.leaf_kind and leaf.id=d.leaf_id
                               where d.instance=s.instance and d.kind=s.kind and d.id=s.id and d.rev=s.rev
                                 and (leaf.rev is null or leaf.rev<>d.leaf_rev or leaf.state<>'active')
                           )
                         order by coalesce(mm.pinned,0) desc, s.known_at desc
                         limit 4",
                    ))?;
                    let gp_rows: Vec<String> = db(db(
                        gp_stmt.query_map(params![v.audience, pids_json, now], |r| r.get(0))
                    )?
                    .collect())?;
                    for txt in gp_rows {
                        if profile_items.len() >= 6 {
                            break;
                        }
                        if !profile_items.contains(&txt) {
                            profile_items.push(txt);
                        }
                    }
                } else {
                    // Private chat: only authorized atoms within recall_rooms or reader's own bound_person
                    let rooms_json =
                        serde_json::to_string(&v.recall_rooms).map_err(|_| Error::Invalid)?;
                    let mut p_stmt = db(tx.prepare(
                        "select s.text
                         from memory_sources s
                         left join memory_meta mm on mm.instance=s.instance and mm.kind=s.kind and mm.id=s.id
                         where s.kind='atom'
                           and s.person in (select value from json_each(?1))
                           and ((s.scope='group' and s.room in (select value from json_each(?2)))
                                or (s.scope in ('private','original_private') and s.person=?3))
                           and s.state='active' and s.text is not null and s.known_at<=?4
                           and (mm.status is null or mm.status='active')
                           and not exists(
                               select 1 from memory_times mt
                               where mt.instance=s.instance and mt.kind=s.kind and mt.id=s.id
                                 and (mt.valid_from>?4 or mt.valid_until<=?4)
                           )
                           and not exists(
                               select 1 from memory_supports d
                               left join memory_sources leaf
                                 on leaf.instance=d.leaf_instance and leaf.kind=d.leaf_kind and leaf.id=d.leaf_id
                               where d.instance=s.instance and d.kind=s.kind and d.id=s.id and d.rev=s.rev
                                 and (leaf.rev is null or leaf.rev<>d.leaf_rev or leaf.state<>'active')
                           )
                         order by coalesce(mm.pinned,0) desc, coalesce(mm.importance_bp,5000) desc, s.known_at desc
                         limit 6",
                    ))?;
                    let p_rows: Vec<String> = db(db(p_stmt.query_map(
                        params![pids_json, rooms_json, v.bound_person.as_deref(), now],
                        |r| r.get(0),
                    ))?
                    .collect())?;
                    for txt in p_rows {
                        if !profile_items.contains(&txt) {
                            profile_items.push(txt);
                        }
                    }
                }
            }

            // Query global_social_states overview for the resolved person(s).
            let mut social_overview: Option<String> = None;
            for pid in &person_ids {
                let row: Option<(i32, i32, i32, i32, i64)> = db(tx
                    .query_row(
                        "select familiarity, trust, warmth, tension, caution_habit
                         from global_social_states where person_id=?1",
                        [pid],
                        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
                    )
                    .optional())?;
                if let Some((fam, tru, war, ten, caut)) = row {
                    let st = silian_world::SocialState {
                        familiarity: fam,
                        trust: tru,
                        warmth: war,
                        tension: ten,
                        caution_habit: caut != 0,
                    };
                    let tier = silian_world::relationship_tier(&st);
                    social_overview = Some(format!(
                        "关系层级={}（熟识{fam}/信赖{tru}/温度{war}/紧张{ten}）",
                        tier.as_str()
                    ));
                    break;
                }
            }

            if rels.is_empty() && profile_items.is_empty() && social_overview.is_none() {
                return Ok(Some("没有可用记录。".into()));
            }
            let lines: Vec<String> = rels
                .iter()
                .map(|(who, subj, pred, obj, attr, src)| {
                    format!(
                        "{who}说：{subj}→{obj}（{pred}，{}，来源{}@r{}）",
                        attr.label_zh(),
                        src.key.id,
                        src.rev
                    )
                })
                .collect();
            let mut out = if !lines.is_empty() {
                format!(
                    "人物卡[{name}]（{}条关系）：{}",
                    lines.len(),
                    lines.join("；")
                )
            } else {
                format!("人物卡[{name}]（0条关系）")
            };
            if !profile_items.is_empty() {
                out.push_str(&format!(" | 画像与记忆：{}", profile_items.join("；")));
            }
            if let Some(so) = social_overview {
                out.push_str(&format!(" | 社交概览：{so}"));
            }
            return Ok(Some(out));
        }
        Command::Neighbors(name) => {
            let conv_opt = (v.kind == "group").then_some(v.audience.as_str());
            let (synonyms, _) = resolve_person_synonyms_in_tx(tx, conv_opt, name)?;
            let rels = query_relations_for_sources_by_names(tx, &v.sources, &synonyms)?;
            if rels.is_empty() {
                return Ok(Some("没有可用记录。".into()));
            }
            let lines: Vec<String> = rels
                .iter()
                .map(|(who, subj, pred, obj, attr, _)| {
                    format!(
                        "{who}说：{subj}{pred}{obj}（{subj}→{obj}，{}）",
                        attr.label_zh()
                    )
                })
                .collect();
            return Ok(Some(format!(
                "邻居[{name}]（共{}条）：{}",
                lines.len(),
                lines.join("；")
            )));
        }
        Command::Scope { kind, key, apply } => {
            let owner = std::env::var("SILIAN_MEMORY_OWNER").ok();
            if v.kind != "private"
                || owner.as_deref() != v.members.first().map(String::as_str)
                || v.members.len() != 1
            {
                return Ok(Some(missing.into()));
            }
            let condition = match kind {
                "person" => "person=?1",
                "group" => "scope='group' and room=?1",
                "umo" => "room=?1",
                _ => return Ok(Some(missing.into())),
            };
            let count: i64 = db(tx.query_row(
                &format!(
                    "select count(*) from memory_sources where state='active' and {condition}"
                ),
                [key],
                |r| r.get(0),
            ))?;
            if apply {
                let mut target_stmt = db(tx.prepare(&format!(
                    "select instance,kind,id from memory_sources where state='active' and {condition}"
                )))?;
                let affected: Vec<(String, String, String)> = db(db(
                    target_stmt.query_map([key], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
                )?
                .collect())?;
                drop(target_stmt);
                db(tx.execute(
                    &format!(
                        "delete from memory_vectors where (instance,kind,id) in
                         (select instance,kind,id from memory_sources where state='active' and {condition})"
                    ),
                    [key],
                ))?;
                db(tx.execute(
                    &format!(
                        "update memory_revisions set text=null where (instance,kind,id) in
                         (select instance,kind,id from memory_sources where state='active' and {condition})"
                    ),
                    [key],
                ))?;
                db(tx.execute(
                    &format!(
                        "update memory_sources set state='deleted',text=null,rev=rev+1 where state='active' and {condition}"
                    ),
                    [key],
                ))?;
                super::memory_infra::cleanup_scope_forgotten_derived_in_tx(tx, &affected)?;
                for (a_inst, a_kind, a_id) in &affected {
                    super::vision::cascade_delete_media_for_source_in_tx(
                        tx, a_inst, a_kind, a_id, now,
                    )?;
                }
                if matches!(kind, "group" | "umo") {
                    db(tx.execute(
                        "update review_reasons set reason=null where conversation=?1",
                        [key],
                    ))?;
                } else if kind == "person" {
                    db(tx.execute(
                        "update review_reasons set reason=null where conversation in (
                            select distinct m.conversation from members m
                            left join memory_bindings b on b.actor=m.actor
                            where coalesce(b.person,'person:'||m.actor)=?1
                        )",
                        [key],
                    ))?;
                }
                let dom = match kind {
                    "person" => key.to_owned(),
                    "group" | "umo" => format!("room:{key}"),
                    _ => key.to_owned(),
                };
                let wm = bump_watermark(tx, &dom)?;
                let op_digest =
                    silian_memory::sha256_hex(format!("scope:{kind}:{key}:apply").as_bytes());
                db(tx.execute(
                    "insert into memory_operations values(?,?,?,?,?,?,?)",
                    params![v.turn, v.input, "forget_scope", key, count, op_digest, wm],
                ))?;
            }
            return Ok(Some(format!(
                "{} {count} 条来源。",
                if apply { "已忘记" } else { "匹配" }
            )));
        }
        Command::Search(_) => {
            return Ok(Some(if v.public_facts.is_empty() {
                "没有可用记录。".into()
            } else {
                v.public_facts
                    .iter()
                    .rev()
                    .take(5)
                    .cloned()
                    .collect::<Vec<_>>()
                    .join("；")
            }));
        }
        Command::Invalid => return Ok(Some(missing.into())),
    };
    if v.kind != "private" || v.members.len() != 1 {
        return Ok(Some(missing.into()));
    }
    let turn_instance: String = db(tx
        .query_row(
            "select instance from inbox where input_id=?",
            [&v.input],
            |r| r.get(0),
        )
        .optional())?
    .unwrap_or_else(|| "local:dev".into());
    let meta: Option<(String, i64, String, Option<String>)> = db(tx
        .query_row(
            "select kind,rev,room,person from memory_sources
             where id=?1 and instance=?5 and kind in ('message','media')
             and speaker=(select actor from inbox where input_id=?2)
             and room=?3 and scope='private' and state='active' and known_at<=?4
             order by case when kind='message' then 0 else 1 end
             limit 1",
            params![id, v.input, v.audience, now, turn_instance],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .optional())?;
    let Some((target_kind, _, room, person)) = meta else {
        return Ok(Some(missing.into()));
    };
    let revision: i64 = db(tx.query_row(
        "update memory_sources set rev=rev+1,text=?1,state=case when ?1 is null then 'deleted' else 'active' end
         where id=?2 and instance=?6 and kind=?7
         and speaker=(select actor from inbox where input_id=?3)
         and room=?4 and scope='private' and state='active' and known_at<=?5 returning rev",
        params![text, id, v.input, v.audience, now, turn_instance, target_kind],
        |r| r.get(0),
    ))?;
    // Immediately remove any old-revision vectors so forgotten or superseded text leaves zero vector residue.
    db(tx.execute(
        "delete from memory_vectors where instance=?1 and kind=?2 and id=?3",
        params![turn_instance, target_kind, id],
    ))?;
    let mut wm = 0i64;
    if let Some(body) = text {
        db(tx.execute(
            "insert or replace into memory_revisions values(?1,?2,?3,?4,?5,?6,?7)",
            params![turn_instance, target_kind, id, revision, body, v.input, now],
        ))?;
        super::memory_infra::sync_memory_fts_in_tx(tx, &turn_instance, &target_kind, id, body)?;
        super::memory_infra::downgrade_disclosure_if_sensitive_in_tx(
            tx,
            &turn_instance,
            &target_kind,
            id,
            body,
            now,
        )?;
        for rel in relations {
            if rel.message_id == id {
                let attr = Attribution::parse(&rel.attribution);
                db(tx.execute(
                    "insert or ignore into memory_relations values(?1,?2,?3,?4,?5,?6,?7,?8,?9)",
                    params![
                        turn_instance,
                        target_kind,
                        id,
                        revision,
                        rel.subject,
                        rel.predicate,
                        rel.object,
                        rel.asserted_by,
                        attr.as_str(),
                    ],
                ))?;
                super::memory_infra::upsert_relation_graph_in_tx(
                    tx,
                    &turn_instance,
                    &target_kind,
                    id,
                    revision,
                    &rel.subject,
                    &rel.predicate,
                    &rel.object,
                    now,
                )?;
            }
        }
    } else {
        db(tx.execute(
            "update memory_revisions set text=null where instance=?1 and kind=?2 and id=?3",
            params![turn_instance, target_kind, id],
        ))?;
        db(tx.execute(
            "insert or replace into memory_revisions values(?1,?2,?3,?4,null,?5,?6)",
            params![turn_instance, target_kind, id, revision, v.input, now],
        ))?;
        super::memory_infra::cleanup_forgotten_source_derived_in_tx(
            tx,
            &turn_instance,
            &target_kind,
            id,
        )?;
        if target_kind == "message" {
            db(tx.execute(
                "update platform_messages set segments_json=null where message_id=?1",
                [id],
            ))?;
            db(tx.execute(
                "update message_replies set status='unexpandable',target_message_id=null where target_message_id=?1",
                [id],
            ))?;
        }
        super::vision::cascade_delete_media_for_source_in_tx(
            tx,
            &turn_instance,
            &target_kind,
            id,
            now,
        )?;
        db(tx.execute(
            "update review_reasons set reason=null where conversation=?1",
            [&room],
        ))?;
        wm = bump_watermark(tx, &format!("room:{room}"))?;
        if let Some(p) = person {
            wm = wm.max(bump_watermark(tx, &p)?);
        }
    }
    let op_kind = if text.is_some() { "correct" } else { "forget" };
    let op_digest = silian_memory::sha256_hex(format!("{op_kind}:{id}:{:?}", text).as_bytes());
    db(tx.execute(
        "insert into memory_operations values(?,?,?,?,?,?,?)",
        params![v.turn, v.input, op_kind, id, revision, op_digest, wm],
    ))?;
    Ok(Some(
        if text.is_some() {
            "已更正。"
        } else {
            "已忘记。"
        }
        .into(),
    ))
}

pub(super) fn adopt(tx: &Transaction, v: &TurnView) -> Result<(), Error> {
    db(tx.execute(
        "insert into memory_sources(instance,kind,id,rev,scope,room,speaker,person,known_at,state,text)
         select i.instance,'message',e.message_id,1,c.kind,i.conversation,i.actor,
                coalesce((select person from memory_bindings where actor=i.actor),'person:'||i.actor),
                i.known_at,'active',i.payload
         from turn_inputs t join inbox i on i.input_id=t.input
         join events e on e.input_id=i.input_id and e.kind='user_message'
         join conversations c on c.id=i.conversation
         where t.turn=? and i.known_at is not null
         and ltrim(i.payload) not like '/记忆%' and ltrim(i.payload) not like '/lmem %'
         and ltrim(i.payload) not like '/debug%'
         and trim(i.payload) <> '/provider' and ltrim(i.payload) not like '/provider %'
         on conflict(instance,kind,id) do nothing",
        [&v.turn],
    ))?;
    db(tx.execute(
        "insert or ignore into memory_revisions(instance,kind,id,rev,text,basis_input,occurred_at)
         select s.instance,s.kind,s.id,s.rev,s.text,e.input_id,s.known_at
         from memory_sources s join events e on e.message_id=s.id
         join inbox i on i.input_id=e.input_id
         join turn_inputs t on t.input=e.input_id
         where t.turn=? and s.instance=i.instance and s.kind='message' and s.state='active'",
        [&v.turn],
    ))?;
    let mut fts_stmt = db(tx.prepare(
        "select s.instance, s.kind, s.id, s.text
         from memory_sources s
         join events e on e.message_id=s.id
         join inbox i on i.input_id=e.input_id
         join turn_inputs t on t.input=e.input_id
         where t.turn=?1 and s.instance=i.instance and s.kind='message' and s.state='active' and s.text is not null",
    ))?;
    let adopted: Vec<(String, String, String, String)> = db(db(fts_stmt
        .query_map([&v.turn], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
        }))?
    .collect())?;
    drop(fts_stmt);
    for (inst, kind, id, text) in adopted {
        super::memory_infra::sync_memory_fts_in_tx(tx, &inst, &kind, &id, &text)?;
    }
    Ok(())
}

/// Persist validated proposals emitted by `Role::Relation` (replaces P3 hardcoded speaker regex).
/// Each proposal is verified against the active `memory_sources` row for its message in this turn.
pub(super) fn persist_adopted_relations(
    tx: &Transaction,
    v: &TurnView,
    relations: &[silian_kernel::AdoptedRelation],
    now: i64,
) -> Result<(), Error> {
    for rel in relations {
        let row: Option<(String, i64)> = db(tx
            .query_row(
                "select s.instance,s.rev from memory_sources s
                 join events e on e.message_id=s.id
                 join inbox i on i.input_id=e.input_id
                 join turn_inputs t on t.input=e.input_id
                 where t.turn=?1 and s.id=?2 and s.instance=i.instance and s.kind='message' and s.state='active'",
                params![v.turn, rel.message_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional())?;
        let Some((inst, rev)) = row else {
            continue;
        };
        let attr = Attribution::parse(&rel.attribution);
        db(tx.execute(
            "insert or ignore into memory_relations values(?1,'message',?2,?3,?4,?5,?6,?7,?8)",
            params![
                inst,
                rel.message_id,
                rev,
                rel.subject,
                rel.predicate,
                rel.object,
                rel.asserted_by,
                attr.as_str(),
            ],
        ))?;
        super::memory_infra::upsert_relation_graph_in_tx(
            tx,
            &inst,
            "message",
            &rel.message_id,
            rev,
            &rel.subject,
            &rel.predicate,
            &rel.object,
            now,
        )?;
    }
    Ok(())
}

impl Membership for Store {
    fn verify(
        &self,
        actor: &ActorId,
        group: &ConversationId,
        now: i64,
    ) -> Result<Option<MembershipProof>, MembershipError> {
        if let Some(verifier) = &self.membership {
            return verifier.verify(actor, group, now);
        }
        let (row, route_info) = {
            let c = self.db.lock().map_err(|_| MembershipError::Unavailable)?;
            let row: Option<(i64, Option<i64>)> = c
                .query_row(
                    "select c.audience_version,m.until from members m
                     join conversations c on c.id=m.conversation
                     where c.kind='group' and c.id=?1 and m.actor=?2
                     and m.since<=?3 and (m.until is null or m.until>?3)
                     order by m.since desc limit 1",
                    params![group.0, actor.0, now],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()
                .map_err(|_| MembershipError::Unavailable)?;
            let route_info: Option<(String, String, String)> = c
                .query_row(
                    "select channel_kind,route_instance,self_id from conversation_routes where conversation=?1",
                    [&group.0],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .optional()
                .map_err(|_| MembershipError::Unavailable)?;
            (row, route_info)
        };
        let platform = match route_info {
            Some((ck, ri, sid)) if ck == "onebot" => {
                if self.group_sync_valid(&group.0).is_none() {
                    return Err(MembershipError::Unavailable);
                }
                format!("onebot:{ri}:{sid}")
            }
            _ => "local:dev".into(),
        };
        Ok(row.map(|(epoch, until)| MembershipProof {
            actor: actor.clone(),
            platform,
            group: group.clone(),
            epoch: epoch.max(0) as u64,
            valid_until: until.unwrap_or(i64::MAX),
        }))
    }
}

impl Store {
    pub(super) fn verify_candidate_groups(
        &self,
        actor: &ActorId,
        platform: &str,
        groups: &[ConversationId],
        now: i64,
    ) -> Vec<MembershipProof> {
        let mut proofs = Vec::new();
        for g in groups {
            if let Ok(Some(proof)) = self.verify(actor, g, now)
                && proof.actor == *actor
                && proof.platform == platform
                && proof.group == *g
                && now < proof.valid_until
            {
                proofs.push(proof);
            }
        }
        proofs.sort_by(|a, b| a.group.0.cmp(&b.group.0));
        proofs
    }

    pub fn reindex_memory(&self, embedder: &dyn Embedder) -> Result<usize, Error> {
        let batch_size = self.memory_config().embed_batch_size;
        self.reindex_memory_resumable(embedder, batch_size, false, 0)
    }

    pub fn cache_len(&self) -> usize {
        self.cache.lock().map(|c| c.entries.len()).unwrap_or(0)
    }

    /// List active `memory_sources` missing a binary vector for the current embedding `fingerprint`.
    pub fn list_unindexed_memory_sources(
        &self,
        fingerprint: &str,
        allows_private: bool,
        limit: usize,
    ) -> Result<Vec<(SourceRef, String, String)>, Error> {
        let c = self.db.lock().map_err(|_| Error::Unavailable)?;
        let lim = i64::try_from(limit.clamp(1, 64)).unwrap_or(16);
        let mut stmt = db(c.prepare(
            "select s.instance, s.kind, s.id, s.rev, s.scope, s.text
             from memory_sources s
             left join memory_meta mm on mm.instance=s.instance and mm.kind=s.kind and mm.id=s.id
             left join memory_vectors v
               on v.instance=s.instance and v.kind=s.kind and v.id=s.id and v.rev=s.rev and v.model=?1 and v.vec_blob is not null
             where s.state='active' and s.text is not null and length(trim(s.text))>0
               and coalesce(mm.status,'active')='active'
               and v.id is null
               and (?2 = 1 or s.scope not in ('private','original_private'))
             order by s.known_at asc, s.rowid asc
             limit ?3",
        ))?;
        let rows = db(db(stmt.query_map(
            params![fingerprint, i64::from(allows_private), lim],
            |r| {
                let rev: i64 = r.get(3)?;
                Ok((
                    SourceRef {
                        key: SourceKey {
                            instance: r.get(0)?,
                            kind: r.get(1)?,
                            id: r.get(2)?,
                        },
                        rev: rev.max(0) as u64,
                    },
                    r.get::<_, String>(4)?,
                    r.get::<_, String>(5)?,
                ))
            },
        ))?
        .collect())?;
        Ok(rows)
    }

    /// Persist a newly computed embedding vector ONLY if the target source revision is still active.
    /// Stores packed little-endian `f32` bytes in `vec_blob`.
    pub fn save_memory_vector(
        &self,
        source: &SourceRef,
        fingerprint: &str,
        dim: usize,
        vector: &[f32],
    ) -> Result<usize, Error> {
        let rev = i64::try_from(source.rev).map_err(|_| Error::Invalid)?;
        self.write(|tx| {
            super::memory_infra::write_vector_in_tx(
                tx,
                &source.key.instance,
                &source.key.kind,
                &source.key.id,
                rev,
                fingerprint,
                dim,
                vector,
            )
        })
    }

    /// Remove vectors whose underlying `memory_sources` row is deleted, missing, archived/expired, or at a newer revision.
    pub fn prune_stale_memory_vectors(&self) -> Result<usize, Error> {
        self.write(|tx| {
            db(tx.execute(
                "delete from memory_vectors
                 where not exists(
                     select 1 from memory_sources s
                     left join memory_meta mm on mm.instance=s.instance and mm.kind=s.kind and mm.id=s.id
                     where s.instance=memory_vectors.instance
                       and s.kind=memory_vectors.kind
                       and s.id=memory_vectors.id
                       and s.rev=memory_vectors.rev
                       and s.state='active'
                       and coalesce(mm.status,'active')='active'
                 )",
                [],
            ))
        })
    }

    /// Find a same-audience active message window eligible for background automatic summary consolidation.
    /// Returns `(instance, audience_kind, speaker_actor, SummaryPlan)`.
    pub fn find_auto_summary_candidate(
        &self,
        min_rounds: usize,
        allows_private: bool,
    ) -> Result<Option<(String, String, String, SummaryPlan)>, Error> {
        let cfg = self.memory_config();
        self.find_auto_summary_candidate_windowed(
            min_rounds,
            cfg.summarize_idle_gap_ms,
            cfg.summarize_split_by_day,
            allows_private,
        )
    }

    /// Atomically commit an internal background summary consolidation (zero outbound delivery actions).
    pub fn commit_auto_summary(
        &self,
        instance: &str,
        audience_kind: &str,
        speaker: &str,
        plan: &SummaryPlan,
        summary_text: &str,
        now: i64,
    ) -> Result<bool, Error> {
        self.commit_auto_summary_with_atoms(
            instance,
            audience_kind,
            speaker,
            plan,
            summary_text,
            &[],
            &[],
            now,
        )
    }
}

fn read_revs(c: &Connection) -> Result<(u64, u64), MemoryError> {
    let policy_rev: i64 = c
        .query_row(
            "select coalesce((select rev from memory_policy_epoch where id=1),0)",
            [],
            |r| r.get(0),
        )
        .map_err(|_| MemoryError::Unavailable)?;
    let memory_rev: i64 = c
        .query_row("select basis from revisions where id=1", [], |r| r.get(0))
        .map_err(|_| MemoryError::Unavailable)?;
    Ok((policy_rev.max(0) as u64, memory_rev.max(0) as u64))
}

impl MemoryStore for Store {
    fn select(
        &self,
        reader: &Reader,
        query: &Query,
        limit: usize,
    ) -> Result<Selection, MemoryError> {
        let (policy_rev, memory_rev, personal, resolved_person, candidate_groups, valid_until) = {
            let c = self.db.lock().map_err(|_| MemoryError::Unavailable)?;
            let is_member: bool = c
                .query_row(
                    "select exists(select 1 from members where actor=?1 and conversation=?2 and since<=?3 and (until is null or until>?3))",
                    params![reader.actor.0, reader.conversation.0, reader.at],
                    |r| r.get(0),
                )
                .map_err(|_| MemoryError::Unavailable)?;
            if !is_member {
                return match query {
                    Query::ById(_) => Err(MemoryError::Missing),
                    _ => {
                        let (pr, mr) = read_revs(&c)?;
                        Ok(Selection {
                            basis: Basis {
                                term: self.term,
                                policy_rev: pr,
                                memory_rev: mr,
                                groups: Vec::new(),
                            },
                            hits: Vec::new(),
                        })
                    }
                };
            }
            let (pr, mr) = read_revs(&c)?;
            let kind: String = c
                .query_row(
                    "select kind from conversations where id=?",
                    [&reader.conversation.0],
                    |r| r.get(0),
                )
                .map_err(|_| MemoryError::Missing)?;
            let member_count: i64 = c
                .query_row(
                    "select count(distinct actor) from members where conversation=?1 and since<=?2 and (until is null or until>?2)",
                    params![reader.conversation.0, reader.at],
                    |r| r.get(0),
                )
                .map_err(|_| MemoryError::Unavailable)?;
            let personal = kind == "private" && member_count == 1;
            let bound_person: String = c
                .query_row(
                    "select coalesce((select person from memory_bindings where actor=?1),'person:'||?1)",
                    [&reader.actor.0],
                    |r| r.get(0),
                )
                .map_err(|_| MemoryError::Unavailable)?;
            let groups: Vec<ConversationId> = if personal {
                let mut stmt = c
                    .prepare("select id from conversations where kind='group' order by id")
                    .map_err(|_| MemoryError::Unavailable)?;
                stmt.query_map([], |r| Ok(ConversationId(r.get(0)?)))
                    .map_err(|_| MemoryError::Unavailable)?
                    .collect::<Result<Vec<_>, _>>()
                    .map_err(|_| MemoryError::Unavailable)?
            } else {
                Vec::new()
            };
            let valid_until: Option<i64> = c
                .query_row(
                    "select min(boundary) from (
                        select since as boundary from members where since>?1
                        union all select until from members where until>?1
                        union all select valid_from from memory_times where valid_from>?1
                        union all select valid_until from memory_times where valid_until>?1
                    )",
                    [reader.at],
                    |r| r.get(0),
                )
                .map_err(|_| MemoryError::Unavailable)?;
            (
                pr,
                mr,
                personal,
                if personal { Some(bound_person) } else { None },
                groups,
                valid_until,
            )
        };

        let proofs = self.verify_candidate_groups(
            &reader.actor,
            &reader.platform,
            &candidate_groups,
            reader.at,
        );
        let group_epochs: Vec<(String, u64)> = proofs
            .iter()
            .map(|p| (p.group.0.clone(), p.epoch))
            .collect();
        let query_tag = match query {
            Query::Text(q) => format!("text:{q}"),
            Query::ById(k) => format!("id:{}:{}:{}", k.instance, k.kind, k.id),
            Query::PersonCard(n) => format!("card:{n}"),
            Query::Neighbors(n) => format!("neighbors:{n}"),
        };
        let cache_key = CacheKey {
            actor: reader.actor.0.clone(),
            person: resolved_person.clone(),
            conversation: reader.conversation.0.clone(),
            platform: reader.platform.clone(),
            purpose: purpose_code(reader.purpose),
            route: reader.route.clone(),
            policy_rev,
            memory_rev,
            group_epochs,
            query_tag,
            limit,
        };
        if let Ok(cache) = self.cache.lock()
            && let Some(hit) = cache.get(&cache_key, reader.at)
        {
            let c = self.db.lock().map_err(|_| MemoryError::Unavailable)?;
            let (cur_pr, cur_mr) = read_revs(&c)?;
            if cur_pr == policy_rev && cur_mr == memory_rev {
                return Ok(hit);
            }
        }

        let mut conn = self.db.lock().map_err(|_| MemoryError::Unavailable)?;
        let tx = conn.transaction().map_err(|_| MemoryError::Unavailable)?;
        let (cur_pr, cur_mr) = read_revs(&tx)?;
        if cur_pr != policy_rev || cur_mr != memory_rev {
            return Err(MemoryError::Stale);
        }
        let recall_rooms = reader.recall_rooms(personal, &proofs);
        let rooms_json = serde_json::to_string(&recall_rooms).map_err(|_| MemoryError::Invalid)?;

        let hits: Vec<Hit> = match query {
            Query::ById(key) => {
                let mut found = select_by_key(
                    &tx,
                    &rooms_json,
                    &reader.conversation.0,
                    reader.at,
                    Some(key),
                )
                .map_err(|_| MemoryError::Unavailable)?;
                let Some(fact) = found.pop() else {
                    return Err(MemoryError::Missing);
                };
                let leaves =
                    expand_leaves(&tx, &fact.source).map_err(|_| MemoryError::Unavailable)?;
                vec![Hit {
                    source: fact.source,
                    basis_sources: leaves,
                    text: fact.text,
                }]
            }
            Query::Text(q) => {
                let facts =
                    select_by_key(&tx, &rooms_json, &reader.conversation.0, reader.at, None)
                        .map_err(|_| MemoryError::Unavailable)?;
                let items: Vec<RankItem<'_>> = facts
                    .iter()
                    .map(|f| RankItem::basic(&f.source.key, &f.text, f.known_at, None))
                    .collect();
                let ranked = if q.trim().is_empty() {
                    facts
                        .iter()
                        .enumerate()
                        .take(limit)
                        .map(|(i, _)| (i, 1.0))
                        .collect()
                } else {
                    rank_candidates(q, None, &items, reader.at, limit)
                };
                let mut out = Vec::with_capacity(ranked.len());
                for (idx, _) in ranked {
                    let Some(f) = facts.get(idx) else {
                        continue;
                    };
                    let leaves =
                        expand_leaves(&tx, &f.source).map_err(|_| MemoryError::Unavailable)?;
                    out.push(Hit {
                        source: f.source.clone(),
                        basis_sources: leaves,
                        text: f.text.clone(),
                    });
                }
                out
            }
            Query::PersonCard(name) | Query::Neighbors(name) => {
                let facts =
                    select_by_key(&tx, &rooms_json, &reader.conversation.0, reader.at, None)
                        .map_err(|_| MemoryError::Unavailable)?;
                let sources: Vec<SourceRef> = facts.iter().map(|f| f.source.clone()).collect();
                let (synonyms, _) = resolve_person_synonyms_in_tx(
                    &tx,
                    (!personal).then_some(reader.conversation.0.as_str()),
                    name,
                )
                .map_err(|_| MemoryError::Unavailable)?;
                let rels = query_relations_for_sources_by_names(&tx, &sources, &synonyms)
                    .map_err(|_| MemoryError::Unavailable)?;
                rels.into_iter()
                    .take(limit)
                    .map(|(who, subj, pred, obj, attr, src)| Hit {
                        basis_sources: vec![src.clone()],
                        source: src,
                        text: format!("{who}说：{subj}→{obj}（{pred}，{}）", attr.label_zh()),
                    })
                    .collect()
            }
        };

        let selection = Selection {
            basis: Basis {
                term: self.term,
                policy_rev,
                memory_rev,
                groups: proofs,
            },
            hits,
        };
        drop(tx);
        drop(conn);
        let still_fresh = {
            let c = self.db.lock().map_err(|_| MemoryError::Unavailable)?;
            read_revs(&c).is_ok_and(|(pr, mr)| pr == policy_rev && mr == memory_rev)
        };
        if still_fresh && let Ok(mut cache) = self.cache.lock() {
            let proof_until = selection.basis.groups.iter().map(|p| p.valid_until).min();
            let combined_until = match (valid_until, proof_until) {
                (Some(a), Some(b)) => Some(a.min(b)),
                (Some(a), None) => Some(a),
                (None, Some(b)) => Some(b),
                (None, None) => None,
            };
            cache.insert(cache_key, selection.clone(), combined_until);
        }
        Ok(selection)
    }

    fn apply(
        &self,
        reader: &Reader,
        basis: &WriteBasis,
        op_id: &str,
        source: &SourceRef,
        change: Change,
    ) -> Result<SourceRef, MemoryError> {
        if op_id.trim().is_empty() {
            return Err(MemoryError::Invalid);
        }
        if self.term != basis.read.term {
            return Err(MemoryError::LostTerm);
        }
        let op_digest = silian_memory::sha256_hex(format!("{:?}:{:?}", source, change).as_bytes());
        let result = self.write(|tx| {
            if let Some((stored_target, stored_rev, stored_digest)) = db(tx
                .query_row(
                    "select target,rev,digest from memory_operations where op=?",
                    [op_id],
                    |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?, r.get::<_, String>(2)?)),
                )
                .optional())?
            {
                if stored_digest != op_digest {
                    return Ok(Err(MemoryError::Conflict));
                }
                return Ok(Ok(SourceRef {
                    key: SourceKey {
                        instance: source.key.instance.clone(),
                        kind: source.key.kind.clone(),
                        id: stored_target,
                    },
                    rev: stored_rev.max(0) as u64,
                }));
            }
            let (cur_pr, cur_mr) = match read_revs(tx) {
                Ok(v) => v,
                Err(e) => return Ok(Err(e)),
            };
            if cur_pr != basis.read.policy_rev || cur_mr != basis.read.memory_rev {
                return Ok(Err(MemoryError::Stale));
            }
            match change {
                Change::Correct(new_text) => {
                    if new_text.trim().is_empty() {
                        return Ok(Err(MemoryError::Invalid));
                    }
                    let expected_rev = match i64::try_from(source.rev) {
                        Ok(r) => r,
                        Err(_) => return Ok(Err(MemoryError::Invalid)),
                    };
                    let cur: Option<(i64, String, String, String)> = db(tx
                        .query_row(
                            "select rev,state,room,coalesce(speaker,'') from memory_sources
                             where instance=?1 and kind=?2 and id=?3",
                            params![source.key.instance, source.key.kind, source.key.id],
                            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
                        )
                        .optional())?;
                    let Some((cur_rev, state, room, speaker)) = cur else {
                        return Ok(Err(MemoryError::Missing));
                    };
                    if state != "active" || room != reader.conversation.0 || speaker != reader.actor.0
                    {
                        return Ok(Err(MemoryError::Missing));
                    }
                    if cur_rev != expected_rev {
                        return Ok(Err(MemoryError::Conflict));
                    }
                    let next_rev = cur_rev + 1;
                    db(tx.execute(
                        "update memory_sources set rev=?1,text=?2 where instance=?3 and kind=?4 and id=?5 and rev=?6",
                        params![
                            next_rev,
                            new_text,
                            source.key.instance,
                            source.key.kind,
                            source.key.id,
                            cur_rev
                        ],
                    ))?;
                    db(tx.execute(
                        "delete from memory_vectors where instance=?1 and kind=?2 and id=?3",
                        params![source.key.instance, source.key.kind, source.key.id],
                    ))?;
                    super::memory_infra::sync_memory_fts_in_tx(
                        tx,
                        &source.key.instance,
                        &source.key.kind,
                        &source.key.id,
                        &new_text,
                    )?;
                    db(tx.execute(
                        "insert or replace into memory_revisions values(?,?,?,?,?,null,?)",
                        params![
                            source.key.instance,
                            source.key.kind,
                            source.key.id,
                            next_rev,
                            new_text,
                            reader.at
                        ],
                    ))?;
                    db(tx.execute(
                        "insert into memory_operations values(?,null,'correct',?,?,?,0)",
                        params![op_id, source.key.id, next_rev, op_digest],
                    ))?;
                    Ok(Ok(SourceRef {
                        key: source.key.clone(),
                        rev: next_rev as u64,
                    }))
                }
                Change::Forget => {
                    let cur: Option<(i64, String, String, Option<String>, String)> = db(tx
                        .query_row(
                            "select rev,state,room,person,coalesce(speaker,'') from memory_sources
                             where instance=?1 and kind=?2 and id=?3",
                            params![source.key.instance, source.key.kind, source.key.id],
                            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
                        )
                        .optional())?;
                    let Some((cur_rev, state, room, person, speaker)) = cur else {
                        return Ok(Err(MemoryError::Missing));
                    };
                    if state != "active" || room != reader.conversation.0 || speaker != reader.actor.0
                    {
                        return Ok(Err(MemoryError::Missing));
                    }
                    let next_rev = cur_rev + 1;
                    db(tx.execute(
                        "update memory_sources set rev=?1,state='deleted',text=null where instance=?2 and kind=?3 and id=?4",
                        params![next_rev, source.key.instance, source.key.kind, source.key.id],
                    ))?;
                    super::memory_infra::cleanup_forgotten_source_derived_in_tx(
                        tx,
                        &source.key.instance,
                        &source.key.kind,
                        &source.key.id,
                    )?;
                    db(tx.execute(
                        "update memory_revisions set text=null where instance=?1 and kind=?2 and id=?3",
                        params![source.key.instance, source.key.kind, source.key.id],
                    ))?;
                    if source.key.kind == "message" {
                        db(tx.execute(
                            "update platform_messages set segments_json=null where message_id=?1",
                            [&source.key.id],
                        ))?;
                        db(tx.execute(
                            "update message_replies set status='unexpandable',target_message_id=null where target_message_id=?1",
                            [&source.key.id],
                        ))?;
                    }
                    let mut wm = bump_watermark(tx, &format!("room:{room}"))?;
                    if let Some(p) = person {
                        wm = wm.max(bump_watermark(tx, &p)?);
                    }
                    db(tx.execute(
                        "insert into memory_operations values(?,null,'forget',?,?,?,?)",
                        params![op_id, source.key.id, next_rev, op_digest, wm],
                    ))?;
                    Ok(Ok(SourceRef {
                        key: source.key.clone(),
                        rev: next_rev as u64,
                    }))
                }
                Change::Adopt {
                    item,
                    scope,
                    inputs,
                } => {
                    let (scope_str, room, person) = match &scope {
                        Scope::Private(p) => {
                            ("private", reader.conversation.0.clone(), Some(p.clone()))
                        }
                        Scope::OriginalPrivate(p, c) => {
                            ("original_private", c.0.clone(), Some(p.clone()))
                        }
                        Scope::Group(g) => ("group", g.0.clone(), reader.person.clone()),
                    };
                    for leaf in &inputs {
                        let lrev = match i64::try_from(leaf.rev) {
                            Ok(r) => r,
                            Err(_) => return Ok(Err(MemoryError::Invalid)),
                        };
                        let ok: bool = db(tx.query_row(
                            "select exists(select 1 from memory_sources where instance=?1 and kind=?2 and id=?3 and rev=?4 and state='active' and room=?5 and scope=?6)",
                            params![leaf.key.instance, leaf.key.kind, leaf.key.id, lrev, room, scope_str],
                            |r| r.get(0),
                        ))?;
                        if !ok {
                            return Ok(Err(MemoryError::Invalid));
                        }
                    }
                    let rev = match i64::try_from(source.rev.max(1)) {
                        Ok(r) => r,
                        Err(_) => return Ok(Err(MemoryError::Invalid)),
                    };
                    match item {
                        Material::Atom { text } => {
                            db(tx.execute(
                                "insert into memory_sources values(?,?,?,?,?,?,?,?,?,'active',?)
                                 on conflict(instance,kind,id) do nothing",
                                params![
                                    source.key.instance,
                                    source.key.kind,
                                    source.key.id,
                                    rev,
                                    scope_str,
                                    room,
                                    reader.actor.0,
                                    person,
                                    reader.at,
                                    text
                                ],
                            ))?;
                            super::memory_infra::sync_memory_fts_in_tx(
                                tx,
                                &source.key.instance,
                                &source.key.kind,
                                &source.key.id,
                                &text,
                            )?;
                        }
                        Material::Summary {
                            text,
                            conversation,
                            first_seq,
                            last_seq,
                        } => {
                            if conversation.0 != room || inputs.is_empty() {
                                return Ok(Err(MemoryError::Invalid));
                            }
                            db(tx.execute(
                                "insert or ignore into memory_sources values(?,?,?,?,?,?,?,?,?,'active',?)",
                                params![
                                    source.key.instance,
                                    source.key.kind,
                                    source.key.id,
                                    rev,
                                    scope_str,
                                    room,
                                    reader.actor.0,
                                    person,
                                    reader.at,
                                    text
                                ],
                            ))?;
                            db(tx.execute(
                                "insert or ignore into memory_summaries values(?,?,?,?,?)",
                                params![source.key.id, room, first_seq, last_seq, text],
                            ))?;
                            for leaf in &inputs {
                                let lrev = i64::try_from(leaf.rev).unwrap_or(1);
                                db(tx.execute(
                                    "insert or ignore into memory_leaves values(?,?,?,?,?)",
                                    params![source.key.id, leaf.key.instance, leaf.key.kind, leaf.key.id, lrev],
                                ))?;
                            }
                            super::memory_infra::sync_memory_fts_in_tx(
                                tx,
                                &source.key.instance,
                                &source.key.kind,
                                &source.key.id,
                                &text,
                            )?;
                        }
                        Material::Relation {
                            from,
                            predicate,
                            to,
                            asserted_by,
                            kind,
                        } => {
                            db(tx.execute(
                                "insert or ignore into memory_relations values(?,?,?,?,?,?,?,?,?)",
                                params![
                                    source.key.instance,
                                    source.key.kind,
                                    source.key.id,
                                    rev,
                                    from,
                                    predicate,
                                    to,
                                    asserted_by.0,
                                    kind.as_str()
                                ],
                            ))?;
                            super::memory_infra::upsert_relation_graph_in_tx(
                                tx,
                                &source.key.instance,
                                &source.key.kind,
                                &source.key.id,
                                rev,
                                &from,
                                &predicate,
                                &to,
                                reader.at,
                            )?;
                        }
                    }
                    for leaf in &inputs {
                        let lrev = i64::try_from(leaf.rev).unwrap_or(1);
                        db(tx.execute(
                            "insert or ignore into memory_supports values(?,?,?,?,?,?,?,?)",
                            params![
                                source.key.instance,
                                source.key.kind,
                                source.key.id,
                                rev,
                                leaf.key.instance,
                                leaf.key.kind,
                                leaf.key.id,
                                lrev
                            ],
                        ))?;
                    }
                    db(tx.execute(
                        "insert into memory_operations values(?,null,'adopt',?,?,?,0)",
                        params![op_id, source.key.id, rev, op_digest],
                    ))?;
                    Ok(Ok(SourceRef {
                        key: source.key.clone(),
                        rev: rev as u64,
                    }))
                }
            }
        });
        match result {
            Ok(inner) => inner,
            Err(Error::Conflict) => Err(MemoryError::Conflict),
            Err(Error::Invalid) => Err(MemoryError::Invalid),
            Err(Error::Missing) => Err(MemoryError::Missing),
            Err(_) => Err(MemoryError::Unavailable),
        }
    }
}
