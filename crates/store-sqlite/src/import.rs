use super::*;
use serde::Deserialize;
use serde_json::Value;
use std::collections::BTreeMap;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Header {
    format: u32,
    instance: String,
    dataset: String,
    snapshot: String,
    from: i64,
    to: i64,
    delete_through: i64,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Row {
    pos: i64,
    kind: String,
    id: String,
    rev: i64,
    state: String,
    scope: Option<String>,
    conversation: Option<String>,
    subject_person: Option<String>,
    known_at: Option<i64>,
    text: Option<String>,
    #[serde(default)]
    derived_from: Vec<silian_memory::SourceRef>,
    #[serde(default)]
    derived_from_truncated: bool,
    occurred_at: Option<i64>,
    valid_from: Option<i64>,
    valid_until: Option<i64>,
    #[serde(rename = "reason")]
    _reason: Option<String>,
}

fn current_watermark(tx: &Transaction, domain: &str) -> Result<i64, Error> {
    Ok(db(tx
        .query_row(
            "select watermark from memory_delete_watermarks where domain=?",
            [domain],
            |r| r.get::<_, i64>(0),
        )
        .optional())?
    .unwrap_or(0))
}

fn resolve_pending_derived(tx: &Transaction, instance: &str) -> Result<(), Error> {
    let mut stmt = db(tx.prepare(
        "select kind,id,rev,scope,room,person from memory_sources
         where instance=?1 and state='quarantined' and text is not null
         and exists(select 1 from memory_supports d where d.instance=?1 and d.kind=memory_sources.kind and d.id=memory_sources.id and d.rev=memory_sources.rev)",
    ))?;
    let pending: Vec<(String, String, i64, String, String, Option<String>)> = db(db(stmt
        .query_map([instance], |r| {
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
    for (kind, id, rev, scope, room, person) in pending {
        let all_leaves_valid: bool = db(tx.query_row(
            "select not exists(
                select 1 from memory_supports d
                left join memory_sources s
                  on s.instance=d.leaf_instance and s.kind=d.leaf_kind and s.id=d.leaf_id
                where d.instance=?1 and d.kind=?2 and d.id=?3 and d.rev=?4
                  and (s.rev is null or s.rev<>d.leaf_rev or s.state<>'active'
                       or s.room<>?5 or s.scope<>?6
                       or (s.scope<>'group' and s.person is not ?7)
                       or exists(select 1 from memory_supports ld where ld.instance=s.instance and ld.kind=s.kind and ld.id=s.id and ld.rev=s.rev))
            )",
            params![instance, kind, id, rev, room, scope, person],
            |r| r.get(0),
        ))?;
        if all_leaves_valid {
            db(tx.execute(
                "update memory_sources set state='active' where instance=? and kind=? and id=? and rev=?",
                params![instance, kind, id, rev],
            ))?;
            if let Some(txt) = db(tx
                .query_row(
                    "select text from memory_sources where instance=?1 and kind=?2 and id=?3 and state='active'",
                    params![instance, kind, id],
                    |r| r.get::<_, Option<String>>(0),
                )
                .optional())?
                .flatten()
            {
                super::memory_infra::sync_memory_fts_in_tx(tx, instance, &kind, &id, &txt)?;
            }
        }
    }
    Ok(())
}

impl Store {
    /// The operator pins each verified export outside the export itself.
    pub fn import_memory(dir: &Path, path: &Path) -> Result<String, Box<dyn std::error::Error>> {
        let bytes = std::fs::read(path)?;
        let digest = silian_memory::sha256_hex(&bytes);
        let approved: BTreeMap<String, String> =
            serde_json::from_slice(&std::fs::read(dir.join("memory-import-trust.json"))?)?;
        let mut lines = std::str::from_utf8(&bytes)?.lines();
        let h: Header = serde_json::from_str(lines.next().ok_or("missing manifest")?)?;
        if h.format != 1
            || h.instance.trim().is_empty()
            || h.dataset.trim().is_empty()
            || h.snapshot.trim().is_empty()
            || h.instance == "local:dev"
            || h.from < 0
            || h.to < h.from
            || !(0..=h.to).contains(&h.delete_through)
        {
            return Err("invalid partition manifest".into());
        }
        if approved.get(&digest) != Some(&h.instance) {
            return Err("export digest or instance is not approved".into());
        }
        let rows = lines
            .map(serde_json::from_str::<Value>)
            .collect::<Result<Vec<_>, _>>()?;
        if i64::try_from(rows.len())? != h.to - h.from {
            return Err("page length mismatch".into());
        }
        let store = Self::open(dir)?;
        let result = store.write(|tx| {
            let previous = db(tx
                .query_row(
                    "select snapshot,cursor,delete_through from memory_imports where instance=? and dataset=?",
                    params![h.instance, h.dataset],
                    |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?, r.get::<_, i64>(2)?)),
                )
                .optional())?;
            let (snapshot, cursor, deleted) = previous.unwrap_or((h.snapshot.clone(), 0, 0));
            if snapshot != h.snapshot
                || h.from > cursor
                || (h.to > cursor && h.delete_through < deleted)
            {
                return Err(Error::Conflict);
            }
            let mut counts = [0u64; 5];
            for (i, value) in rows.iter().enumerate() {
                let row: Row = serde_json::from_value(value.clone()).map_err(|_| Error::Invalid)?;
                if row.pos != h.from + i as i64 + 1
                    || row.rev <= 0
                    || row.id.trim().is_empty()
                    || row.kind.trim().is_empty()
                {
                    return Err(Error::Invalid);
                }
                let fingerprint =
                    |v: &Value| silian_memory::sha256_hex(v.to_string().as_bytes());
                let hash = fingerprint(value);
                if row.pos <= cursor {
                    let stored: String = db(tx.query_row(
                        "select digest from memory_positions where instance=? and dataset=? and pos=?",
                        params![h.instance, h.dataset, row.pos],
                        |r| r.get(0),
                    ))?;
                    if stored != hash {
                        return Err(Error::Conflict);
                    }
                    counts[1] += 1;
                    continue;
                }
                db(tx.execute(
                    "insert into memory_positions values(?,?,?,?)",
                    params![h.instance, h.dataset, row.pos, hash],
                ))?;
                let mut material = value.clone();
                material.as_object_mut().ok_or(Error::Invalid)?.remove("pos");
                let hash = fingerprint(&material);
                let key = params![h.instance, row.kind, row.id, row.rev];
                let seen = db(tx
                    .query_row(
                        "select digest from memory_versions where instance=? and kind=? and id=? and rev=?",
                        key,
                        |r| r.get::<_, String>(0),
                    )
                    .optional())?;
                if let Some(old) = seen {
                    if old != hash {
                        return Err(Error::Conflict);
                    }
                    counts[1] += 1;
                    continue;
                }
                db(tx.execute(
                    "insert into memory_versions values(?,?,?,?,?)",
                    params![h.instance, row.kind, row.id, row.rev, hash],
                ))?;
                let previous = db(tx
                    .query_row(
                        "select rev,state from memory_sources where instance=? and kind=? and id=?",
                        params![h.instance, row.kind, row.id],
                        |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)),
                    )
                    .optional())?;
                if previous.is_some_and(|(rev, state)| rev >= row.rev || state == "deleted") {
                    counts[2] += 1;
                    continue;
                }
                let room = row.conversation.as_deref().unwrap_or("");
                let scope = row.scope.as_deref().unwrap_or("");
                let person_ok = match scope {
                    "group" => row
                        .subject_person
                        .as_ref()
                        .is_none_or(|p| p.starts_with("person:") && p.len() > 7),
                    "private" | "original_private" => row
                        .subject_person
                        .as_ref()
                        .is_some_and(|p| p.starts_with("person:") && p.len() > 7),
                    _ => false,
                };
                let room_proven: bool = db(tx.query_row(
                    "select exists(select 1 from conversations c where id=?1 and kind=case when ?2='original_private' then 'private' else ?2 end and
                    (kind='group' or (kind='private' and exists(select 1 from members m where m.conversation=c.id
                    and coalesce((select person from memory_bindings where actor=m.actor),'person:'||m.actor)=?3 and m.until is null))))",
                    params![room, scope, row.subject_person],
                    |r| r.get(0),
                ))?;
                let base_proven = room_proven
                    && person_ok
                    && !matches!((row.valid_from, row.valid_until), (Some(a), Some(b)) if a >= b);

                let mut leaves_proven = true;
                for leaf in &row.derived_from {
                    let leaf_rev = i64::try_from(leaf.rev).map_err(|_| Error::Invalid)?;
                    leaves_proven &= db(tx.query_row(
                        "select exists(select 1 from memory_sources s where s.instance=?1 and s.kind=?2 and s.id=?3 and s.rev=?4 and s.state='active' and s.room=?5 and s.scope=?6 and (s.scope='group' or s.person=?7)
                            and not exists(select 1 from memory_supports d where d.instance=s.instance and d.kind=s.kind and d.id=s.id and d.rev=s.rev))",
                        params![
                            leaf.key.instance,
                            leaf.key.kind,
                            leaf.key.id,
                            leaf_rev,
                            room,
                            scope,
                            row.subject_person
                        ],
                        |r| r.get::<_, bool>(0),
                    ))?;
                }
                let can_hold_for_cross_page =
                    base_proven && !row.derived_from.is_empty() && !leaves_proven && row.known_at.is_some() && row.text.is_some();

                let (state, index, stored_text) = match row.state.as_str() {
                    "deleted" if row.pos <= h.delete_through => ("deleted", 3, None),
                    "active"
                        if base_proven
                            && leaves_proven
                            && row.known_at.is_some()
                            && row.text.is_some() =>
                    {
                        ("active", 0, row.text.clone())
                    }
                    "active" if can_hold_for_cross_page => ("quarantined", 4, row.text.clone()),
                    "active" => ("quarantined", 4, None),
                    _ => return Err(Error::Invalid),
                };
                if let Some(slot) = counts.get_mut(index) {
                    *slot += 1;
                }
                db(tx.execute(
                    "insert into memory_sources values(?,?,?,?,?,?,null,?,?,?,?)
                    on conflict(instance,kind,id) do update set rev=excluded.rev,scope=excluded.scope,room=excluded.room,person=excluded.person,known_at=excluded.known_at,state=excluded.state,text=excluded.text",
                    params![
                        h.instance,
                        row.kind,
                        row.id,
                        row.rev,
                        scope,
                        room,
                        row.subject_person,
                        row.known_at.unwrap_or(0),
                        state,
                        stored_text
                    ],
                ))?;
                if state == "active" {
                    if let Some(txt) = stored_text.as_deref() {
                        super::memory_infra::sync_memory_fts_in_tx(
                            tx,
                            &h.instance,
                            &row.kind,
                            &row.id,
                            txt,
                        )?;
                    }
                } else if state == "deleted" {
                    super::memory_infra::cleanup_forgotten_source_derived_in_tx(
                        tx,
                        &h.instance,
                        &row.kind,
                        &row.id,
                    )?;
                }
                db(tx.execute(
                    "insert into memory_times values(?,?,?,?,?,?) on conflict(instance,kind,id) do update set occurred_at=excluded.occurred_at,valid_from=excluded.valid_from,valid_until=excluded.valid_until",
                    params![
                        h.instance,
                        row.kind,
                        row.id,
                        row.occurred_at,
                        row.valid_from,
                        row.valid_until
                    ],
                ))?;
                for leaf in &row.derived_from {
                    let leaf_rev = i64::try_from(leaf.rev).map_err(|_| Error::Invalid)?;
                    db(tx.execute(
                        "insert or replace into memory_supports values(?,?,?,?,?,?,?,?)",
                        params![
                            h.instance,
                            row.kind,
                            row.id,
                            row.rev,
                            leaf.key.instance,
                            leaf.key.kind,
                            leaf.key.id,
                            leaf_rev
                        ],
                    ))?;
                }
                if state == "active" && row.derived_from_truncated {
                    let room_dom = format!("room:{room}");
                    let wm = current_watermark(tx, &room_dom)?;
                    db(tx.execute(
                        "insert or replace into memory_truncated_domains values(?,?,?,?,?,?)",
                        params![h.instance, row.kind, row.id, row.rev, room_dom, wm],
                    ))?;
                    if let Some(p) = &row.subject_person {
                        let p_wm = current_watermark(tx, p)?;
                        db(tx.execute(
                            "insert or replace into memory_truncated_domains values(?,?,?,?,?,?)",
                            params![h.instance, row.kind, row.id, row.rev, p, p_wm],
                        ))?;
                    }
                }
            }
            resolve_pending_derived(tx, &h.instance)?;
            let last = cursor.max(h.to);
            db(tx.execute(
                "insert into memory_imports values(?,?,?,?,?) on conflict(instance,dataset) do update set cursor=excluded.cursor,delete_through=excluded.delete_through",
                params![
                    h.instance,
                    h.dataset,
                    h.snapshot,
                    last,
                    deleted.max(h.delete_through)
                ],
            ))?;
            Ok(serde_json::json!({
                "added": counts[0],
                "duplicate": counts[1],
                "stale": counts[2],
                "deleted": counts[3],
                "quarantined": counts[4],
                "cursor": last
            })
            .to_string())
        });
        result.map_err(|e| {
            let c = store.db.lock().ok();
            let cursor = c
                .as_ref()
                .and_then(|c| {
                    c.query_row(
                        "select cursor from memory_imports where instance=? and dataset=?",
                        params![h.instance, h.dataset],
                        |r| r.get::<_, i64>(0),
                    )
                    .ok()
                })
                .unwrap_or(0);
            format!(
                "partition {}/{} cursor {}: {:?}",
                h.instance, h.dataset, cursor, e
            )
            .into()
        })
    }
}
