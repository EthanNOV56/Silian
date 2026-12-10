//! Journal row images for the durable conversation, memory, world, and delivery projections.
//! Temporary triggers collect changes on the sole writer, including inserts made by receive().
use super::*;
use rusqlite::types::Value as SqlValue;
use serde::{Deserialize, Deserializer, Serialize, de};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap};
use std::fmt;

type Projection = BTreeMap<String, BTreeMap<i64, Value>>;

/// Auto-compact journal when retained row count reaches this threshold.
/// Kept well above small unit/integration tests so uncompacted journal replay tests keep seq=1 intact.
pub(super) const AUTO_COMPACT_MIN_ROWS: i64 = 2_000;
/// Auto-compact journal when total retained payload bytes reach this threshold (4 MiB).
pub(super) const AUTO_COMPACT_MIN_BYTES: i64 = 4 * 1024 * 1024;
/// Recent journal rows retained as a safety tail during automatic compaction.
pub(super) const AUTO_COMPACT_RETAIN_TAIL: i64 = 256;

/// Cryptographic anchor for a compacted journal whose rows `< floor_seq` have been pruned.
/// Stored inside the SHA-256-authenticated compact snapshot payload so any unauthorized deletion
/// or modification of `journal` (including the anchor row itself) is caught on verification.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct JournalAnchor {
    pub(super) floor_seq: i64,
    pub(super) prev_digest: Vec<u8>,
}

/// Summary returned by [`Store::compact_journal`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct JournalCompactionReport {
    pub compacted: bool,
    pub deleted_rows: i64,
    pub retained_rows: i64,
    pub floor_seq: i64,
    pub head_seq: i64,
    pub snapshot_bytes: usize,
    pub reclaimed_pages: i64,
}

/// Verified snapshot decoded from the `snapshot` table.
pub(super) struct LoadedSnapshot {
    pub(super) seq: i64,
    pub(super) state: ProjectionState,
    pub(super) anchor: Option<JournalAnchor>,
    pub(super) is_legacy_v2: bool,
}

/// Memory-compact in-memory state for `event_readers(message_id, actor)`.
/// Interns repeated UUID `message_id` and `actor` strings so large group histories stay ~10x smaller in RAM.
#[derive(Default)]
struct EventReadersState {
    messages: Vec<String>,
    message_idx: HashMap<String, u32>,
    actors: Vec<String>,
    actor_idx: HashMap<String, u32>,
    rows: BTreeMap<i64, (u32, u32)>,
    other_rows: BTreeMap<i64, Value>,
}

impl EventReadersState {
    fn intern_message(&mut self, msg: String) -> Option<u32> {
        if let Some(&idx) = self.message_idx.get(&msg) {
            return Some(idx);
        }
        let idx = u32::try_from(self.messages.len()).ok()?;
        self.messages.push(msg.clone());
        self.message_idx.insert(msg, idx);
        Some(idx)
    }

    fn intern_actor(&mut self, actor: String) -> Option<u32> {
        if let Some(&idx) = self.actor_idx.get(&actor) {
            return Some(idx);
        }
        let idx = u32::try_from(self.actors.len()).ok()?;
        self.actors.push(actor.clone());
        self.actor_idx.insert(actor, idx);
        Some(idx)
    }

    fn insert_value(&mut self, rowid: i64, value: Value) {
        if let Value::Array(ref arr) = value
            && arr.len() == 2
            && let (Some(Value::String(m)), Some(Value::String(a))) = (arr.first(), arr.get(1))
            && let (Some(mi), Some(ai)) =
                (self.intern_message(m.clone()), self.intern_actor(a.clone()))
        {
            self.other_rows.remove(&rowid);
            self.rows.insert(rowid, (mi, ai));
            return;
        }
        self.rows.remove(&rowid);
        self.other_rows.insert(rowid, value);
    }

    fn remove(&mut self, rowid: i64) {
        self.rows.remove(&rowid);
        self.other_rows.remove(&rowid);
    }

    fn len(&self) -> usize {
        self.rows.len().saturating_add(self.other_rows.len())
    }

    fn matches_pair(&self, rowid: i64, msg: &str, actor: &str) -> bool {
        let Some(&(mi, ai)) = self.rows.get(&rowid) else {
            return false;
        };
        let (Ok(mu), Ok(au)) = (usize::try_from(mi), usize::try_from(ai)) else {
            return false;
        };
        self.messages.get(mu).map(String::as_str) == Some(msg)
            && self.actors.get(au).map(String::as_str) == Some(actor)
    }

