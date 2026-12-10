//! Replay Si's independent privacy_v1 scenario generator directly against silian-store-sqlite's
//! `Store::import_memory` and `MemoryStore::select` across recall (`Query::Text`), deep read
//! (`Query::ById`), and repeated cache hits.
use rusqlite::{Connection, params};
use serde::Deserialize;
use serde_json::json;
use silian_memory::{MemoryError, MemoryStore, Query, SourceKey};
use silian_policy::{Membership, MembershipError, MembershipProof, Purpose, Reader};
use silian_protocol::{ActorId, ConversationId};
use silian_store_sqlite::Store;
use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, BufRead};
use std::sync::Arc;

#[derive(Deserialize)]
struct Record {
    record_id: String,
    visibility: String,
    subject_person: Option<String>,
    source_conversation: Option<String>,
    legacy: bool,
    valid: bool,
}
#[derive(Deserialize)]
struct ReaderSpec {
    kind: String,
    person: Option<String>,
    conversation: Option<String>,
    group_access: Vec<String>,
    valid: bool,
}
#[derive(Deserialize)]
struct Case {
    reader: ReaderSpec,
    records: Vec<Record>,
    expected: Vec<String>,
}

struct StaticMembership {
    actor: ActorId,
    groups: BTreeSet<String>,
}
impl Membership for StaticMembership {
    fn verify(
        &self,
        actor: &ActorId,
        group: &ConversationId,
        _now: i64,
    ) -> Result<Option<MembershipProof>, MembershipError> {
        if *actor == self.actor && self.groups.contains(&group.0) {
            Ok(Some(MembershipProof {
                actor: actor.clone(),
                platform: "local:dev".into(),
                group: group.clone(),
                epoch: 1,
                valid_until: i64::MAX,
            }))
        } else {
            Ok(None)
        }
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut cases = 0usize;
    let mut pairs = 0usize;
    let base = std::env::temp_dir().join(format!("silian-p3-store-matrix-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(&base)?;

    let run = (|| -> Result<(), Box<dyn std::error::Error>> {
        for line in io::stdin().lock().lines() {
            let c: Case = serde_json::from_str(&line?)?;
            let dir = base.join(format!("case-{cases}"));
            std::fs::create_dir_all(&dir)?;

            // Seed a valid v1 schema containing the scenario's actors/conversations/members.
            // Naming actors by stripping "person:" lets `coalesce(b.person, 'person:'||m.actor)`
            // resolve to the oracle's exact person id through `Store::open` v1->v3 migration.
            let reader_room = c
                .reader
                .conversation
                .clone()
                .unwrap_or_else(|| "invalid:room".into());
            let actor_name = c
                .reader
                .person
                .as_deref()
                .and_then(|p| p.strip_prefix("person:"))
                .map(|s| s.to_owned())
                .unwrap_or_else(|| "anon_reader".into());
            {
                let conn = Connection::open(dir.join("silian.db"))?;
                conn.execute_batch(include_str!("../src/schema.sql"))?;
                conn.execute("insert or ignore into actors values(?)", [&actor_name])?;
                if c.reader.valid {
                    let room_kind = if c.reader.kind == "private" {
                        "private"
                    } else {
                        "group"
                    };
                    conn.execute(
                        "insert or ignore into conversations(id,kind) values(?,?)",
                        params![reader_room, room_kind],
                    )?;
                    conn.execute(
                        "insert or ignore into members values(?,?,0,null)",
                        params![reader_room, actor_name],
                    )?;
                }
                for g in &c.reader.group_access {
                    conn.execute(
                        "insert or ignore into conversations(id,kind) values(?,'group')",
                        [g],
                    )?;
                    conn.execute(
                        "insert or ignore into members values(?,?,0,null)",
                        params![g, actor_name],
                    )?;
                }
                for r in &c.records {
                    if let Some(conv) = &r.source_conversation {
                        if r.visibility == "group" && !r.legacy && r.valid {
                            conn.execute(
                                "insert or ignore into conversations(id,kind) values(?,'group')",
                                [conv],
                            )?;
                        } else if r.visibility == "private"
                            && r.valid
                            && let Some(p) = &r.subject_person
                            && let Some(owner_short) = p.strip_prefix("person:")
                        {
                            conn.execute(
                                "insert or ignore into conversations(id,kind) values(?,'private')",
                                [conv],
                            )?;
                            conn.execute("insert or ignore into actors values(?)", [owner_short])?;
                            conn.execute(
                                "insert or ignore into members values(?,?,0,null)",
                                params![conv, owner_short],
                            )?;
                        }
                    }
                }
            }

            // Import all records via the real production `Store::import_memory` pipeline.
            if !c.records.is_empty() {
                let mut lines = vec![
                    json!({
                        "format": 1,
                        "instance": "si:matrix",
                        "dataset": "memory",
                        "snapshot": "S1",
                        "from": 0,
                        "to": c.records.len(),
                        "delete_through": c.records.len()
                    })
                    .to_string(),
                ];
                for (i, r) in c.records.iter().enumerate() {
                    pairs += 1;
                    let scope = if !r.valid {
                        "invalid"
                    } else if r.visibility == "private" && r.legacy {
                        "original_private"
                    } else if r.visibility == "group" && r.legacy {
                        "legacy_group"
                    } else {
                        r.visibility.as_str()
                    };
                    lines.push(
                        json!({
                            "pos": i + 1,
                            "kind": "memory",
                            "id": r.record_id,
                            "rev": 1,
                            "state": "active",
                            "scope": scope,
                            "conversation": r.source_conversation,
                            "subject_person": r.subject_person,
                            "known_at": 100,
                            "text": format!("body-{}", r.record_id),
                            "derived_from": []
                        })
                        .to_string(),
                    );
                }
                let content = lines.join("\n") + "\n";
                let page_path = dir.join("page.ndjson");
                std::fs::write(&page_path, &content)?;
                let digest = silian_memory::sha256_hex(content.as_bytes());
                std::fs::write(
                    dir.join("memory-import-trust.json"),
                    serde_json::to_vec(&BTreeMap::from([(digest, "si:matrix")]))?,
                )?;
                Store::import_memory(&dir, &page_path)?;
            }

            let membership = Arc::new(StaticMembership {
                actor: ActorId(actor_name.clone()),
                groups: c.reader.group_access.iter().cloned().collect(),
            });
            let store = Store::open(&dir)?.with_membership(membership);
            let reader = Reader {
                actor: ActorId(actor_name),
                person: c.reader.person.clone(),
                conversation: ConversationId(reader_room),
                platform: "local:dev".into(),
                purpose: Purpose::Recall,
                route: "local".into(),
                at: 200,
            };

            // 1. Recall path (`Query::Text("")`) — run twice to cover cache miss and cache hit!
            for pass in 0..2 {
                let sel = store
                    .select(&reader, &Query::Text(String::new()), 1024)
                    .map_err(|e| format!("case {cases} pass {pass} recall error: {e:?}"))?;
                let mut actual: Vec<String> =
                    sel.hits.into_iter().map(|h| h.source.key.id).collect();
                actual.sort();
                if actual != c.expected {
                    return Err(format!(
                        "case {cases} pass {pass} recall mismatch: expected {:?} actual {:?}",
                        c.expected, actual
                    )
                    .into());
                }
            }

            // 2. Deep-read path (`Query::ById`) for every record!
            let expected_set: BTreeSet<&str> = c.expected.iter().map(String::as_str).collect();
            for r in &c.records {
                let res = store.select(
                    &reader,
                    &Query::ById(SourceKey {
                        instance: "si:matrix".into(),
                        kind: "memory".into(),
                        id: r.record_id.clone(),
                    }),
                    1,
                );
                if expected_set.contains(r.record_id.as_str()) {
                    let hit = res.map_err(|e| {
                        format!(
                            "case {cases} deep read expected allowed {} got {e:?}",
                            r.record_id
                        )
                    })?;
                    if hit.hits.len() != 1
                        || hit
                            .hits
                            .first()
                            .is_none_or(|h| h.source.key.id != r.record_id)
                    {
                        return Err(format!("case {cases} deep read wrong hit").into());
                    }
                } else if res != Err(MemoryError::Missing) {
                    return Err(format!(
                        "case {cases} deep read expected Missing for {} got {:?}",
                        r.record_id, res
                    )
                    .into());
                }
            }

            drop(store);
            let _ = std::fs::remove_dir_all(&dir);
            cases += 1;
        }
        Ok(())
    })();
    let _ = std::fs::remove_dir_all(&base);
    run?;
    if cases == 0 {
        return Err("no oracle vectors".into());
    }
    println!("store_cases={cases} store_reader_source_pairs={pairs} differences=0");
    Ok(())
}