    fn to_compact_v3(&self) -> Result<CompactEventReadersV3, Box<dyn std::error::Error>> {
        let mut by_msg: BTreeMap<u32, Vec<(i64, u32)>> = BTreeMap::new();
        for (&rowid, &(mi, ai)) in &self.rows {
            by_msg.entry(mi).or_default().push((rowid, ai));
        }

        let mut out_messages: Vec<String> = Vec::with_capacity(by_msg.len());
        let mut out_actors: Vec<String> = Vec::new();
        let mut actor_remap: HashMap<u32, u32> = HashMap::new();
        let mut actor_lists: Vec<Vec<u32>> = Vec::new();
        let mut list_map: BTreeMap<Vec<u32>, u32> = BTreeMap::new();
        let mut runs: Vec<(u32, i64, u32)> = Vec::new();
        let mut singles: Vec<(i64, u32, u32)> = Vec::new();

        for (old_mi, pairs) in by_msg {
            let old_mu = usize::try_from(old_mi)?;
            let msg_str = self
                .messages
                .get(old_mu)
                .ok_or("corrupt event_readers message dictionary")?;
            let new_mi = u32::try_from(out_messages.len())?;
            out_messages.push(msg_str.clone());

            let mut remapped: Vec<(i64, u32)> = Vec::with_capacity(pairs.len());
            for (rowid, old_ai) in pairs {
                let new_ai = if let Some(&mapped) = actor_remap.get(&old_ai) {
                    mapped
                } else {
                    let old_au = usize::try_from(old_ai)?;
                    let actor_str = self
                        .actors
                        .get(old_au)
                        .ok_or("corrupt event_readers actor dictionary")?;
                    let idx = u32::try_from(out_actors.len())?;
                    out_actors.push(actor_str.clone());
                    actor_remap.insert(old_ai, idx);
                    idx
                };
                remapped.push((rowid, new_ai));
            }

            let is_contiguous = remapped.len() >= 2
                && remapped.windows(2).all(|w| {
                    matches!(
                        (w.first(), w.get(1)),
                        (Some(&(r0, _)), Some(&(r1, _))) if r0.checked_add(1) == Some(r1)
                    )
                });
            if is_contiguous && let Some(&(first_rowid, _)) = remapped.first() {
                let alist: Vec<u32> = remapped.into_iter().map(|(_, a)| a).collect();
                let list_idx = if let Some(&idx) = list_map.get(&alist) {
                    idx
                } else {
                    let idx = u32::try_from(actor_lists.len())?;
                    actor_lists.push(alist.clone());
                    list_map.insert(alist, idx);
                    idx
                };
                runs.push((new_mi, first_rowid, list_idx));
            } else {
                for (rowid, new_ai) in remapped {
                    singles.push((rowid, new_mi, new_ai));
                }
            }
        }

        Ok(CompactEventReadersV3 {
            m: out_messages,
            a: out_actors,
            l: actor_lists,
            r: runs,
            s: singles,
            o: self.other_rows.clone(),
        })
    }

    fn from_compact_v3(c: CompactEventReadersV3) -> Result<Self, Box<dyn std::error::Error>> {
        let mut message_idx = HashMap::with_capacity(c.m.len());
        for (i, s) in c.m.iter().enumerate() {
            message_idx.insert(s.clone(), u32::try_from(i)?);
        }
        let mut actor_idx = HashMap::with_capacity(c.a.len());
        for (i, s) in c.a.iter().enumerate() {
            actor_idx.insert(s.clone(), u32::try_from(i)?);
        }
        let mut rows: BTreeMap<i64, (u32, u32)> = BTreeMap::new();
        for (mi, start_rowid, li) in c.r {
            if usize::try_from(mi)? >= c.m.len() {
                return Err("Corrupt: snapshot event_readers message index out of bounds".into());
            }
            let alist =
                c.l.get(usize::try_from(li)?)
                    .ok_or("Corrupt: snapshot event_readers actor list index out of bounds")?;
            for (offset, &ai) in alist.iter().enumerate() {
                if usize::try_from(ai)? >= c.a.len() {
                    return Err("Corrupt: snapshot event_readers actor index out of bounds".into());
                }
                let rowid = start_rowid
                    .checked_add(i64::try_from(offset)?)
                    .ok_or("Corrupt: snapshot event_readers rowid overflow")?;
                if rows.insert(rowid, (mi, ai)).is_some() {
                    return Err("Corrupt: duplicate event_readers rowid in snapshot".into());
                }
            }
        }
        for (rowid, mi, ai) in c.s {
            if usize::try_from(mi)? >= c.m.len() || usize::try_from(ai)? >= c.a.len() {
                return Err("Corrupt: snapshot event_readers single index out of bounds".into());
            }
            if rows.insert(rowid, (mi, ai)).is_some() {
                return Err("Corrupt: duplicate event_readers rowid in snapshot".into());
            }
        }
        for rowid in c.o.keys() {
            if rows.contains_key(rowid) {
                return Err("Corrupt: duplicate event_readers fallback rowid in snapshot".into());
            }
        }
        Ok(Self {
            messages: c.m,
            message_idx,
            actors: c.a,
            actor_idx,
            rows,
            other_rows: c.o,
        })
    }
}

#[derive(Serialize, Deserialize)]
struct CompactEventReadersV3 {
    m: Vec<String>,
    a: Vec<String>,
    l: Vec<Vec<u32>>,
    r: Vec<(u32, i64, u32)>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    s: Vec<(i64, u32, u32)>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    o: BTreeMap<i64, Value>,
}

#[derive(Serialize)]
struct CompactSnapshotV3<'a> {
    #[serde(rename = "$format")]
    format: u32,
    #[serde(
        rename = "$journal_floor",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    journal_floor: Option<i64>,
    #[serde(
        rename = "$journal_floor_prev_digest",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    journal_floor_prev_digest: Option<String>,
    tables: &'a BTreeMap<String, BTreeMap<i64, Value>>,
    event_readers_v3: CompactEventReadersV3,
}

#[derive(Deserialize)]
struct CompactSnapshotV3Owned {
    #[serde(rename = "$format")]
    format: u32,
    #[serde(rename = "$journal_floor", default)]
    journal_floor: Option<i64>,
    #[serde(rename = "$journal_floor_prev_digest", default)]
    journal_floor_prev_digest: Option<String>,
    tables: BTreeMap<String, BTreeMap<i64, Value>>,
    event_readers_v3: CompactEventReadersV3,
}

#[derive(Default)]
pub(super) struct ProjectionState {
    tables: BTreeMap<String, BTreeMap<i64, Value>>,
    event_readers: EventReadersState,
}

impl ProjectionState {
    fn from_baseline_value(base: Value) -> Result<Self, Box<dyn std::error::Error>> {
        let map: Projection = serde_json::from_value(base)?;
        let mut state = Self::default();
        for (table, rows) in map {
            if table == "event_readers" {
                for (rowid, val) in rows {
                    state.event_readers.insert_value(rowid, val);
                }
            } else if !rows.is_empty() {
                state.tables.insert(table, rows);
            }
        }
        Ok(state)
    }

    fn apply_delta(&mut self, delta: Vec<(String, i64, Value)>) {
        for (table, id, value) in delta {
            if table == "event_readers" {
                if value.is_null() {
                    self.event_readers.remove(id);
                } else {
                    self.event_readers.insert_value(id, value);
                }
            } else {
                let rows = self.tables.entry(table.clone()).or_default();
                if value.is_null() {
                    rows.remove(&id);
                    if rows.is_empty() {
                        self.tables.remove(&table);
                    }
                } else {
                    rows.insert(id, value);
                }
            }
        }
    }

    fn encode_v3(
        &self,
        anchor: Option<&JournalAnchor>,
    ) -> Result<String, Box<dyn std::error::Error>> {
        let (journal_floor, journal_floor_prev_digest) = match anchor {
            Some(a) if a.floor_seq > 1 => (Some(a.floor_seq), Some(encode_hex(&a.prev_digest))),
            _ => (None, None),
        };
        let envelope = CompactSnapshotV3 {
            format: 3,
            journal_floor,
            journal_floor_prev_digest,
            tables: &self.tables,
            event_readers_v3: self.event_readers.to_compact_v3()?,
        };
        Ok(serde_json::to_string(&envelope)?)
    }

    fn decode_snapshot(
        payload: &str,
    ) -> Result<(Self, Option<JournalAnchor>, bool), Box<dyn std::error::Error>> {
        let trimmed = payload.trim_start();
        if trimmed.starts_with("{\"$format\":") {
            let parsed: CompactSnapshotV3Owned = serde_json::from_str(trimmed)?;
            if parsed.format != 3 {
                return Err("Corrupt: unsupported snapshot format".into());
            }
            let anchor = match (parsed.journal_floor, parsed.journal_floor_prev_digest) {
                (None, None) => None,
                (Some(floor), Some(hex_prev)) if floor > 1 => {
                    let prev_digest = decode_hex(&hex_prev)?;
                    if prev_digest.len() != 32 {
                        return Err("Corrupt: invalid snapshot anchor digest length".into());
                    }
                    Some(JournalAnchor {
                        floor_seq: floor,
                        prev_digest,
                    })
                }
                _ => return Err("Corrupt: malformed snapshot journal anchor".into()),
            };
            let event_readers = EventReadersState::from_compact_v3(parsed.event_readers_v3)?;
            let mut tables = parsed.tables;
            tables.retain(|_, rows| !rows.is_empty());
            return Ok((
                Self {
                    tables,
                    event_readers,
                },
                anchor,
                false,
            ));
        }

        // Legacy v2 snapshot format: stream `"event_readers"` straight into `EventReadersState`
        // so upgrading large existing DBs avoids building a giant `BTreeMap<i64, Value>` in RAM.
        let state = decode_legacy_v2_snapshot(trimmed)?;
        Ok((state, None, true))
    }
}

struct LegacyEventReadersVisitor<'a>(&'a mut EventReadersState);

impl<'de> de::Visitor<'de> for LegacyEventReadersVisitor<'_> {
    type Value = ();

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a map of rowid to row array for event_readers")
    }

    fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
    where
        A: de::MapAccess<'de>,
    {
        while let Some((k, v)) = map.next_entry::<String, Value>()? {
            let rowid: i64 = k
                .parse()
                .map_err(|_| de::Error::custom("invalid rowid key in legacy event_readers"))?;
            self.0.insert_value(rowid, v);
        }
        Ok(())
    }
}

struct LegacyEventReadersSeed<'a>(&'a mut EventReadersState);

impl<'de> de::DeserializeSeed<'de> for LegacyEventReadersSeed<'_> {
    type Value = ();

    fn deserialize<D>(self, deserializer: D) -> Result<Self::Value, D::Error>
    where
        D: Deserializer<'de>,
    {
        deserializer.deserialize_map(LegacyEventReadersVisitor(self.0))
    }
}

struct LegacyV2SnapshotVisitor;

impl<'de> de::Visitor<'de> for LegacyV2SnapshotVisitor {
    type Value = ProjectionState;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a legacy v2 snapshot projection map")
    }

    fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
    where
        A: de::MapAccess<'de>,
    {
        let mut state = ProjectionState::default();
        while let Some(table) = map.next_key::<String>()? {
            if table == "event_readers" {
                map.next_value_seed(LegacyEventReadersSeed(&mut state.event_readers))?;
            } else {
                let rows: BTreeMap<i64, Value> = map.next_value()?;
                if !rows.is_empty() {
                    state.tables.insert(table, rows);
                }
            }
        }
        Ok(state)
    }
}

fn decode_legacy_v2_snapshot(payload: &str) -> Result<ProjectionState, Box<dyn std::error::Error>> {
    let mut de = serde_json::Deserializer::from_str(payload);
    let state = de.deserialize_map(LegacyV2SnapshotVisitor)?;
    de.end()?;
    Ok(state)
}
const TABLES: &[&str] = &[
    "actors",
    "credentials",
    "conversations",
    "members",
    "inbox",
    "events",
    "event_readers",
    "turns",
    "calls",
    "reservations",
    "delivery",
    "delivery_conflicts",
    "turn_inputs",
    "attempts",
    "revisions",
];
const MEMORY_TABLES: &[&str] = &[
    "memory_sources",
    "memory_revisions",
    "memory_dependencies",
    "memory_imports",
    "memory_positions",
    "memory_versions",
    "memory_operations",
    "memory_delete_watermarks",
    "memory_truncated_domains",
    "memory_times",
    "memory_supports",
    "memory_relations",
    "memory_summaries",
    "memory_leaves",
    "memory_bindings",
    "memory_policy_epoch",
    "memory_action_policy",
];
const WORLD_TABLES: &[&str] = &[
    "inbox_meta",
    "world_head",
    "world_materials",
    "world_material_versions",
    "world_goals",
    "world_activities",
    "world_life_events",
    "world_wakes",
    "world_turns",
    "world_commitments",
    "social_baselines",
    "social_observations",
    "social_states",
    "group_policies",
    "proactive_config",
    "proactive_reasons",
];
const CHANNEL_TABLES: &[&str] = &[
    "channel_routes",
    "conversation_routes",
    "delivery_routes",
    "platform_messages",
    "platform_recalls",
    "message_replies",
    "delivery_attempts",
    "platform_receipts",
    "connection_gaps",
    "connection_gap_keys",
    "channel_anomalies",
];
const MIGRATION_TABLES: &[&str] = &[
    "migration_state",
    "migration_manifests",
    "migration_datasets",
    "migration_ledger",
    "migration_held_actions",
    "migration_review_queue",
    "feature_gates",
    "owner_actors",
    "divination_records",
    "divination_pending",
    "divination_counters",
];
const P7_TABLES: &[&str] = &["call_audits", "review_reasons", "history_checkpoints"];
const V8_TABLES: &[&str] = &[
    "access_policy",
    "private_allowlist",
    "group_allowlist",
    "access_requests",
    "persona_profiles",
    "actor_safety",
];
const V9_TABLES: &[&str] = &["memory_meta", "memory_graph_nodes", "memory_relation_meta"];
const V10_TABLES: &[&str] = &[
    "segmented_reply_config",
    "delivery_parts",
    "delivery_part_attempts",
];
const V11_TABLES: &[&str] = &[
    "global_social_baselines",
    "global_social_states",
    "global_social_config",
    "memory_disclosure",
];
const V12_TABLES: &[&str] = &["tools_config", "tool_audits"];
const V13_TABLES: &[&str] = &[
    "vision_config",
    "media_assets",
    "message_media",
    "vision_audits",
];
const V14_TABLES: &[&str] = &[
    "world_life_config",
    "world_maps",
    "world_life_state",
    "world_external_anchors",
    "world_external_locks",
    "world_shared_events",
    "inbox_presence_deferrals",
];
const V15_TABLES: &[&str] = &[
    "proactive_companion_config",
    "proactive_peer_state",
    "proactive_candidates",
];
const V16_TABLES: &[&str] = &[
    "outbound_segments",
    "group_member_roles",
    "qq_admin_config",
    "qq_admin_audits",
    "qzone_config",
    "qzone_posts_audit",
];
const V17_TABLES: &[&str] = &["plugin_configs", "plugin_state", "plugin_audits"];
const V18_TABLES: &[&str] = &[
    "life_llm_budget",
    "life_meals",
    "life_intentions",
    "life_diaries",
    "group_gate_config",
    "group_gate_overrides",
];
const V19_TABLES: &[&str] = &[
    "provider_sources",
    "model_instances",
    "model_routing_slots",
    "network_proxy_config",
];
const V20_TABLES: &[&str] = &[
    "persona_mood_state",
    "social_protection_gates",
    "persona_living_self",
    "persona_living_self_versions",
    "persona_evolution_evidence",
    "visual_reference_assets",
];
const V21_TABLES: &[&str] = &["runtime_settings"];
const V22_TABLES: &[&str] = &["group_metadata", "event_origins"];
const V24_TABLES: &[&str] = &["kb_notes", "kb_note_revisions"];
fn table_schema(c: &Connection, table: &str) -> rusqlite::Result<Vec<(String, String)>> {
    let mut stmt = c.prepare("select name,type from pragma_table_info(?) order by cid")?;
    stmt.query_map([table], |r| {
        Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
    })?
    .collect()
}
fn columns(c: &Connection, table: &str, prefix: &str) -> rusqlite::Result<String> {
    let cols: Vec<String> = table_schema(c, table)?
        .into_iter()
        .map(|(name, ty)| {
            let field = format!("{prefix}\"{name}\"");
            if ty == "BLOB" {
                format!("hex({field})")
            } else {
                field
            }
        })
        .collect();
    Ok(format!("json_array({})", cols.join(",")))
}
fn tables_for_version(ver: i64) -> Vec<&'static str> {
    let mut list = Vec::with_capacity(
        TABLES.len()
            + MEMORY_TABLES.len()
            + WORLD_TABLES.len()
            + CHANNEL_TABLES.len()
            + MIGRATION_TABLES.len()
            + P7_TABLES.len()
            + V8_TABLES.len()
            + V9_TABLES.len()
            + V10_TABLES.len()
            + V11_TABLES.len()
            + V12_TABLES.len()
            + V13_TABLES.len()
            + V14_TABLES.len()
            + V15_TABLES.len()
            + V16_TABLES.len()
            + V17_TABLES.len()
            + V18_TABLES.len()
            + V19_TABLES.len()
            + V20_TABLES.len()
            + V21_TABLES.len()
            + V22_TABLES.len()
            + V24_TABLES.len(),
    );
    list.extend_from_slice(TABLES);
    if ver >= 3 {
        list.extend_from_slice(MEMORY_TABLES);
    }
    if ver >= 4 {
        list.extend_from_slice(WORLD_TABLES);
    }
    if ver >= 5 {
        list.extend_from_slice(CHANNEL_TABLES);
    }
    if ver >= 6 {
        list.extend_from_slice(MIGRATION_TABLES);
    }
    if ver >= 7 {
        list.extend_from_slice(P7_TABLES);
    }
    if ver >= 8 {
        list.extend_from_slice(V8_TABLES);
    }
    if ver >= 9 {
        list.extend_from_slice(V9_TABLES);
    }
    if ver >= 10 {
        list.extend_from_slice(V10_TABLES);
    }
    if ver >= 11 {
        list.extend_from_slice(V11_TABLES);
    }
    if ver >= 12 {
        list.extend_from_slice(V12_TABLES);
    }
    if ver >= 13 {
        list.extend_from_slice(V13_TABLES);
    }
    if ver >= 14 {
        list.extend_from_slice(V14_TABLES);
    }
    if ver >= 15 {
        list.extend_from_slice(V15_TABLES);
    }
    if ver >= 16 {
        list.extend_from_slice(V16_TABLES);
    }
    if ver >= 17 {
        list.extend_from_slice(V17_TABLES);
    }
    if ver >= 18 {
        list.extend_from_slice(V18_TABLES);
    }
    if ver >= 19 {
        list.extend_from_slice(V19_TABLES);
    }
    if ver >= 20 {
        list.extend_from_slice(V20_TABLES);
    }
    if ver >= 21 {
        list.extend_from_slice(V21_TABLES);
    }
    if ver >= 22 {
        list.extend_from_slice(V22_TABLES);
    }
    if ver >= 24 {
        list.extend_from_slice(V24_TABLES);
    }
    list
}
fn read(c: &Connection) -> rusqlite::Result<Projection> {
    let mut projection = Projection::new();
    let ver: i64 = c.query_row("pragma user_version", [], |r| r.get(0))?;
    for table in tables_for_version(ver) {
        let mut stmt = c.prepare(&format!(
            "select rowid,{} from {table}",
            columns(c, table, "")?
        ))?;
        let mut rows = stmt.query([])?;
        while let Some(r) = rows.next()? {
            let raw: String = r.get(1)?;
            let data = serde_json::from_str(&raw).map_err(|_| rusqlite::Error::InvalidQuery)?;
            projection
                .entry(table.into())
                .or_default()
                .insert(r.get(0)?, data);
        }
    }
    Ok(projection)
}
pub(super) fn track(tx: &Transaction) -> rusqlite::Result<()> {
    tx.execute_batch("create temp table changes(table_name text,id integer,data text)")?;
    let ver: i64 = tx.query_row("pragma user_version", [], |r| r.get(0))?;
    for table in tables_for_version(ver) {
        for (op, prefix) in [("insert", "new"), ("update", "new"), ("delete", "old")] {
            let data = if op == "delete" {
                "null".into()
            } else {
                columns(tx, table, "new.")?
            };
            tx.execute_batch(&format!("create temp trigger log_{table}_{op} after {op} on main.{table} begin insert into changes values('{table}',{prefix}.rowid,{data}); end;"))?;
        }
    }
    Ok(())
}
pub(super) fn flush(tx: &Transaction) -> Result<Option<i64>, Error> {
    let mut stmt = db(tx.prepare("select table_name,id,data from changes order by rowid"))?;
    let mut rows = db(stmt.query([]))?;
    let mut delta = vec![];
    while let Some(r) = db(rows.next())? {
        let raw: Option<String> = db(r.get(2))?;
        let value: Value = raw
            .map(|s| serde_json::from_str(&s))
            .transpose()
            .map_err(|_| Error::Invalid)?
            .unwrap_or(Value::Null);
        delta.push((db(r.get::<_, String>(0))?, db(r.get::<_, i64>(1))?, value));
    }
    if !delta.is_empty() {
        let seq = super::decision::append_returning_seq(tx, json!({"format":1,"delta":delta}))?;
        db(tx.execute("delete from changes", []))?;
        return Ok(Some(seq));
    }
    Ok(None)
}
pub(super) fn baseline(tx: &Transaction) -> Result<(), Box<dyn std::error::Error>> {
    super::decision::append(tx, json!({"format":1,"baseline":read(tx)?}))
        .map_err(|_| "baseline write failed")?;
    Ok(())
}
fn encode_hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len().saturating_mul(2));
    for b in bytes {
        use std::fmt::Write;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

fn decode_hex(s: &str) -> Result<Vec<u8>, Box<dyn std::error::Error>> {
    if !s.len().is_multiple_of(2) {
        return Err("odd hex length".into());
    }
    let mut out = Vec::with_capacity(s.len() / 2);
    for pair in s.as_bytes().as_chunks::<2>().0 {
        let h = std::str::from_utf8(pair)?;
        out.push(u8::from_str_radix(h, 16)?);
    }
    Ok(out)
}

fn sql_value_to_json(v: SqlValue) -> Value {
    match v {
        SqlValue::Null => Value::Null,
        SqlValue::Integer(i) => Value::from(i),
        SqlValue::Real(f) => serde_json::Number::from_f64(f).map_or(Value::Null, Value::Number),
        SqlValue::Text(s) => Value::String(s),
        SqlValue::Blob(b) => Value::String(encode_hex(&b).to_ascii_uppercase()),
    }
}

fn verify_matches_db(
    tx: &Transaction,
    state: &ProjectionState,
) -> Result<(), Box<dyn std::error::Error>> {
    let ver: i64 = tx.query_row("pragma user_version", [], |r| r.get(0))?;
    let expected_tables = tables_for_version(ver);
    for (table, rows) in &state.tables {
        if !rows.is_empty() && !expected_tables.contains(&table.as_str()) {
            return Err("Corrupt: stored rows differ from journal".into());
        }
    }
    for table in expected_tables {
        if table == "event_readers" {
            let mut stmt = tx.prepare("select rowid, message_id, actor from event_readers")?;
            let mut rows = stmt.query([])?;
            let mut matched = 0usize;
            while let Some(r) = rows.next()? {
                let rowid: i64 = r.get(0)?;
                let msg_val: SqlValue = r.get(1)?;
                let actor_val: SqlValue = r.get(2)?;
                let ok = match (msg_val, actor_val) {
                    (SqlValue::Text(m), SqlValue::Text(a)) => {
                        state.event_readers.matches_pair(rowid, &m, &a)
                    }
                    (m, a) => {
                        let expected =
                            Value::Array(vec![sql_value_to_json(m), sql_value_to_json(a)]);
                        state.event_readers.other_rows.get(&rowid) == Some(&expected)
                    }
                };
                if !ok {
                    return Err("Corrupt: stored rows differ from journal".into());
                }
                matched = matched.saturating_add(1);
            }
            if matched != state.event_readers.len() {
                return Err("Corrupt: stored rows differ from journal".into());
            }
            continue;
        }
        let mut stmt = tx.prepare(&format!(
            "select rowid,{} from \"{table}\"",
            columns(tx, table, "")?
        ))?;
        let mut rows = stmt.query([])?;
        let expected_rows = state.tables.get(table);
        let mut matched = 0usize;
        while let Some(r) = rows.next()? {
            let rowid: i64 = r.get(0)?;
            let raw: String = r.get(1)?;
            let data: Value =
                serde_json::from_str(&raw).map_err(|_| rusqlite::Error::InvalidQuery)?;
            if expected_rows.and_then(|m| m.get(&rowid)) != Some(&data) {
                return Err("Corrupt: stored rows differ from journal".into());
            }
            matched = matched.saturating_add(1);
        }
        let expected_len = expected_rows.map_or(0, BTreeMap::len);
        if matched != expected_len {
            return Err("Corrupt: stored rows differ from journal".into());
        }
    }
    Ok(())
}
pub(super) fn apply_delta(
    tx: &Transaction,
    delta: &[(String, i64, Value)],
) -> Result<(), Box<dyn std::error::Error>> {
    for (table, rowid, value) in delta {
        if !TABLES.contains(&table.as_str())
            && !MEMORY_TABLES.contains(&table.as_str())
            && !WORLD_TABLES.contains(&table.as_str())
            && !CHANNEL_TABLES.contains(&table.as_str())
            && !MIGRATION_TABLES.contains(&table.as_str())
            && !P7_TABLES.contains(&table.as_str())
            && !V8_TABLES.contains(&table.as_str())
            && !V9_TABLES.contains(&table.as_str())
            && !V10_TABLES.contains(&table.as_str())
            && !V11_TABLES.contains(&table.as_str())
            && !V12_TABLES.contains(&table.as_str())
            && !V13_TABLES.contains(&table.as_str())
            && !V14_TABLES.contains(&table.as_str())
            && !V15_TABLES.contains(&table.as_str())
            && !V16_TABLES.contains(&table.as_str())
            && !V17_TABLES.contains(&table.as_str())
            && !V18_TABLES.contains(&table.as_str())
            && !V19_TABLES.contains(&table.as_str())
            && !V20_TABLES.contains(&table.as_str())
            && !V21_TABLES.contains(&table.as_str())
            && !V22_TABLES.contains(&table.as_str())
            && !V24_TABLES.contains(&table.as_str())
        {
            return Err(format!("unknown authoritative table in journal: {table}").into());
        }
        if value.is_null() {
            tx.execute(&format!("delete from \"{table}\" where rowid=?"), [rowid])?;
            continue;
        }
        let arr = value
            .as_array()
            .ok_or("journal row delta is not a JSON array")?;
        let schema = table_schema(tx, table)?;
        if arr.len() != schema.len() {
            return Err(format!("column count mismatch for {table}").into());
        }
        let col_names = schema
            .iter()
            .map(|(n, _)| format!("\"{n}\""))
            .collect::<Vec<_>>()
            .join(",");
        let placeholders = (0..=schema.len())
            .map(|_| "?")
            .collect::<Vec<_>>()
            .join(",");
        let mut params_vec: Vec<SqlValue> = Vec::with_capacity(schema.len() + 1);
        params_vec.push(SqlValue::Integer(*rowid));
        for (val, (_, ty)) in arr.iter().zip(&schema) {
            let sql_val = match val {
                Value::Null => SqlValue::Null,
                Value::Bool(b) => SqlValue::Integer(i64::from(*b)),
                Value::Number(n) => {
                    if let Some(i) = n.as_i64() {
                        SqlValue::Integer(i)
                    } else if let Some(f) = n.as_f64() {
                        SqlValue::Real(f)
                    } else {
                        return Err("unsupported json number".into());
                    }
                }
                Value::String(s) => {
                    if ty == "BLOB" {
                        SqlValue::Blob(decode_hex(s)?)
                    } else {
                        SqlValue::Text(s.clone())
                    }
                }
                _ => return Err("unsupported json value in delta".into()),
            };
            params_vec.push(sql_val);
        }
        tx.execute(
            &format!(
                "insert or replace into \"{table}\"(rowid,{col_names}) values({placeholders})"
            ),
            rusqlite::params_from_iter(params_vec),
        )?;
    }
    Ok(())
}
pub(super) fn load_verified_snapshot(
    tx: &Transaction,
    head_hint: Option<i64>,
) -> Result<Option<LoadedSnapshot>, Box<dyn std::error::Error>> {
    let Some((seq, payload, hash)) = tx
        .query_row(
            "select seq,payload,checksum from snapshot where id=1 and typeof(seq)='integer' and typeof(payload)='text' and typeof(checksum)='blob'",
            [],
            |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, Vec<u8>>(2)?,
                ))
            },
        )
        .optional()?
    else {
        return Ok(None);
    };
    if seq <= 0 || head_hint.is_some_and(|head| seq > head) {
        return Ok(None);
    }
    let Some(expected_hash) = snapshot_hash_optional(tx, seq, &payload)? else {
        return Ok(None);
    };
    if expected_hash != hash {
        return Ok(None);
    }
    let Ok((state, anchor, is_legacy_v2)) = ProjectionState::decode_snapshot(&payload) else {
        return Ok(None);
    };
    Ok(Some(LoadedSnapshot {
        seq,
        state,
        anchor,
        is_legacy_v2,
    }))
}

fn replay_from(
    tx: &Transaction,
    mut state: Option<ProjectionState>,
    start: i64,
) -> Result<ProjectionState, Box<dyn std::error::Error>> {
    let mut stmt = tx.prepare("select payload from journal where seq>? order by seq")?;
    let mut rows = stmt.query([start])?;
    while let Some(r) = rows.next()? {
        let event: Value = serde_json::from_str(&r.get::<_, String>(0)?)?;
        if let Some(base) = event.get("baseline") {
            if state.is_some() {
                return Err("Corrupt: duplicate baseline".into());
            }
            state = Some(ProjectionState::from_baseline_value(base.clone())?);
        }
        if let Some(delta) = event.get("delta") {
            let projection = state.as_mut().ok_or("Corrupt: missing baseline")?;
            let entries: Vec<(String, i64, Value)> = serde_json::from_value(delta.clone())?;
            projection.apply_delta(entries);
        }
    }
    state.ok_or_else(|| "Corrupt: missing baseline".into())
}

fn write_snapshot_v3(
    tx: &Transaction,
    head: i64,
    state: &ProjectionState,
    anchor: Option<&JournalAnchor>,
) -> Result<usize, Box<dyn std::error::Error>> {
    let payload = state.encode_v3(anchor)?;
    let hash = snapshot_hash(tx, head, &payload)?;
    tx.execute(
        "insert or replace into snapshot values(1,?,?,?)",
        params![head, payload, hash],
    )?;
    Ok(payload.len())
}

pub(super) fn project(
    tx: &Transaction,
    head: i64,
    preloaded: Option<LoadedSnapshot>,
    current_anchor: Option<&JournalAnchor>,
    auto_compact: bool,
) -> Result<bool, Box<dyn std::error::Error>> {
    let mut state = None;
    let mut start = 0i64;
    let mut is_legacy_v2 = false;
    if let Some(loaded) = preloaded {
        state = Some(loaded.state);
        start = loaded.seq;
        is_legacy_v2 = loaded.is_legacy_v2;
    } else if let Some(loaded) = load_verified_snapshot(tx, Some(head))?
        && loaded.anchor.is_none()
    {
        state = Some(loaded.state);
        start = loaded.seq;
        is_legacy_v2 = loaded.is_legacy_v2;
    }

    let state = replay_from(tx, state, start)?;
    verify_matches_db(tx, &state)?;

    let current_floor = current_anchor.map_or(1, |a| a.floor_seq);
    if auto_compact && head > 1 {
        let (journal_rows, journal_bytes): (i64, i64) = tx.query_row(
            "select count(*), coalesce(sum(length(payload)), 0) from journal",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        if journal_rows >= AUTO_COMPACT_MIN_ROWS || journal_bytes >= AUTO_COMPACT_MIN_BYTES {
            let target_floor = head
                .saturating_sub(AUTO_COMPACT_RETAIN_TAIL)
                .max(1)
                .max(current_floor)
                .min(head);
            if target_floor > current_floor {
                let prev_digest: Vec<u8> = tx.query_row(
                    "select digest from journal where seq=?",
                    [target_floor - 1],
                    |r| r.get(0),
                )?;
                let new_anchor = JournalAnchor {
                    floor_seq: target_floor,
                    prev_digest,
                };
                let _ = write_snapshot_v3(tx, head, &state, Some(&new_anchor))?;
                tx.execute("delete from journal where seq<?", [target_floor])?;
                return Ok(true);
            }
        }
    }

    if start != head || is_legacy_v2 {
        let _ = write_snapshot_v3(tx, head, &state, current_anchor)?;
        return Ok(is_legacy_v2);
    }
    Ok(false)
}

pub(super) fn compact_in_tx(
    tx: &Transaction,
    retain_tail: i64,
) -> Result<JournalCompactionReport, Box<dyn std::error::Error>> {
    let verified = super::decision::verify_chain(tx)?;
    let head = verified.head;
    if head <= 0 {
        return Ok(JournalCompactionReport {
            compacted: false,
            deleted_rows: 0,
            retained_rows: 0,
            floor_seq: 0,
            head_seq: 0,
            snapshot_bytes: 0,
            reclaimed_pages: 0,
        });
    }
    let current_floor = verified.anchor.as_ref().map_or(1, |a| a.floor_seq);
    let (state, start, is_legacy_v2) = if let Some(loaded) = verified.preloaded {
        (Some(loaded.state), loaded.seq, loaded.is_legacy_v2)
    } else if let Some(loaded) = load_verified_snapshot(tx, Some(head))?
        && loaded.anchor.is_none()
    {
        (Some(loaded.state), loaded.seq, loaded.is_legacy_v2)
    } else {
        (None, 0, false)
    };
    let state = replay_from(tx, state, start)?;
    verify_matches_db(tx, &state)?;

    let tail = retain_tail.max(0);
    let target_floor = head
        .saturating_sub(tail)
        .max(1)
        .max(current_floor)
        .min(head);

    if target_floor > current_floor {
        let prev_digest: Vec<u8> = tx.query_row(
            "select digest from journal where seq=?",
            [target_floor - 1],
            |r| r.get(0),
        )?;
        let new_anchor = JournalAnchor {
            floor_seq: target_floor,
            prev_digest,
        };
        let snapshot_bytes = write_snapshot_v3(tx, head, &state, Some(&new_anchor))?;
        let deleted = tx.execute("delete from journal where seq<?", [target_floor])?;
        let deleted_rows = i64::try_from(deleted).unwrap_or(i64::MAX);
        let retained_rows = head.saturating_sub(target_floor).saturating_add(1);
        return Ok(JournalCompactionReport {
            compacted: deleted_rows > 0,
            deleted_rows,
            retained_rows,
            floor_seq: target_floor,
            head_seq: head,
            snapshot_bytes,
            reclaimed_pages: 0,
        });
    }

    let snapshot_bytes = if start != head || is_legacy_v2 {
        write_snapshot_v3(tx, head, &state, verified.anchor.as_ref())?
    } else {
        let len: i64 = tx
            .query_row("select length(payload) from snapshot where id=1", [], |r| {
                r.get(0)
            })
            .optional()?
            .unwrap_or(0);
        usize::try_from(len).unwrap_or(0)
    };
    let retained_rows = head.saturating_sub(current_floor).saturating_add(1);
    Ok(JournalCompactionReport {
        compacted: false,
        deleted_rows: 0,
        retained_rows,
        floor_seq: current_floor,
        head_seq: head,
        snapshot_bytes,
        reclaimed_pages: 0,
    })
}

fn snapshot_hash_optional(
    tx: &Transaction,
    seq: i64,
    payload: &str,
) -> rusqlite::Result<Option<Vec<u8>>> {
    let Some(chain): Option<Vec<u8>> = tx
        .query_row("select digest from journal where seq=?", [seq], |r| {
            r.get(0)
        })
        .optional()?
    else {
        return Ok(None);
    };
    let mut hash = Sha256::new();
    hash.update(b"silian-snapshot-v2");
    hash.update(seq.to_be_bytes());
    hash.update(chain);
    hash.update(payload.as_bytes());
    Ok(Some(hash.finalize().to_vec()))
}

fn snapshot_hash(tx: &Transaction, seq: i64, payload: &str) -> rusqlite::Result<Vec<u8>> {
    let chain: Vec<u8> = tx.query_row("select digest from journal where seq=?", [seq], |r| {
        r.get(0)
    })?;
    let mut hash = Sha256::new();
    hash.update(b"silian-snapshot-v2");
    hash.update(seq.to_be_bytes());
    hash.update(chain);
    hash.update(payload.as_bytes());
    Ok(hash.finalize().to_vec())
}
