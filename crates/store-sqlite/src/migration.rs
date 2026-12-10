use super::*;
use serde_json::{Value, json};
use silian_kernel::migration::{
    Dataset, Expected, Manifest, MigrationError, MigrationProfile, MigrationState, MigrationStore,
    PageCounts, Reconciliation, Row, ScopeMapping,
};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn sha256_hex(bytes: &[u8]) -> String {
    silian_memory::sha256_hex(bytes)
}

fn sha256_file(path: &Path) -> Result<String, MigrationError> {
    let bytes = std::fs::read(path)
        .map_err(|e| MigrationError::Incomplete(format!("cannot read {}: {e}", path.display())))?;
    Ok(sha256_hex(&bytes))
}

fn canonical_manifest_digest(m: &Manifest) -> Result<String, MigrationError> {
    let val = json!({
        "format": m.format,
        "source_instance": m.source_instance,
        "snapshot": m.snapshot,
        "profile_digest": m.profile_digest,
        "parent_digest": m.parent_digest,
        "datasets": m.datasets,
    });
    let bytes = serde_json::to_vec(&val)
        .map_err(|e| MigrationError::Corrupt(format!("manifest serialize error: {e}")))?;
    Ok(sha256_hex(&bytes))
}

fn row_digest(row: &Row) -> Result<String, MigrationError> {
    let bytes = serde_json::to_vec(row)
        .map_err(|e| MigrationError::Corrupt(format!("row serialize error: {e}")))?;
    Ok(sha256_hex(&bytes))
}

fn ensure_contained(root: &Path, candidate: &Path) -> Result<PathBuf, MigrationError> {
    let canon_root = std::fs::canonicalize(root)
        .map_err(|e| MigrationError::Incomplete(format!("source root invalid: {e}")))?;
    let canon_path = std::fs::canonicalize(candidate)
        .map_err(|e| MigrationError::Incomplete(format!("source path invalid: {e}")))?;
    if !canon_path.starts_with(&canon_root) {
        return Err(MigrationError::Unauthorized(format!(
            "path escapes source root: {}",
            candidate.display()
        )));
    }
    Ok(canon_path)
}

fn is_sqlite_file(path: &Path) -> bool {
    let Ok(mut f) = File::open(path) else {
        return false;
    };
    let mut magic = [0u8; 16];
    use std::io::Read;
    f.read_exact(&mut magic).is_ok() && &magic == b"SQLite format 3\0"
}

fn walk_sorted(root: &Path, dir: &Path, out: &mut Vec<PathBuf>) -> Result<(), MigrationError> {
    let mut entries: Vec<PathBuf> = std::fs::read_dir(dir)
        .map_err(|e| MigrationError::Unavailable(format!("read_dir {}: {e}", dir.display())))?
        .filter_map(Result::ok)
        .map(|e| e.path())
        .collect();
    entries.sort();
    for p in entries {
        let meta = std::fs::symlink_metadata(&p)
            .map_err(|e| MigrationError::Unavailable(format!("stat {}: {e}", p.display())))?;
        if meta.file_type().is_symlink() {
            let _ = ensure_contained(root, &p)?;
        }
        if meta.is_dir() {
            walk_sorted(root, &p, out)?;
        } else if meta.is_file() {
            out.push(p);
        }
    }
    Ok(())
}

fn dataset_order_rank(name: &str) -> u8 {
    match name {
        "bindings" | "revocations" | "recalls" | "access" => 0,
        "memory" | "history" | "learning" => 1,
        "graph" | "social" | "life" | "commitments" => 2,
        "divination" | "qzone" | "qqadmin" | "visual_assets" | "actions" | "receipts" => 3,
        _ => 4,
    }
}

fn is_safe_relative_path(rel: &str) -> bool {
    if rel.is_empty()
        || rel.starts_with('/')
        || rel.starts_with('\\')
        || rel.contains('\0')
        || rel.contains("..")
    {
        return false;
    }
    Path::new(rel)
        .components()
        .all(|c| matches!(c, std::path::Component::Normal(_)))
}

fn read_bounded_file(path: &Path, max_bytes: usize) -> Result<Vec<u8>, MigrationError> {
    use std::io::Read;
    let file = File::open(path)
        .map_err(|e| MigrationError::Incomplete(format!("cannot open {}: {e}", path.display())))?;
    let limit = (max_bytes as u64).saturating_add(1);
    let mut buf = Vec::new();
    file.take(limit)
        .read_to_end(&mut buf)
        .map_err(|e| MigrationError::Incomplete(format!("cannot read {}: {e}", path.display())))?;
    if buf.is_empty() || buf.len() > max_bytes {
        return Err(MigrationError::Corrupt(format!(
            "asset size out of bounds (1..={max_bytes}): {}",
            path.display()
        )));
    }
    Ok(buf)
}

fn is_valid_iso_date(s: &str) -> bool {
    let b = s.as_bytes();
    if b.len() != 10 {
        return false;
    }
    let dashes_ok = b.get(4) == Some(&b'-') && b.get(7) == Some(&b'-');
    let digits_ok = b
        .get(0..4)
        .is_some_and(|y| y.iter().all(u8::is_ascii_digit))
        && b.get(5..7)
            .is_some_and(|m| m.iter().all(u8::is_ascii_digit))
        && b.get(8..10)
            .is_some_and(|d| d.iter().all(u8::is_ascii_digit));
    if !dashes_ok || !digits_ok {
        return false;
    }
    let month = s.get(5..7).and_then(|m| m.parse::<u32>().ok()).unwrap_or(0);
    let day = s
        .get(8..10)
        .and_then(|d| d.parse::<u32>().ok())
        .unwrap_or(0);
    (1..=12).contains(&month) && (1..=31).contains(&day)
}

fn canonical_graph_node_value(raw: &str) -> String {
    raw.trim()
        .chars()
        .filter(|c| !c.is_control())
        .flat_map(char::to_lowercase)
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn opt_bool_flag(obj: &serde_json::Map<String, Value>, key: &str, default: bool) -> bool {
    match obj.get(key) {
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_i64().is_some_and(|v| v != 0),
        _ => default,
    }
}

fn req_bool_flag(
    obj: &serde_json::Map<String, Value>,
    key: &str,
    kind: &str,
) -> Result<bool, MigrationError> {
    match obj.get(key) {
        Some(Value::Bool(b)) => Ok(*b),
        Some(Value::Number(n)) => n
            .as_i64()
            .map(|v| v != 0)
            .ok_or_else(|| MigrationError::Corrupt(format!("{kind} invalid {key}"))),
        _ => Err(MigrationError::Corrupt(format!("{kind} missing {key}"))),
    }
}

fn opt_string_vec(obj: &serde_json::Map<String, Value>, key: &str) -> Vec<String> {
    obj.get(key)
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

fn req_nonempty_str<'a>(
    obj: &'a serde_json::Map<String, Value>,
    key: &str,
    kind: &str,
) -> Result<&'a str, MigrationError> {
    obj.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| MigrationError::Corrupt(format!("{kind} missing {key}")))
}

struct StagedVisualAsset {
    asset_id: String,
    category: String,
    variant: String,
    display_name: String,
    caption_template: String,
    tags_json: String,
    priority: i64,
    enabled: i64,
    sha256: String,
    mime_type: String,
    byte_size: i64,
    file_rel_path: String,
    created_at_ms: i64,
    updated_at_ms: i64,
}

fn stage_visual_asset(
    data_dir: &Path,
    bundle_dir: Option<&Path>,
    row: &Row,
    now: i64,
) -> Result<StagedVisualAsset, MigrationError> {
    let obj = row
        .payload
        .as_object()
        .ok_or_else(|| MigrationError::Corrupt("visual_asset payload must be object".into()))?;
    let asset_id = req_nonempty_str(obj, "asset_id", "visual_asset")?;
    if !visual_assets::is_valid_asset_id(asset_id) {
        return Err(MigrationError::Corrupt(format!(
            "invalid visual_asset asset_id: {asset_id}"
        )));
    }
    let category = req_nonempty_str(obj, "category", "visual_asset")?;
    if !matches!(
        category,
        "body_3view" | "face_sheet" | "hairstyle" | "outfit" | "prop" | "scene"
    ) {
        return Err(MigrationError::Corrupt(format!(
            "invalid visual_asset category: {category}"
        )));
    }
    let display_name_raw = req_nonempty_str(obj, "display_name", "visual_asset")?;
    let display_name = visual_assets::sanitize_short_text(display_name_raw, 80);
    if display_name.is_empty() {
        return Err(MigrationError::Corrupt(
            "visual_asset display_name empty after sanitize".into(),
        ));
    }
    let variant =
        visual_assets::sanitize_variant(obj.get("variant").and_then(Value::as_str).unwrap_or(""));
    let caption_template = visual_assets::sanitize_short_text(
        obj.get("caption_template")
            .and_then(Value::as_str)
            .unwrap_or(""),
        200,
    );
    let tags = visual_assets::sanitize_tags(&opt_string_vec(obj, "tags"));
    let tags_json = serde_json::to_string(&tags)
        .map_err(|e| MigrationError::Corrupt(format!("visual_asset tags serialize: {e}")))?;
    let priority = obj
        .get("priority")
        .and_then(Value::as_i64)
        .unwrap_or(100)
        .clamp(-1000, 10_000);
    let enabled = i64::from(opt_bool_flag(obj, "enabled", true));
    let created_at_ms = obj
        .get("created_at_ms")
        .and_then(Value::as_i64)
        .or(row.occurred_ms)
        .unwrap_or(now);
    let updated_at_ms = obj
        .get("updated_at_ms")
        .and_then(Value::as_i64)
        .unwrap_or(created_at_ms);

    let bytes = if let Some(rel_raw) = obj
        .get("source_rel_path")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        if !is_safe_relative_path(rel_raw) {
            return Err(MigrationError::Unauthorized(format!(
                "unsafe visual_asset source_rel_path: {rel_raw}"
            )));
        }
        let bdir = bundle_dir.ok_or_else(|| {
            MigrationError::Incomplete(
                "visual_asset source_rel_path requires bundle directory".into(),
            )
        })?;
        let canon = ensure_contained(bdir, &bdir.join(rel_raw))?;
        read_bounded_file(&canon, visual_assets::MAX_VISUAL_ASSET_BYTES)?
    } else if let Some(b64_raw) = obj
        .get("data_base64")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        visual_assets::decode_image_base64(b64_raw)
            .map_err(|_| MigrationError::Corrupt("invalid visual_asset data_base64".into()))?
    } else {
        return Err(MigrationError::Corrupt(
            "visual_asset missing source_rel_path or data_base64".into(),
        ));
    };

    let fmt = silian_memory::sniff_image_format(&bytes).ok_or_else(|| {
        MigrationError::Corrupt(format!(
            "unsupported visual_asset image magic bytes for {asset_id}"
        ))
    })?;
    let sha256 = sha256_hex(&bytes);
    let mime_type = fmt.mime().to_owned();
    let byte_size = i64::try_from(bytes.len())
        .map_err(|_| MigrationError::Corrupt("visual_asset byte_size overflow".into()))?;
    let file_rel_path = format!(
        "{}/{asset_id}.{}",
        visual_assets::VISUAL_ASSETS_SUBDIR,
        fmt.ext()
    );

    let assets_dir = data_dir.join(visual_assets::VISUAL_ASSETS_SUBDIR);
    visual_assets::ensure_private_dir(&assets_dir)
        .map_err(|_| MigrationError::Unavailable("cannot create visual-assets directory".into()))?;
    let tmp_path = assets_dir.join(format!(".tmp-{asset_id}-{}-{}", std::process::id(), uid()));
    let final_path = data_dir.join(&file_rel_path);
    std::fs::write(&tmp_path, &bytes)
        .map_err(|e| MigrationError::Unavailable(format!("write visual asset tmp: {e}")))?;
    visual_assets::secure_file(&tmp_path);
    if let Err(e) = std::fs::rename(&tmp_path, &final_path) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(MigrationError::Unavailable(format!(
            "rename visual asset {}: {e}",
            final_path.display()
        )));
    }

    Ok(StagedVisualAsset {
        asset_id: asset_id.to_owned(),
        category: category.to_owned(),
        variant,
        display_name,
        caption_template,
        tags_json,
        priority,
        enabled,
        sha256,
        mime_type,
        byte_size,
        file_rel_path,
        created_at_ms,
        updated_at_ms,
    })
}

fn upsert_memory_meta_and_disclosure_in_tx(
    tx: &Transaction,
    instance: &str,
    id: &str,
    person_opt: Option<&str>,
    payload: &Value,
    known: i64,
) -> Result<(), MigrationError> {
    let Some(obj) = payload.as_object() else {
        return Ok(());
    };
    let has_meta = [
        "atom_type",
        "importance_bp",
        "confidence_bp",
        "decay_type",
        "ttl_days",
        "pinned",
        "entities",
        "topics",
    ]
    .iter()
    .any(|k| obj.get(*k).is_some_and(|v| !v.is_null()));

    if has_meta {
        let atom_type = obj
            .get("atom_type")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("unknown");
        if !matches!(
            atom_type,
            "episodic"
                | "factual"
                | "relational"
                | "preference"
                | "planned"
                | "summary"
                | "unknown"
        ) {
            return Err(MigrationError::Corrupt(format!(
                "invalid memory atom_type: {atom_type}"
            )));
        }
        let importance_bp = obj
            .get("importance_bp")
            .and_then(Value::as_i64)
            .unwrap_or(5000)
            .clamp(0, 10_000);
        let confidence_bp = obj
            .get("confidence_bp")
            .and_then(Value::as_i64)
            .unwrap_or(7000)
            .clamp(0, 10_000);
        let decay_type = obj
            .get("decay_type")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("exponential");
        if !matches!(decay_type, "exponential" | "linear" | "step") {
            return Err(MigrationError::Corrupt(format!(
                "invalid memory decay_type: {decay_type}"
            )));
        }
        let ttl_days = obj
            .get("ttl_days")
            .and_then(Value::as_i64)
            .unwrap_or(30)
            .clamp(1, 36_500);
        let pinned = i64::from(opt_bool_flag(obj, "pinned", false));
        let entities_json = serde_json::to_string(&opt_string_vec(obj, "entities"))
            .map_err(|e| MigrationError::Corrupt(format!("entities serialize: {e}")))?;
        let topics_json = serde_json::to_string(&opt_string_vec(obj, "topics"))
            .map_err(|e| MigrationError::Corrupt(format!("topics serialize: {e}")))?;

        tx.execute(
            "insert into memory_meta(
                instance,kind,id,atom_type,importance_bp,confidence_bp,
                decay_type,ttl_days,status,reinforcement_count,last_accessed_at,
                pinned,entities_json,topics_json
             ) values(?1,'memory',?2,?3,?4,?5,?6,?7,'active',0,?8,?9,?10,?11)
             on conflict(instance,kind,id) do update set
                atom_type=excluded.atom_type,
                importance_bp=excluded.importance_bp,
                confidence_bp=excluded.confidence_bp,
                decay_type=excluded.decay_type,
                ttl_days=excluded.ttl_days,
                status='active',
                last_accessed_at=max(memory_meta.last_accessed_at, excluded.last_accessed_at),
                pinned=excluded.pinned,
                entities_json=excluded.entities_json,
                topics_json=excluded.topics_json",
            params![
                instance,
                id,
                atom_type,
                importance_bp,
                confidence_bp,
                decay_type,
                ttl_days,
                known,
                pinned,
                entities_json,
                topics_json,
            ],
        )
        .map_err(|e| MigrationError::Unavailable(e.to_string()))?;
    }

    if let Some(level) = obj
        .get("disclosure_level")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        if !matches!(
            level,
            "private_strict" | "shareable_profile" | "public_room"
        ) {
            return Err(MigrationError::Corrupt(format!(
                "invalid memory disclosure_level: {level}"
            )));
        }
        let category = obj
            .get("disclosure_category")
            .or_else(|| obj.get("category"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("general");
        if !matches!(
            category,
            "nickname" | "preference" | "hobby" | "public_trait" | "general"
        ) {
            return Err(MigrationError::Corrupt(format!(
                "invalid memory disclosure category: {category}"
            )));
        }
        let classified_by = obj
            .get("classified_by")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("system");
        if !matches!(
            classified_by,
            "system" | "deliberate" | "summarize" | "admin" | "user"
        ) {
            return Err(MigrationError::Corrupt(format!(
                "invalid memory disclosure classified_by: {classified_by}"
            )));
        }
        let effective_person = obj
            .get("person_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .or(person_opt);
        if let Some(pid) = effective_person {
            tx.execute(
                "insert into memory_disclosure(
                    instance,kind,id,person_id,disclosure_level,category,classified_by,updated_at
                 ) values(?1,'memory',?2,?3,?4,?5,?6,?7)
                 on conflict(instance,kind,id) do update set
                    person_id=excluded.person_id,
                    disclosure_level=excluded.disclosure_level,
                    category=excluded.category,
                    classified_by=excluded.classified_by,
                    updated_at=excluded.updated_at",
                params![instance, id, pid, level, category, classified_by, known],
            )
            .map_err(|e| MigrationError::Unavailable(e.to_string()))?;
        }
    }
    Ok(())
}

fn resolve_scope<'a>(profile: &'a MigrationProfile, scope: &str) -> Option<&'a ScopeMapping> {
    profile.scope_map.get(scope)
}

fn ensure_conversation_for_scope(
    tx: &Transaction,
    profile: &MigrationProfile,
    mapping: &ScopeMapping,
) -> Result<(), MigrationError> {
    tx.execute(
        "insert or ignore into conversations(id,kind) values(?1,?2)",
        params![mapping.conversation_id, mapping.kind],
    )
    .map_err(|e| MigrationError::Unavailable(e.to_string()))?;

    let is_local = profile.route_instance == "local:dev" && profile.self_id == "local";
    let ch_kind = if is_local { "local" } else { "onebot" };
    let peer_kind = mapping
        .peer_kind
        .as_deref()
        .unwrap_or(mapping.kind.as_str());
    let peer_id = mapping
        .peer_id
        .as_deref()
        .unwrap_or(mapping.conversation_id.as_str());
    tx.execute(
        "insert or ignore into conversation_routes values(?1,?2,?3,?4,?5,?6)",
        params![
            mapping.conversation_id,
            ch_kind,
            profile.route_instance,
            profile.self_id,
            peer_kind,
            peer_id
        ],
    )
    .map_err(|e| MigrationError::Unavailable(e.to_string()))?;

    if mapping.kind == "group" {
        tx.execute(
            "insert or ignore into group_policies(conversation,enabled,require_mention,cooldown_ms,last_reply_at)
             values(?1,1,0,0,null)",
            [&mapping.conversation_id],
        )
        .map_err(|e| MigrationError::Unavailable(e.to_string()))?;
    }

    if let Some(actor) = &mapping.actor_id {
        tx.execute("insert or ignore into actors(id) values(?1)", [actor])
            .map_err(|e| MigrationError::Unavailable(e.to_string()))?;
        tx.execute(
            "insert or ignore into members(conversation,actor,since,until) values(?1,?2,0,null)",
            params![mapping.conversation_id, actor],
        )
        .map_err(|e| MigrationError::Unavailable(e.to_string()))?;
        if let Some(person) = &mapping.person_id {
            tx.execute(
                "insert or ignore into memory_bindings(actor,person) values(?1,?2)",
                params![actor, person],
            )
            .map_err(|e| MigrationError::Unavailable(e.to_string()))?;
        }
    }
    for m in &mapping.members {
        tx.execute("insert or ignore into actors(id) values(?1)", [m])
            .map_err(|e| MigrationError::Unavailable(e.to_string()))?;
        tx.execute(
            "insert or ignore into members(conversation,actor,since,until) values(?1,?2,0,null)",
            params![mapping.conversation_id, m],
        )
        .map_err(|e| MigrationError::Unavailable(e.to_string()))?;
    }
    Ok(())
}

impl Store {
    /// Open or initialize an isolated migration work/candidate directory WITHOUT seeding
    /// local development actors (`a`/`b`/`dm-a`/`dm-b`/`g`) or default `act:photo` genesis.
    pub fn open_migration(dir: &Path) -> Result<Self, MigrationError> {
        std::fs::create_dir_all(dir)
            .map_err(|e| MigrationError::Unavailable(format!("create_dir_all: {e}")))?;
        let lock = File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(dir.join("writer.lock"))
            .map_err(|e| MigrationError::Unavailable(format!("lock open: {e}")))?;
        lock.try_lock().map_err(|_| {
            MigrationError::Unavailable("concurrent writer holds directory lock".into())
        })?;
        let mut conn = Connection::open(dir.join("silian.db"))
            .map_err(|e| MigrationError::Unavailable(format!("sqlite open: {e}")))?;
        let version: i64 = conn
            .query_row("pragma user_version", [], |r| r.get(0))
            .map_err(|e| MigrationError::Corrupt(e.to_string()))?;
        let empty: bool = conn
            .query_row("select not exists(select 1 from sqlite_schema)", [], |r| {
                r.get(0)
            })
            .map_err(|e| MigrationError::Corrupt(e.to_string()))?;
        if !(matches!(version, 1..=24) || version == 0 && empty) {
            return Err(MigrationError::Unsupported(format!(
                "unsupported sqlite user_version={version}"
            )));
        }
        let integrity: String = conn
            .query_row("pragma integrity_check", [], |r| r.get(0))
            .map_err(|e| MigrationError::Corrupt(e.to_string()))?;
        if integrity != "ok" {
            return Err(MigrationError::Corrupt(
                "sqlite integrity_check failed".into(),
            ));
        }

        if version < 4 {
            conn.execute_batch("pragma foreign_keys=off;")
                .map_err(|e| MigrationError::Unavailable(e.to_string()))?;
        } else {
            conn.execute_batch("pragma foreign_keys=on;")
                .map_err(|e| MigrationError::Unavailable(e.to_string()))?;
        }
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| MigrationError::Unavailable(e.to_string()))?;

        if version == 0 {
            tx.execute_batch(include_str!("schema.sql"))
                .map_err(|e| MigrationError::Unavailable(e.to_string()))?;
            // Strip local dev seeds from a pure migration work directory!
            tx.execute_batch("delete from members; delete from conversations; delete from actors;")
                .map_err(|e| MigrationError::Unavailable(e.to_string()))?;
            tx.execute_batch(include_str!("v2.sql"))
                .map_err(|e| MigrationError::Unavailable(e.to_string()))?;
            history::baseline(&tx).map_err(|e| MigrationError::Corrupt(e.to_string()))?;
            tx.execute_batch(include_str!("v3.sql"))
                .map_err(|e| MigrationError::Unavailable(e.to_string()))?;
            decision::append(&tx, json!({"migration": 3, "instance": uid()}))
                .map_err(|e| MigrationError::Unavailable(format!("{e:?}")))?;
            tx.execute_batch(include_str!("v4.sql"))
                .map_err(|e| MigrationError::Unavailable(e.to_string()))?;
            decision::append(&tx, json!({"migration": 4, "instance": uid()}))
                .map_err(|e| MigrationError::Unavailable(format!("{e:?}")))?;
            tx.execute_batch(include_str!("v5.sql"))
                .map_err(|e| MigrationError::Unavailable(e.to_string()))?;
            decision::append(&tx, json!({"migration": 5, "instance": uid()}))
                .map_err(|e| MigrationError::Unavailable(format!("{e:?}")))?;
            tx.execute_batch(include_str!("v6.sql"))
                .map_err(|e| MigrationError::Unavailable(e.to_string()))?;
            decision::append(&tx, json!({"migration": 6, "instance": uid()}))
                .map_err(|e| MigrationError::Unavailable(format!("{e:?}")))?;
            tx.execute_batch(include_str!("v7.sql"))
                .map_err(|e| MigrationError::Unavailable(e.to_string()))?;
            decision::append(&tx, json!({"migration": 7, "instance": uid()}))
                .map_err(|e| MigrationError::Unavailable(format!("{e:?}")))?;
            tx.execute_batch(include_str!("v8.sql"))
                .map_err(|e| MigrationError::Unavailable(e.to_string()))?;
            decision::append(&tx, json!({"migration": 8, "instance": uid()}))
                .map_err(|e| MigrationError::Unavailable(format!("{e:?}")))?;
            tx.execute_batch(include_str!("v9.sql"))
                .map_err(|e| MigrationError::Unavailable(e.to_string()))?;
            decision::append(&tx, json!({"migration": 9, "instance": uid()}))
                .map_err(|e| MigrationError::Unavailable(format!("{e:?}")))?;
            tx.execute_batch(include_str!("v10.sql"))
                .map_err(|e| MigrationError::Unavailable(e.to_string()))?;
            decision::append(&tx, json!({"migration": 10, "instance": uid()}))
                .map_err(|e| MigrationError::Unavailable(format!("{e:?}")))?;
            tx.execute_batch(include_str!("v11.sql"))
                .map_err(|e| MigrationError::Unavailable(e.to_string()))?;
            decision::append(&tx, json!({"migration": 11, "instance": uid()}))
                .map_err(|e| MigrationError::Unavailable(format!("{e:?}")))?;
            tx.execute_batch(include_str!("v12.sql"))
                .map_err(|e| MigrationError::Unavailable(e.to_string()))?;
            decision::append(&tx, json!({"migration": 12, "instance": uid()}))
                .map_err(|e| MigrationError::Unavailable(format!("{e:?}")))?;
            tx.execute_batch(include_str!("v13.sql"))
                .map_err(|e| MigrationError::Unavailable(e.to_string()))?;
            decision::append(&tx, json!({"migration": 13, "instance": uid()}))
                .map_err(|e| MigrationError::Unavailable(format!("{e:?}")))?;
            tx.execute_batch(include_str!("v14.sql"))
                .map_err(|e| MigrationError::Unavailable(e.to_string()))?;
            decision::append(&tx, json!({"migration": 14, "instance": uid()}))
                .map_err(|e| MigrationError::Unavailable(format!("{e:?}")))?;
            tx.execute_batch(include_str!("v15.sql"))
                .map_err(|e| MigrationError::Unavailable(e.to_string()))?;
            decision::append(&tx, json!({"migration": 15, "instance": uid()}))
                .map_err(|e| MigrationError::Unavailable(format!("{e:?}")))?;
            tx.execute_batch(include_str!("v16.sql"))
                .map_err(|e| MigrationError::Unavailable(e.to_string()))?;
            decision::append(&tx, json!({"migration": 16, "instance": uid()}))
                .map_err(|e| MigrationError::Unavailable(format!("{e:?}")))?;
            tx.execute_batch(include_str!("v17.sql"))
                .map_err(|e| MigrationError::Unavailable(e.to_string()))?;
            decision::append(&tx, json!({"migration": 17, "instance": uid()}))
                .map_err(|e| MigrationError::Unavailable(format!("{e:?}")))?;
            tx.execute_batch(include_str!("v18.sql"))
                .map_err(|e| MigrationError::Unavailable(e.to_string()))?;
            decision::append(&tx, json!({"migration": 18, "instance": uid()}))
                .map_err(|e| MigrationError::Unavailable(format!("{e:?}")))?;
            tx.execute_batch(include_str!("v19.sql"))
                .map_err(|e| MigrationError::Unavailable(e.to_string()))?;
            decision::append(&tx, json!({"migration": 19, "instance": uid()}))
                .map_err(|e| MigrationError::Unavailable(format!("{e:?}")))?;
            tx.execute_batch(include_str!("v20.sql"))
                .map_err(|e| MigrationError::Unavailable(e.to_string()))?;
            decision::append(&tx, json!({"migration": 20, "instance": uid()}))
                .map_err(|e| MigrationError::Unavailable(format!("{e:?}")))?;
            tx.execute_batch(include_str!("v21.sql"))
                .map_err(|e| MigrationError::Unavailable(e.to_string()))?;
            decision::append(&tx, json!({"migration": 21, "instance": uid()}))
                .map_err(|e| MigrationError::Unavailable(format!("{e:?}")))?;
            tx.execute_batch(include_str!("v22.sql"))
                .map_err(|e| MigrationError::Unavailable(e.to_string()))?;
            decision::append(&tx, json!({"migration": 22, "instance": uid()}))
                .map_err(|e| MigrationError::Unavailable(format!("{e:?}")))?;
            tx.execute_batch(include_str!("v23.sql"))
                .map_err(|e| MigrationError::Unavailable(e.to_string()))?;
            decision::append(&tx, json!({"migration": 23, "instance": uid()}))
                .map_err(|e| MigrationError::Unavailable(format!("{e:?}")))?;
            tx.execute_batch(include_str!("v24.sql"))
                .map_err(|e| MigrationError::Unavailable(e.to_string()))?;
            decision::append(&tx, json!({"migration": 24, "instance": uid()}))
                .map_err(|e| MigrationError::Unavailable(format!("{e:?}")))?;
            history::track(&tx).map_err(|e| MigrationError::Unavailable(e.to_string()))?;
            // Seed clean world_head (no local act:photo or initial wake!) and mark migration importing+isolated.
            tx.execute(
                "insert into world_head(id,persona_id,display_name,origin_version,world_kind,rules_version,timezone,tz_offset_ms,world_rev,last_settled_at,virtual_clock)
                 values(1,'migrated','Silian',1,'migrated',1,'Asia/Shanghai',28800000,1,0,null)",
                [],
            )
            .map_err(|e| MigrationError::Unavailable(e.to_string()))?;
            tx.execute(
                "insert into proactive_config(id,mode,target_conversation,target_actor,quiet_start_hour,quiet_end_hour,min_interval_ms,daily_budget,last_sent_at,sent_day,sent_count,shadow_day,shadow_count)
                 values(1,'off',null,null,23,8,1800000,2,null,null,0,null,0)",
                [],
            )
            .map_err(|e| MigrationError::Unavailable(e.to_string()))?;
            tx.execute(
                "insert into migration_state(id,state,manifest_digest,published_at,isolated)
                 values(1,'importing',null,null,1)",
                [],
            )
            .map_err(|e| MigrationError::Unavailable(e.to_string()))?;
        } else {
            decision::recover(&tx).map_err(|e| MigrationError::Corrupt(e.to_string()))?;
            if version < 11 {
                if version < 3 {
                    tx.execute_batch(include_str!("v3.sql"))
                        .map_err(|e| MigrationError::Unavailable(e.to_string()))?;
                    decision::append(&tx, json!({"migration": 3, "instance": uid()}))
                        .map_err(|e| MigrationError::Unavailable(format!("{e:?}")))?;
                }
                if version < 4 {
                    tx.execute_batch(include_str!("v4.sql"))
                        .map_err(|e| MigrationError::Unavailable(e.to_string()))?;
                    decision::append(&tx, json!({"migration": 4, "instance": uid()}))
                        .map_err(|e| MigrationError::Unavailable(format!("{e:?}")))?;
                }
                if version < 5 {
                    tx.execute_batch(include_str!("v5.sql"))
                        .map_err(|e| MigrationError::Unavailable(e.to_string()))?;
                    decision::append(&tx, json!({"migration": 5, "instance": uid()}))
                        .map_err(|e| MigrationError::Unavailable(format!("{e:?}")))?;
                }
                if version < 6 {
                    tx.execute_batch(include_str!("v6.sql"))
                        .map_err(|e| MigrationError::Unavailable(e.to_string()))?;
                    decision::append(&tx, json!({"migration": 6, "instance": uid()}))
                        .map_err(|e| MigrationError::Unavailable(format!("{e:?}")))?;
                }
                if version < 7 {
                    tx.execute_batch(include_str!("v7.sql"))
                        .map_err(|e| MigrationError::Unavailable(e.to_string()))?;
                    decision::append(&tx, json!({"migration": 7, "instance": uid()}))
                        .map_err(|e| MigrationError::Unavailable(format!("{e:?}")))?;
                }
                if version < 8 {
                    tx.execute_batch(include_str!("v8.sql"))
                        .map_err(|e| MigrationError::Unavailable(e.to_string()))?;
                    decision::append(&tx, json!({"migration": 8, "instance": uid()}))
                        .map_err(|e| MigrationError::Unavailable(format!("{e:?}")))?;
                }
                if version < 9 {
                    tx.execute_batch(include_str!("v9.sql"))
                        .map_err(|e| MigrationError::Unavailable(e.to_string()))?;
                    decision::append(&tx, json!({"migration": 9, "instance": uid()}))
                        .map_err(|e| MigrationError::Unavailable(format!("{e:?}")))?;
                }
                if version < 10 {
                    tx.execute_batch(include_str!("v10.sql"))
                        .map_err(|e| MigrationError::Unavailable(e.to_string()))?;
                    decision::append(&tx, json!({"migration": 10, "instance": uid()}))
                        .map_err(|e| MigrationError::Unavailable(format!("{e:?}")))?;
                }
                tx.execute_batch(include_str!("v11.sql"))
                    .map_err(|e| MigrationError::Unavailable(e.to_string()))?;
                decision::append(&tx, json!({"migration": 11, "instance": uid()}))
                    .map_err(|e| MigrationError::Unavailable(format!("{e:?}")))?;
            }
            if version < 12 {
                tx.execute_batch(include_str!("v12.sql"))
                    .map_err(|e| MigrationError::Unavailable(e.to_string()))?;
                decision::append(&tx, json!({"migration": 12, "instance": uid()}))
                    .map_err(|e| MigrationError::Unavailable(format!("{e:?}")))?;
            }
            if version < 13 {
                tx.execute_batch(include_str!("v13.sql"))
                    .map_err(|e| MigrationError::Unavailable(e.to_string()))?;
                decision::append(&tx, json!({"migration": 13, "instance": uid()}))
                    .map_err(|e| MigrationError::Unavailable(format!("{e:?}")))?;
            }
            if version < 14 {
                tx.execute_batch(include_str!("v14.sql"))
                    .map_err(|e| MigrationError::Unavailable(e.to_string()))?;
                decision::append(&tx, json!({"migration": 14, "instance": uid()}))
                    .map_err(|e| MigrationError::Unavailable(format!("{e:?}")))?;
            }
            if version < 15 {
                tx.execute_batch(include_str!("v15.sql"))
                    .map_err(|e| MigrationError::Unavailable(e.to_string()))?;
                decision::append(&tx, json!({"migration": 15, "instance": uid()}))
                    .map_err(|e| MigrationError::Unavailable(format!("{e:?}")))?;
            }
            if version < 16 {
                tx.execute_batch(include_str!("v16.sql"))
                    .map_err(|e| MigrationError::Unavailable(e.to_string()))?;
                decision::append(&tx, json!({"migration": 16, "instance": uid()}))
                    .map_err(|e| MigrationError::Unavailable(format!("{e:?}")))?;
            }
            if version < 17 {
                tx.execute_batch(include_str!("v17.sql"))
                    .map_err(|e| MigrationError::Unavailable(e.to_string()))?;
                decision::append(&tx, json!({"migration": 17, "instance": uid()}))
                    .map_err(|e| MigrationError::Unavailable(format!("{e:?}")))?;
            }
            if version < 18 {
                tx.execute_batch(include_str!("v18.sql"))
                    .map_err(|e| MigrationError::Unavailable(e.to_string()))?;
                decision::append(&tx, json!({"migration": 18, "instance": uid()}))
                    .map_err(|e| MigrationError::Unavailable(format!("{e:?}")))?;
            }
            if version < 19 {
                tx.execute_batch(include_str!("v19.sql"))
                    .map_err(|e| MigrationError::Unavailable(e.to_string()))?;
                decision::append(&tx, json!({"migration": 19, "instance": uid()}))
                    .map_err(|e| MigrationError::Unavailable(format!("{e:?}")))?;
            }
            if version < 20 {
                tx.execute_batch(include_str!("v20.sql"))
                    .map_err(|e| MigrationError::Unavailable(e.to_string()))?;
                decision::append(&tx, json!({"migration": 20, "instance": uid()}))
                    .map_err(|e| MigrationError::Unavailable(format!("{e:?}")))?;
            }
            if version < 21 {
                tx.execute_batch(include_str!("v21.sql"))
                    .map_err(|e| MigrationError::Unavailable(e.to_string()))?;
                decision::append(&tx, json!({"migration": 21, "instance": uid()}))
                    .map_err(|e| MigrationError::Unavailable(format!("{e:?}")))?;
            }
            if version < 22 {
                tx.execute_batch(include_str!("v22.sql"))
                    .map_err(|e| MigrationError::Unavailable(e.to_string()))?;
                decision::append(&tx, json!({"migration": 22, "instance": uid()}))
                    .map_err(|e| MigrationError::Unavailable(format!("{e:?}")))?;
            }
            if version < 23 {
                tx.execute_batch(include_str!("v23.sql"))
                    .map_err(|e| MigrationError::Unavailable(e.to_string()))?;
                decision::append(&tx, json!({"migration": 23, "instance": uid()}))
                    .map_err(|e| MigrationError::Unavailable(format!("{e:?}")))?;
            }
            if version < 24 {
                tx.execute_batch(include_str!("v24.sql"))
                    .map_err(|e| MigrationError::Unavailable(e.to_string()))?;
                decision::append(&tx, json!({"migration": 24, "instance": uid()}))
                    .map_err(|e| MigrationError::Unavailable(format!("{e:?}")))?;
            }
            history::track(&tx).map_err(|e| MigrationError::Unavailable(e.to_string()))?;
            if version < 9 {
                memory_infra::backfill_v9_in_tx(&tx, 0)
                    .map_err(|e| MigrationError::Unavailable(format!("v9 backfill: {e:?}")))?;
            }
            if version < 11 {
                world::backfill_v11_in_tx(&tx, 0)
                    .map_err(|e| MigrationError::Unavailable(format!("v11 backfill: {e:?}")))?;
            }
            tx.execute(
                "insert or ignore into migration_state(id,state,manifest_digest,published_at,isolated)
                 values(1,'importing',null,null,1)",
                [],
            )
            .map_err(|e| MigrationError::Unavailable(e.to_string()))?;
        }

        let term: i64 = tx
            .query_row(
                "update metadata set writer_term=writer_term+1 where domain='local' returning writer_term",
                [],
                |r| r.get(0),
            )
            .map_err(|e| MigrationError::Unavailable(e.to_string()))?;
        history::flush(&tx).map_err(|e| MigrationError::Unavailable(format!("{e:?}")))?;
        tx.commit()
            .map_err(|e| MigrationError::Unavailable(e.to_string()))?;
        conn.execute_batch("pragma foreign_keys=on; pragma journal_mode=wal;")
            .map_err(|e| MigrationError::Unavailable(e.to_string()))?;
        Ok(Self {
            internal_grants: Default::default(),
            membership: None,
            group_sync: Mutex::new(Default::default()),
            onebot_routes: Mutex::new(Default::default()),
            typing_status: Mutex::new(Default::default()),
            group_decline_until: Mutex::new(Default::default()),
            input_addressing: Mutex::new(Default::default()),
            actor_rate_window: Mutex::new(Default::default()),
            pending_member_refreshes: Mutex::new(Vec::new()),
            debug_conversations: Mutex::new(Default::default()),
            private_nicks: Mutex::new(Default::default()),
            heartbeat_last_persisted: Mutex::new(Default::default()),
            unauth_last_recorded: Mutex::new(Default::default()),
            unauth_req_last_recorded: Mutex::new(Default::default()),
            delivery_retry_after: Mutex::new(Default::default()),
            hybrid_prefilter_k: AtomicUsize::new(24),
            memory_cfg: Mutex::new(MemoryInfraConfig::default()),
            cache: Mutex::new(memory::MemoryCache::default()),
            db: Mutex::new(conn),
            data_dir: dir.to_path_buf(),
            term,
            _lock: lock,
        })
    }

    pub fn is_migration_isolated(&self) -> Result<bool, Error> {
        let c = self.db.lock().map_err(|_| Error::Unavailable)?;
        db(c.query_row(
            "select exists(select 1 from migration_state where isolated=1 or state<>'active')",
            [],
            |r| r.get(0),
        ))
    }

    pub fn clear_migration_isolation_for_shadow_test(&self) -> Result<(), Error> {
        self.write(|tx| {
            db(tx.execute("update migration_state set isolated=0 where id=1", []))?;
            Ok(())
        })
    }

    pub fn read_event_body(&self, message_id: &str) -> Result<String, Error> {
        let c = self.db.lock().map_err(|_| Error::Unavailable)?;
        db(c.query_row(
            "select body from events where message_id=?1",
            [message_id],
            |r| r.get(0),
        ))
    }

    /// Export conversation history with anchored `_checkpoint` markers restored at their original
    /// anchor positions (never exposing deleted message bodies). Used for migration/restore verification.
    pub fn export_history_with_checkpoints(&self, conversation: &str) -> Result<Vec<Value>, Error> {
        let c = self.db.lock().map_err(|_| Error::Unavailable)?;
        let mut ev_stmt = db(c.prepare(
            "select e.seq,e.message_id,e.kind,e.body,coalesce(s.state,'active')
             from events e
             left join memory_sources s on s.kind='message' and s.id=e.message_id
             where e.conversation=?1 and e.kind in ('user_message','assistant_message')
             order by e.seq",
        ))?;
        let evs: Vec<(i64, String, String, String, String)> = db(db(ev_stmt
            .query_map([conversation], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
            }))?
        .collect())?;

        let mut cp_stmt = db(c.prepare(
            "select anchor_seq,anchor_message_id,checkpoint_id from history_checkpoints
             where conversation=?1 and status='anchored'
             order by anchor_seq,checkpoint_id",
        ))?;
        let cps: Vec<(i64, String, String)> = db(db(
            cp_stmt.query_map([conversation], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        )?
        .collect())?;

        let mut out = Vec::new();
        for (seq, mid, kind, body, mstate) in evs {
            if mstate == "active" {
                let role = if kind == "user_message" {
                    "user"
                } else {
                    "assistant"
                };
                out.push(json!({
                    "role": role,
                    "message_id": mid,
                    "seq": seq,
                    "content": body,
                }));
            }
            for (aseq, amid, cpid) in &cps {
                if *aseq == seq && *amid == mid {
                    out.push(json!({
                        "role": "_checkpoint",
                        "anchor_message_id": amid,
                        "anchor_seq": aseq,
                        "content": { "id": cpid },
                    }));
                }
            }
        }
        Ok(out)
    }

    /// Explicit auditable production activation for P7-08/P7-09: verifies `verified_shadow` state
    /// and an operator approval artifact referencing `manifest_digest` + `live_e2e_digest`, writes
    /// an auditable journal entry, and transitions `isolated=0, state='active'`.
    pub fn activate_candidate(dir: &Path, approval_path: &Path) -> Result<Value, MigrationError> {
        let approval_bytes = std::fs::read(approval_path).map_err(|e| {
            MigrationError::Unauthorized(format!(
                "cannot read activation approval {}: {e}",
                approval_path.display()
            ))
        })?;
        let approval_digest = sha256_hex(&approval_bytes);
        let approval: Value = serde_json::from_slice(&approval_bytes)
            .map_err(|e| MigrationError::Corrupt(format!("invalid approval JSON: {e}")))?;
        let expected_manifest = approval
            .get("manifest_digest")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
            .ok_or_else(|| {
                MigrationError::Unauthorized("approval missing manifest_digest".into())
            })?;
        let live_e2e_digest = approval
            .get("live_e2e_digest")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
            .ok_or_else(|| {
                MigrationError::Unauthorized("approval missing live_e2e_digest".into())
            })?;
        let operator = approval
            .get("approved_by")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
            .ok_or_else(|| MigrationError::Unauthorized("approval missing approved_by".into()))?;

        let store = Store::open(dir).map_err(|e| MigrationError::Corrupt(e.to_string()))?;
        let now = now_ms();
        store
            .write(|tx| {
                let row: Option<(String, Option<String>, i64)> = db(tx
                    .query_row(
                        "select state,manifest_digest,isolated from migration_state where id=1",
                        [],
                        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                    )
                    .optional())?;
                let Some((state, mdigest, isolated)) = row else {
                    return Err(Error::Invalid);
                };
                if state != "verified_shadow" || isolated != 1 || mdigest.as_deref() != Some(expected_manifest) {
                    return Err(Error::Conflict);
                }
                db(tx.execute(
                    "update migration_state set state='active',isolated=0,published_at=?1 where id=1",
                    [now],
                ))?;
                decision::append(
                    tx,
                    json!({
                        "migration_activated": true,
                        "manifest_digest": expected_manifest,
                        "live_e2e_digest": live_e2e_digest,
                        "approval_digest": approval_digest,
                        "approved_by": operator,
                        "at": now,
                    }),
                )?;
                Ok(())
            })
            .map_err(|e| MigrationError::Conflict(format!("activation rejected: {e:?}")))?;
        Ok(json!({
            "ok": true,
            "state": "active",
            "isolated": false,
            "manifest_digest": expected_manifest,
            "live_e2e_digest": live_e2e_digest,
            "approval_digest": approval_digest,
            "approved_by": operator,
            "activated_at": now,
        }))
    }

    /// P6 `inspect`: strictly read-only scan of restored Si directory + profile -> deterministic bundle.
    pub fn inspect_source(
        source: &Path,
        profile_path: &Path,
        out_bundle: &Path,
    ) -> Result<Value, MigrationError> {
        if !source.is_dir() {
            return Err(MigrationError::Incomplete(format!(
                "source directory not found: {}",
                source.display()
            )));
        }
        let profile_bytes = std::fs::read(profile_path).map_err(|e| {
            MigrationError::Incomplete(format!(
                "cannot read profile {}: {e}",
                profile_path.display()
            ))
        })?;
        let profile: MigrationProfile = serde_json::from_slice(&profile_bytes)
            .map_err(|e| MigrationError::Unsupported(format!("invalid profile JSON: {e}")))?;
        let profile_digest = sha256_hex(&profile_bytes);

        // Optional Si archive manifest verification (catches tampered digests, missing files, unproven capture methods).
        let mut capture_methods: BTreeMap<String, String> = BTreeMap::new();
        let archive_manifest_path = source.join("archive_manifest.json");
        let mut snapshot = "snapshot-v1".to_owned();
        let mut parent_digest: Option<String> = None;
        if archive_manifest_path.exists() {
            let _ = ensure_contained(source, &archive_manifest_path)?;
            let raw = std::fs::read(&archive_manifest_path)
                .map_err(|e| MigrationError::Corrupt(format!("archive manifest read: {e}")))?;
            let am: Value = serde_json::from_slice(&raw)
                .map_err(|e| MigrationError::Corrupt(format!("archive manifest JSON: {e}")))?;
            if let Some(s) = am.get("snapshot").and_then(Value::as_str) {
                snapshot = s.to_owned();
            }
            if let Some(p) = am.get("parent_digest").and_then(Value::as_str) {
                parent_digest = Some(p.to_owned());
            }
            if let Some(files) = am.get("files").and_then(Value::as_array) {
                for entry in files {
                    let rel = entry.get("path").and_then(Value::as_str).ok_or_else(|| {
                        MigrationError::Corrupt("manifest entry missing path".into())
                    })?;
                    if rel.contains("..") || rel.starts_with('/') {
                        return Err(MigrationError::Unauthorized(format!(
                            "unsafe manifest path: {rel}"
                        )));
                    }
                    let full = source.join(rel);
                    if !full.exists() {
                        return Err(MigrationError::Incomplete(format!(
                            "missing archived file: {rel}"
                        )));
                    }
                    let _ = ensure_contained(source, &full)?;
                    if let Some(expected_sha) = entry.get("sha256").and_then(Value::as_str) {
                        let actual = sha256_file(&full)?;
                        if actual != expected_sha {
                            return Err(MigrationError::Corrupt(format!(
                                "digest mismatch for {rel}: expected {expected_sha}, got {actual}"
                            )));
                        }
                    }
                    let method = entry
                        .get("capture_method")
                        .and_then(Value::as_str)
                        .unwrap_or("backup_api");
                    if profile.require_frozen_boundary
                        && method == "copy_with_sidecars"
                        && entry.get("frozen_proof").and_then(Value::as_bool) != Some(true)
                    {
                        return Err(MigrationError::Incomplete(format!(
                            "unproven copy_with_sidecars boundary for {rel}"
                        )));
                    }
                    capture_methods.insert(rel.to_owned(), method.to_owned());
                }
            }
        }

        let mut all_files = Vec::new();
        walk_sorted(source, source, &mut all_files)?;

        let mut datasets: Vec<Dataset> = Vec::new();
        let mut pages_payloads: BTreeMap<String, Vec<u8>> = BTreeMap::new();
        let mut asset_files: BTreeMap<String, Vec<u8>> = BTreeMap::new();
        let canon_root = std::fs::canonicalize(source)
            .map_err(|e| MigrationError::Unavailable(e.to_string()))?;

        for path in all_files {
            let canon = ensure_contained(source, &path)?;
            let rel = canon
                .strip_prefix(&canon_root)
                .map_err(|_| MigrationError::Unauthorized("path strip failed".into()))?
                .to_string_lossy()
                .replace('\\', "/");
            if rel == "archive_manifest.json" {
                continue;
            }
            if rel.starts_with("assets/") {
                if !is_safe_relative_path(&rel) {
                    return Err(MigrationError::Unauthorized(format!(
                        "unsafe asset path: {rel}"
                    )));
                }
                let bytes = read_bounded_file(&canon, visual_assets::MAX_VISUAL_ASSET_BYTES)?;
                asset_files.insert(rel, bytes);
                continue;
            }
            let file_digest = sha256_file(&canon)?;
            let method = capture_methods
                .get(&rel)
                .cloned()
                .unwrap_or_else(|| "backup_api".into());

            if is_sqlite_file(&canon) {
                let db_conn =
                    Connection::open_with_flags(&canon, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
                        .map_err(|e| {
                            MigrationError::Corrupt(format!("cannot open sqlite {rel}: {e}"))
                        })?;
                let tables: BTreeSet<String> = db_conn
                    .prepare("select name from sqlite_schema where type='table'")
                    .map_err(|e| MigrationError::Corrupt(e.to_string()))?
                    .query_map([], |r| r.get(0))
                    .map_err(|e| MigrationError::Corrupt(e.to_string()))?
                    .collect::<Result<_, _>>()
                    .map_err(|e| MigrationError::Corrupt(e.to_string()))?;

                if tables.contains("item") {
                    // Fixture-v1 export.db: split cleanly by (src, kind_group) so each source_instance/dataset is independent!
                    let mut grouped: BTreeMap<(String, String), Vec<Row>> = BTreeMap::new();
                    let mut stmt = db_conn
                        .prepare("select src,kind,pk,rev,scope,state,body from item order by src,kind,pk,rev")
                        .map_err(|e| MigrationError::Corrupt(e.to_string()))?;
                    let mut qrows = stmt
                        .query([])
                        .map_err(|e| MigrationError::Corrupt(e.to_string()))?;
                    while let Some(r) = qrows
                        .next()
                        .map_err(|e| MigrationError::Corrupt(e.to_string()))?
                    {
                        let src: String = r
                            .get(0)
                            .map_err(|e| MigrationError::Corrupt(e.to_string()))?;
                        let kind: String = r
                            .get(1)
                            .map_err(|e| MigrationError::Corrupt(e.to_string()))?;
                        let pk: String = r
                            .get(2)
                            .map_err(|e| MigrationError::Corrupt(e.to_string()))?;
                        let rev: i64 = r
                            .get(3)
                            .map_err(|e| MigrationError::Corrupt(e.to_string()))?;
                        let scope: String = r
                            .get(4)
                            .map_err(|e| MigrationError::Corrupt(e.to_string()))?;
                        let state: String = r
                            .get(5)
                            .map_err(|e| MigrationError::Corrupt(e.to_string()))?;
                        let body: Option<String> = r
                            .get(6)
                            .map_err(|e| MigrationError::Corrupt(e.to_string()))?;
                        let ds_name = if kind == "action" {
                            "actions".to_owned()
                        } else {
                            "memory".to_owned()
                        };
                        let entry = grouped.entry((src, ds_name)).or_default();
                        let pos = (entry.len() as u64) + 1;
                        entry.push(Row {
                            pos,
                            kind,
                            old_id: pk,
                            rev: rev.max(0) as u64,
                            state,
                            scope,
                            payload: body.map(Value::String).unwrap_or(Value::Null),
                            refs: Vec::new(),
                            occurred_ms: None,
                            received_ms: None,
                            known_ms: None,
                            sent_ms: None,
                            speaker: None,
                        });
                    }
                    for ((src_inst, ds_name), rows) in grouped {
                        let to = rows.len() as u64;
                        let page_file = format!("pages/{src_inst}_{ds_name}.json");
                        let page_bytes = serde_json::to_vec_pretty(&rows)
                            .map_err(|e| MigrationError::Corrupt(e.to_string()))?;
                        let page_digest = sha256_hex(&page_bytes);
                        pages_payloads.insert(page_file.clone(), page_bytes);
                        datasets.push(Dataset {
                            source_instance: src_inst,
                            dataset: ds_name,
                            schema_id: "fixture.v1".into(),
                            source_file: rel.clone(),
                            file_digest: file_digest.clone(),
                            capture_method: method.clone(),
                            from: 0,
                            to,
                            delete_through: to,
                            proof_type: "frozen_snapshot".into(),
                            page_file,
                            page_digest,
                        });
                    }
                } else if tables.contains("divination_record") && tables.contains("schema_meta") {
                    let sver: String = db_conn
                        .query_row(
                            "select value from schema_meta where key='schema_version'",
                            [],
                            |r| r.get(0),
                        )
                        .map_err(|_| {
                            MigrationError::Unsupported(format!(
                                "invalid divination schema in {rel}"
                            ))
                        })?;
                    if sver != "1" {
                        return Err(MigrationError::Unsupported(format!(
                            "unsupported divination schema_version={sver} in {rel}"
                        )));
                    }
                    let mut rows: Vec<Row> = Vec::new();
                    {
                        let mut stmt = db_conn
                            .prepare("select id,trace_id,created_at,umo,person_id,method,route,question,chart_text,reading,status from divination_record order by id")
                            .map_err(|e| MigrationError::Corrupt(e.to_string()))?;
                        let mut q = stmt
                            .query([])
                            .map_err(|e| MigrationError::Corrupt(e.to_string()))?;
                        while let Some(r) = q
                            .next()
                            .map_err(|e| MigrationError::Corrupt(e.to_string()))?
                        {
                            let id: i64 = r
                                .get(0)
                                .map_err(|e| MigrationError::Corrupt(e.to_string()))?;
                            let umo: String = r
                                .get(3)
                                .map_err(|e| MigrationError::Corrupt(e.to_string()))?;
                            let pos = (rows.len() as u64) + 1;
                            rows.push(Row {
                                pos,
                                kind: "divination_record".into(),
                                old_id: id.to_string(),
                                rev: 1,
                                state: "active".into(),
                                scope: umo,
                                payload: json!({
                                    "id": id,
                                    "trace_id": r.get::<_, String>(1).unwrap_or_default(),
                                    "created_at": r.get::<_, String>(2).unwrap_or_default(),
                                    "person_id": r.get::<_, Option<String>>(4).unwrap_or(None),
                                    "method": r.get::<_, String>(5).unwrap_or_default(),
                                    "route": r.get::<_, String>(6).unwrap_or_default(),
                                    "question": r.get::<_, Option<String>>(7).unwrap_or(None),
                                    "chart_text": r.get::<_, String>(8).unwrap_or_default(),
                                    "reading": r.get::<_, Option<String>>(9).unwrap_or(None),
                                    "status": r.get::<_, String>(10).unwrap_or_default(),
                                }),
                                refs: Vec::new(),
                                occurred_ms: None,
                                received_ms: None,
                                known_ms: None,
                                sent_ms: None,
                                speaker: None,
                            });
                        }
                    }
                    if tables.contains("divination_pending") {
                        let mut stmt = db_conn
                            .prepare("select umo,method,missing_json,input_json,created_at,expires_at from divination_pending order by umo")
                            .map_err(|e| MigrationError::Corrupt(e.to_string()))?;
                        let mut q = stmt
                            .query([])
                            .map_err(|e| MigrationError::Corrupt(e.to_string()))?;
                        while let Some(r) = q
                            .next()
                            .map_err(|e| MigrationError::Corrupt(e.to_string()))?
                        {
                            let umo: String = r
                                .get(0)
                                .map_err(|e| MigrationError::Corrupt(e.to_string()))?;
                            let pos = (rows.len() as u64) + 1;
                            rows.push(Row {
                                pos,
                                kind: "divination_pending".into(),
                                old_id: umo.clone(),
                                rev: 1,
                                state: "pending".into(),
                                scope: umo,
                                payload: json!({
                                    "method": r.get::<_, String>(1).unwrap_or_default(),
                                    "missing_json": r.get::<_, String>(2).unwrap_or_default(),
                                    "input_json": r.get::<_, Option<String>>(3).unwrap_or(None),
                                    "created_at": r.get::<_, String>(4).unwrap_or_default(),
                                    "expires_at": r.get::<_, String>(5).unwrap_or_default(),
                                }),
                                refs: Vec::new(),
                                occurred_ms: None,
                                received_ms: None,
                                known_ms: None,
                                sent_ms: None,
                                speaker: None,
                            });
                        }
                    }
                    if tables.contains("divination_counter") {
                        let mut stmt = db_conn
                            .prepare(
                                "select umo,day,count from divination_counter order by umo,day",
                            )
                            .map_err(|e| MigrationError::Corrupt(e.to_string()))?;
                        let mut q = stmt
                            .query([])
                            .map_err(|e| MigrationError::Corrupt(e.to_string()))?;
                        while let Some(r) = q
                            .next()
                            .map_err(|e| MigrationError::Corrupt(e.to_string()))?
                        {
                            let umo: String = r
                                .get(0)
                                .map_err(|e| MigrationError::Corrupt(e.to_string()))?;
                            let day: String = r
                                .get(1)
                                .map_err(|e| MigrationError::Corrupt(e.to_string()))?;
                            let count: i64 = r
                                .get(2)
                                .map_err(|e| MigrationError::Corrupt(e.to_string()))?;
                            let pos = (rows.len() as u64) + 1;
                            rows.push(Row {
                                pos,
                                kind: "divination_counter".into(),
                                old_id: format!("{umo}:{day}"),
                                rev: 1,
                                state: "active".into(),
                                scope: umo,
                                payload: json!({"day": day, "count": count}),
                                refs: Vec::new(),
                                occurred_ms: None,
                                received_ms: None,
                                known_ms: None,
                                sent_ms: None,
                                speaker: None,
                            });
                        }
                    }
                    let to = rows.len() as u64;
                    let page_file = format!("pages/{}_divination.json", profile.source_instance);
                    let page_bytes = serde_json::to_vec_pretty(&rows)
                        .map_err(|e| MigrationError::Corrupt(e.to_string()))?;
                    let page_digest = sha256_hex(&page_bytes);
                    pages_payloads.insert(page_file.clone(), page_bytes);
                    datasets.push(Dataset {
                        source_instance: profile.source_instance.clone(),
                        dataset: "divination".into(),
                        schema_id: "silian.divination.v1".into(),
                        source_file: rel,
                        file_digest,
                        capture_method: method,
                        from: 0,
                        to,
                        delete_through: to,
                        proof_type: "frozen_snapshot".into(),
                        page_file,
                        page_digest,
                    });
                } else if tables.contains("life_intention") && tables.contains("life_block") {
                    let mut rows: Vec<Row> = Vec::new();
                    let mut stmt = db_conn
                        .prepare("select intention_id,text,status from life_intention order by intention_id")
                        .map_err(|e| MigrationError::Corrupt(e.to_string()))?;
                    let mut q = stmt
                        .query([])
                        .map_err(|e| MigrationError::Corrupt(e.to_string()))?;
                    while let Some(r) = q
                        .next()
                        .map_err(|e| MigrationError::Corrupt(e.to_string()))?
                    {
                        let id: String = r
                            .get(0)
                            .map_err(|e| MigrationError::Corrupt(e.to_string()))?;
                        let text: String = r
                            .get(1)
                            .map_err(|e| MigrationError::Corrupt(e.to_string()))?;
                        let st: String = r
                            .get(2)
                            .map_err(|e| MigrationError::Corrupt(e.to_string()))?;
                        let pos = (rows.len() as u64) + 1;
                        rows.push(Row {
                            pos,
                            kind: "life_intention".into(),
                            old_id: id,
                            rev: 1,
                            state: if st == "open" { "active".into() } else { st },
                            scope: "public".into(),
                            payload: json!({"title": text, "committed": false}),
                            refs: Vec::new(),
                            occurred_ms: None,
                            received_ms: None,
                            known_ms: None,
                            sent_ms: None,
                            speaker: None,
                        });
                    }
                    let to = rows.len() as u64;
                    let page_file = format!("pages/{}_life.json", profile.source_instance);
                    let page_bytes = serde_json::to_vec_pretty(&rows)
                        .map_err(|e| MigrationError::Corrupt(e.to_string()))?;
                    let page_digest = sha256_hex(&page_bytes);
                    pages_payloads.insert(page_file.clone(), page_bytes);
                    datasets.push(Dataset {
                        source_instance: profile.source_instance.clone(),
                        dataset: "life".into(),
                        schema_id: "silian.life.v12".into(),
                        source_file: rel,
                        file_digest,
                        capture_method: method,
                        from: 0,
                        to,
                        delete_through: to,
                        proof_type: "frozen_snapshot".into(),
                        page_file,
                        page_digest,
                    });
                } else if tables.contains("relationship_state") {
                    let mut rows: Vec<Row> = Vec::new();
                    let mut stmt = db_conn
                        .prepare("select person_id,audience,group_scope,familiarity,trust,warmth,tension,revision from relationship_state order by person_id,audience,group_scope")
                        .map_err(|e| MigrationError::Corrupt(e.to_string()))?;
                    let mut q = stmt
                        .query([])
                        .map_err(|e| MigrationError::Corrupt(e.to_string()))?;
                    while let Some(r) = q
                        .next()
                        .map_err(|e| MigrationError::Corrupt(e.to_string()))?
                    {
                        let pid: String = r
                            .get(0)
                            .map_err(|e| MigrationError::Corrupt(e.to_string()))?;
                        let aud: String = r
                            .get(1)
                            .map_err(|e| MigrationError::Corrupt(e.to_string()))?;
                        let gscope: String = r
                            .get(2)
                            .map_err(|e| MigrationError::Corrupt(e.to_string()))?;
                        let rev: i64 = r
                            .get(7)
                            .map_err(|e| MigrationError::Corrupt(e.to_string()))?;
                        let pos = (rows.len() as u64) + 1;
                        rows.push(Row {
                            pos,
                            kind: "social_baseline".into(),
                            old_id: format!("{pid}:{aud}:{gscope}"),
                            rev: rev.max(1) as u64,
                            state: "active".into(),
                            scope: aud.clone(),
                            payload: json!({
                                "person_id": pid,
                                "audience": aud,
                                "group_scope": gscope,
                                "familiarity": r.get::<_, i64>(3).unwrap_or(5000),
                                "trust": r.get::<_, i64>(4).unwrap_or(5000),
                                "warmth": r.get::<_, i64>(5).unwrap_or(5000),
                                "tension": r.get::<_, i64>(6).unwrap_or(0),
                                "asserted_by": "user",
                                "review_state": "confirmed",
                            }),
                            refs: Vec::new(),
                            occurred_ms: None,
                            received_ms: None,
                            known_ms: None,
                            sent_ms: None,
                            speaker: None,
                        });
                    }
                    let to = rows.len() as u64;
                    let page_file = format!("pages/{}_social.json", profile.source_instance);
                    let page_bytes = serde_json::to_vec_pretty(&rows)
                        .map_err(|e| MigrationError::Corrupt(e.to_string()))?;
                    let page_digest = sha256_hex(&page_bytes);
                    pages_payloads.insert(page_file.clone(), page_bytes);
                    datasets.push(Dataset {
                        source_instance: profile.source_instance.clone(),
                        dataset: "social".into(),
                        schema_id: "silian.social.v11".into(),
                        source_file: rel,
                        file_digest,
                        capture_method: method,
                        from: 0,
                        to,
                        delete_through: to,
                        proof_type: "frozen_snapshot".into(),
                        page_file,
                        page_digest,
                    });
                } else {
                    return Err(MigrationError::Unsupported(format!(
                        "unrecognized SQLite schema in {rel}"
                    )));
                }
            } else if rel.ends_with(".json")
                && (rel.starts_with("pages/") || rel.contains("/pages/"))
            {
                // Pre-structured page JSON (for tail deltas, learning queue, commitments, recalls, etc.)
                let raw = std::fs::read(&canon)
                    .map_err(|e| MigrationError::Corrupt(format!("read {rel}: {e}")))?;
                let parsed: Value = serde_json::from_slice(&raw).map_err(|e| {
                    MigrationError::Corrupt(format!("invalid page JSON {rel}: {e}"))
                })?;
                let src_inst = parsed
                    .get("source_instance")
                    .and_then(Value::as_str)
                    .unwrap_or(profile.source_instance.as_str())
                    .to_owned();
                let ds_name = parsed
                    .get("dataset")
                    .and_then(Value::as_str)
                    .ok_or_else(|| {
                        MigrationError::Unsupported(format!("page {rel} missing dataset"))
                    })?
                    .to_owned();
                let from = parsed.get("from").and_then(Value::as_u64).unwrap_or(0);
                let to = parsed.get("to").and_then(Value::as_u64).unwrap_or(0);
                let delete_through = parsed
                    .get("delete_through")
                    .and_then(Value::as_u64)
                    .unwrap_or(to);
                let rows_val = parsed.get("rows").ok_or_else(|| {
                    MigrationError::Unsupported(format!("page {rel} missing rows"))
                })?;
                let rows: Vec<Row> = serde_json::from_value(rows_val.clone())
                    .map_err(|e| MigrationError::Corrupt(format!("invalid rows in {rel}: {e}")))?;
                let proof_type = parsed
                    .get("proof_type")
                    .and_then(Value::as_str)
                    .unwrap_or("tail_delta")
                    .to_owned();
                let page_file = format!("pages/{src_inst}_{ds_name}_{from}_{to}.json");
                let page_bytes = serde_json::to_vec_pretty(&rows)
                    .map_err(|e| MigrationError::Corrupt(e.to_string()))?;
                let page_digest = sha256_hex(&page_bytes);
                pages_payloads.insert(page_file.clone(), page_bytes);
                datasets.push(Dataset {
                    source_instance: src_inst,
                    dataset: ds_name,
                    schema_id: parsed
                        .get("schema_id")
                        .and_then(Value::as_str)
                        .unwrap_or("page.v1")
                        .to_owned(),
                    source_file: rel,
                    file_digest,
                    capture_method: method,
                    from,
                    to,
                    delete_through,
                    proof_type,
                    page_file,
                    page_digest,
                });
            }
        }

        if datasets.is_empty() {
            return Err(MigrationError::Incomplete(
                "no recognized source datasets found in source directory".into(),
            ));
        }

        datasets.sort_by(|a, b| {
            dataset_order_rank(&a.dataset)
                .cmp(&dataset_order_rank(&b.dataset))
                .then_with(|| a.source_instance.cmp(&b.source_instance))
                .then_with(|| a.dataset.cmp(&b.dataset))
                .then_with(|| a.from.cmp(&b.from))
        });

        let manifest = Manifest {
            format: 1,
            source_instance: profile.source_instance.clone(),
            snapshot,
            profile_digest,
            parent_digest,
            datasets,
            profile: Some(profile),
        };
        let manifest_digest = canonical_manifest_digest(&manifest)?;

        std::fs::create_dir_all(out_bundle.join("pages"))
            .map_err(|e| MigrationError::Unavailable(format!("create bundle dir: {e}")))?;
        for (rel_path, bytes) in pages_payloads {
            std::fs::write(out_bundle.join(rel_path), bytes)
                .map_err(|e| MigrationError::Unavailable(format!("write page: {e}")))?;
        }
        for (rel_path, bytes) in asset_files {
            let dest = out_bundle.join(&rel_path);
            if let Some(parent) = dest.parent() {
                std::fs::create_dir_all(parent)
                    .map_err(|e| MigrationError::Unavailable(format!("create asset dir: {e}")))?;
            }
            std::fs::write(&dest, bytes)
                .map_err(|e| MigrationError::Unavailable(format!("write asset {rel_path}: {e}")))?;
        }
        let manifest_bytes = serde_json::to_vec_pretty(&manifest)
            .map_err(|e| MigrationError::Corrupt(e.to_string()))?;
        std::fs::write(out_bundle.join("manifest.json"), manifest_bytes)
            .map_err(|e| MigrationError::Unavailable(format!("write manifest: {e}")))?;

        Ok(json!({
            "ok": true,
            "manifest_digest": manifest_digest,
            "bundle": out_bundle.display().to_string(),
            "datasets": manifest.datasets.iter().map(|d| json!({
                "source_instance": d.source_instance,
                "dataset": d.dataset,
                "schema_id": d.schema_id,
                "from": d.from,
                "to": d.to,
                "delete_through": d.delete_through,
                "page_digest": d.page_digest,
            })).collect::<Vec<_>>(),
        }))
    }

    /// P6 `apply`: verify independent trust + manifest/page digests outside DB lock, then apply
    /// all pages atomically into an exclusive migration work directory.
    pub fn apply_bundle(
        bundle_dir: &Path,
        trust_path: &Path,
        work_dir: &Path,
    ) -> Result<Value, MigrationError> {
        let manifest_bytes = std::fs::read(bundle_dir.join("manifest.json"))
            .map_err(|e| MigrationError::Incomplete(format!("cannot read bundle manifest: {e}")))?;
        let manifest: Manifest = serde_json::from_slice(&manifest_bytes)
            .map_err(|e| MigrationError::Corrupt(format!("invalid bundle manifest: {e}")))?;
        if manifest.format != 1 {
            return Err(MigrationError::Unsupported(format!(
                "unsupported manifest format={}",
                manifest.format
            )));
        }
        let manifest_digest = canonical_manifest_digest(&manifest)?;

        // Verify independent trust file approves this exact manifest digest & source_instance!
        let trust_bytes = std::fs::read(trust_path)
            .map_err(|e| MigrationError::Unauthorized(format!("cannot read trust file: {e}")))?;
        let trust_digest = sha256_hex(&trust_bytes);
        let trust_val: Value = serde_json::from_slice(&trust_bytes)
            .map_err(|e| MigrationError::Corrupt(format!("invalid trust JSON: {e}")))?;
        let approved_map = trust_val
            .get("approved_manifests")
            .unwrap_or(&trust_val)
            .as_object()
            .ok_or_else(|| MigrationError::Unauthorized("trust file must be JSON object".into()))?;
        let approved_inst = approved_map
            .get(&manifest_digest)
            .and_then(Value::as_str)
            .ok_or_else(|| {
                MigrationError::Unauthorized(format!(
                    "manifest digest {manifest_digest} is not approved in trust file"
                ))
            })?;
        if approved_inst != manifest.source_instance {
            return Err(MigrationError::Unauthorized(format!(
                "trust instance mismatch: expected {approved_inst}, got {}",
                manifest.source_instance
            )));
        }

        // Pre-read & verify every page digest OUTSIDE any SQLite write lock!
        let mut loaded_pages: Vec<(Dataset, Vec<Row>)> =
            Vec::with_capacity(manifest.datasets.len());
        for ds in &manifest.datasets {
            let page_path = bundle_dir.join(&ds.page_file);
            let page_bytes = std::fs::read(&page_path).map_err(|e| {
                MigrationError::Incomplete(format!("missing page {}: {e}", ds.page_file))
            })?;
            let actual_digest = sha256_hex(&page_bytes);
            if actual_digest != ds.page_digest {
                return Err(MigrationError::Corrupt(format!(
                    "page digest mismatch for {}: expected {}, got {}",
                    ds.page_file, ds.page_digest, actual_digest
                )));
            }
            let rows: Vec<Row> = serde_json::from_slice(&page_bytes).map_err(|e| {
                MigrationError::Corrupt(format!("invalid rows in {}: {e}", ds.page_file))
            })?;
            loaded_pages.push((ds.clone(), rows));
        }

        let store = Store::open_migration(work_dir)?;

        // Check parent lineage if this is a tail delta bundle.
        if let Some(parent) = &manifest.parent_digest {
            let has_parent: bool = {
                let c = store
                    .db
                    .lock()
                    .map_err(|_| MigrationError::Unavailable("db lock".into()))?;
                c.query_row(
                    "select exists(select 1 from migration_manifests where manifest_digest=?1)",
                    [parent],
                    |r| r.get(0),
                )
                .map_err(|e| MigrationError::Unavailable(e.to_string()))?
            };
            if !has_parent {
                return Err(MigrationError::Conflict(format!(
                    "parent manifest {parent} not yet applied"
                )));
            }
        }

        // Seed profile timezone & owner_actors before applying pages.
        if let Some(profile) = &manifest.profile {
            store
                .write(|tx| {
                    db(tx.execute(
                        "update world_head set timezone=?1,tz_offset_ms=?2 where id=1",
                        params![profile.timezone, profile.tz_offset_ms],
                    ))?;
                    for owner in &profile.owner_actors {
                        db(tx.execute("insert or ignore into owner_actors values(?1)", [owner]))?;
                    }
                    for am in profile.actor_map.values() {
                        db(tx.execute(
                            "insert or ignore into actors(id) values(?1)",
                            [&am.actor_id],
                        ))?;
                        db(tx.execute(
                            "insert or ignore into memory_bindings(actor,person) values(?1,?2)",
                            params![am.actor_id, am.person_id],
                        ))?;
                        if am.is_owner {
                            db(tx.execute(
                                "insert or ignore into owner_actors values(?1)",
                                [&am.actor_id],
                            ))?;
                        }
                    }
                    Ok(())
                })
                .map_err(|e| MigrationError::Unavailable(format!("{e:?}")))?;
        }

        let mut results = BTreeMap::new();
        for (ds, rows) in &loaded_pages {
            let counts = store.apply_page_with_bundle(&manifest, ds, rows, Some(bundle_dir))?;
            let key = format!("{}:{}", ds.source_instance, ds.dataset);
            results.insert(key, counts);
        }

        // Record applied manifest and update migration_state.
        let now = now_ms();
        store
            .write(|tx| {
                db(tx.execute(
                    "insert or ignore into migration_manifests values(?1,?2,?3,?4,?5,?6,?7)",
                    params![
                        manifest_digest,
                        manifest.source_instance,
                        manifest.snapshot,
                        manifest.profile_digest,
                        manifest.parent_digest,
                        trust_digest,
                        now
                    ],
                ))?;
                db(tx.execute(
                    "update migration_state set state='importing',manifest_digest=?1,isolated=1 where id=1",
                    [&manifest_digest],
                ))?;
                Ok(())
            })
            .map_err(|e| MigrationError::Unavailable(format!("{e:?}")))?;

        Ok(json!({
            "ok": true,
            "manifest_digest": manifest_digest,
            "state": "importing",
            "datasets": results,
        }))
    }

    /// P6 `verify`: verify work directory against independent expected manifest, seal independent
    /// journal tail, and atomically publish into a new `out_dir` (idempotent if already published
    /// with identical manifest digest; Conflict if different target dir exists).
    pub fn verify_and_publish(
        work_dir: &Path,
        expected_path: &Path,
        out_dir: &Path,
    ) -> Result<Value, MigrationError> {
        let expected_bytes = std::fs::read(expected_path).map_err(|e| {
            MigrationError::Incomplete(format!(
                "cannot read expected {}: {e}",
                expected_path.display()
            ))
        })?;
        let expected: Expected = serde_json::from_slice(&expected_bytes)
            .map_err(|e| MigrationError::Corrupt(format!("invalid expected JSON: {e}")))?;

        let store = Store::open_migration(work_dir)?;
        let recon = store.verify_candidate(&expected)?;

        // Check if out_dir already exists.
        if out_dir.exists() {
            let receipt_path = out_dir.join("candidate-receipt.json");
            if let Ok(bytes) = std::fs::read(&receipt_path)
                && let Ok(existing) = serde_json::from_slice::<Value>(&bytes)
                && existing.get("manifest_digest").and_then(Value::as_str)
                    == Some(recon.manifest_digest.as_str())
                && existing.get("state").and_then(Value::as_str) == Some("verified_shadow")
            {
                return Ok(existing);
            }
            return Err(MigrationError::Conflict(format!(
                "publish destination already exists with different state: {}",
                out_dir.display()
            )));
        }

        // Transition work_dir to verified_shadow (isolated=1) and commit!
        let now = now_ms();
        store
            .write(|tx| {
                db(tx.execute(
                    "update migration_state set state='verified_shadow',manifest_digest=?1,published_at=?2,isolated=1 where id=1",
                    params![recon.manifest_digest, now],
                ))?;
                Ok(())
            })
            .map_err(|e| MigrationError::Unavailable(format!("{e:?}")))?;
        drop(store);

        // Atomically stage on same filesystem -> seal tail -> rename into out_dir!
        let parent = out_dir
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        std::fs::create_dir_all(parent)
            .map_err(|e| MigrationError::Unavailable(format!("create parent: {e}")))?;
        let staging = parent.join(format!(".publish-{}", uid()));
        std::fs::create_dir(&staging)
            .map_err(|e| MigrationError::Unavailable(format!("create staging: {e}")))?;

        let publish_res = (|| -> Result<Value, MigrationError> {
            // Copy cleanly via SQLite backup API so WAL is folded into a single consistent file.
            {
                let src = Connection::open_with_flags(
                    work_dir.join("silian.db"),
                    rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
                )
                .map_err(|e| MigrationError::Unavailable(e.to_string()))?;
                src.backup(
                    rusqlite::MAIN_DB,
                    staging.join("silian.db"),
                    None::<fn(rusqlite::backup::Progress)>,
                )
                .map_err(|e| MigrationError::Unavailable(e.to_string()))?;
            }
            // Copy migrated visual-assets directory if present, preserving strict 0700/0600 perms.
            let src_va_dir = work_dir.join(visual_assets::VISUAL_ASSETS_SUBDIR);
            if src_va_dir.is_dir() {
                let mut va_files = Vec::new();
                walk_sorted(work_dir, &src_va_dir, &mut va_files)?;
                let dst_va_dir = staging.join(visual_assets::VISUAL_ASSETS_SUBDIR);
                visual_assets::ensure_private_dir(&dst_va_dir).map_err(|_| {
                    MigrationError::Unavailable("create staging visual-assets".into())
                })?;
                for src_file in va_files {
                    let Some(fname) = src_file.file_name().and_then(|n| n.to_str()) else {
                        continue;
                    };
                    if fname.starts_with('.') {
                        continue;
                    }
                    let canon = ensure_contained(work_dir, &src_file)?;
                    let bytes = read_bounded_file(&canon, visual_assets::MAX_VISUAL_ASSET_BYTES)?;
                    let dst_file = dst_va_dir.join(fname);
                    std::fs::write(&dst_file, &bytes).map_err(|e| {
                        MigrationError::Unavailable(format!("copy visual asset {fname}: {e}"))
                    })?;
                    visual_assets::secure_file(&dst_file);
                }
            }
            // Seal independent journal tail & trusted end watermark into published bundle.
            let tail_path = staging.join("candidate-tail.json");
            let seal_json = Store::seal_memory(&staging, Some(&tail_path))
                .map_err(|e| MigrationError::Corrupt(format!("seal failed: {e}")))?;
            std::fs::write(staging.join("candidate-seal.json"), &seal_json)
                .map_err(|e| MigrationError::Unavailable(e.to_string()))?;

            // Re-read final reconciliation watermark after state update.
            let final_store = Store::open_migration(&staging)?;
            let mut final_recon = final_store.verify_candidate(&expected)?;
            final_recon.state = MigrationState::VerifiedShadow;
            drop(final_store);

            let receipt = json!({
                "ok": true,
                "manifest_digest": final_recon.manifest_digest,
                "state": "verified_shadow",
                "isolated": true,
                "published_at": now,
                "reconciliation": final_recon,
                "seal": serde_json::from_str::<Value>(&seal_json).unwrap_or(Value::Null),
                "tail_file": "candidate-tail.json",
                "candidate": out_dir.display().to_string(),
            });
            std::fs::write(
                staging.join("candidate-receipt.json"),
                serde_json::to_vec_pretty(&receipt)
                    .map_err(|e| MigrationError::Corrupt(e.to_string()))?,
            )
            .map_err(|e| MigrationError::Unavailable(e.to_string()))?;

            std::fs::rename(&staging, out_dir)
                .map_err(|e| MigrationError::Unavailable(format!("atomic publish rename: {e}")))?;
            Ok(receipt)
        })();

        if publish_res.is_err() {
            let _ = std::fs::remove_dir_all(&staging);
        }
        publish_res
    }

    /// Export compatible rollback delta (commitments, memory corrections/forgets, confirmed receipts,
    /// and held/unknown preservation list) for P6-09 rollback drill.
    pub fn export_rollback_delta(
        candidate_dir: &Path,
        since_seq: i64,
        out_path: &Path,
    ) -> Result<Value, MigrationError> {
        let conn = Connection::open_with_flags(
            candidate_dir.join("silian.db"),
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .map_err(|e| MigrationError::Unavailable(e.to_string()))?;
        let head_seq: i64 = conn
            .query_row("select seq from watermark where id=1", [], |r| r.get(0))
            .map_err(|e| MigrationError::Corrupt(e.to_string()))?;
        let commitments: Vec<Value> = conn
            .prepare("select id,beneficiary,conversation,resource,start,end,condition_text,state from world_commitments order by start,id")
            .map_err(|e| MigrationError::Unavailable(e.to_string()))?
            .query_map([], |r| {
                Ok(json!({
                    "id": r.get::<_, String>(0)?,
                    "beneficiary": r.get::<_, String>(1)?,
                    "conversation": r.get::<_, String>(2)?,
                    "resource": r.get::<_, String>(3)?,
                    "start": r.get::<_, i64>(4)?,
                    "end": r.get::<_, i64>(5)?,
                    "summary": r.get::<_, String>(6)?,
                    "state": r.get::<_, String>(7)?,
                }))
            })
            .map_err(|e| MigrationError::Unavailable(e.to_string()))?
            .collect::<Result<_, _>>()
            .map_err(|e| MigrationError::Unavailable(e.to_string()))?;

        let memory_mutations: Vec<Value> = conn
            .prepare("select instance,kind,id,rev,scope,room,state,text from memory_sources where rev>1 or state='deleted' order by instance,kind,id")
            .map_err(|e| MigrationError::Unavailable(e.to_string()))?
            .query_map([], |r| {
                Ok(json!({
                    "instance": r.get::<_, String>(0)?,
                    "kind": r.get::<_, String>(1)?,
                    "id": r.get::<_, String>(2)?,
                    "rev": r.get::<_, i64>(3)?,
                    "scope": r.get::<_, String>(4)?,
                    "room": r.get::<_, String>(5)?,
                    "state": r.get::<_, String>(6)?,
                    "text": r.get::<_, Option<String>>(7)?,
                }))
            })
            .map_err(|e| MigrationError::Unavailable(e.to_string()))?
            .collect::<Result<_, _>>()
            .map_err(|e| MigrationError::Unavailable(e.to_string()))?;

        let confirmed_receipts: Vec<Value> = conn
            .prepare("select channel_kind,route_instance,self_id,peer_kind,peer_id,platform_msg_id,action,conversation,confirmed_at from platform_receipts order by confirmed_at,platform_msg_id")
            .map_err(|e| MigrationError::Unavailable(e.to_string()))?
            .query_map([], |r| {
                Ok(json!({
                    "channel_kind": r.get::<_, String>(0)?,
                    "route_instance": r.get::<_, String>(1)?,
                    "self_id": r.get::<_, String>(2)?,
                    "peer_kind": r.get::<_, String>(3)?,
                    "peer_id": r.get::<_, String>(4)?,
                    "platform_msg_id": r.get::<_, String>(5)?,
                    "action": r.get::<_, String>(6)?,
                    "conversation": r.get::<_, String>(7)?,
                    "confirmed_at": r.get::<_, i64>(8)?,
                }))
            })
            .map_err(|e| MigrationError::Unavailable(e.to_string()))?
            .collect::<Result<_, _>>()
            .map_err(|e| MigrationError::Unavailable(e.to_string()))?;

        let unknown_actions: Vec<Value> = conn
            .prepare(
                "select action,message,number from delivery where state='unknown' order by action",
            )
            .map_err(|e| MigrationError::Unavailable(e.to_string()))?
            .query_map([], |r| {
                Ok(json!({
                    "action": r.get::<_, String>(0)?,
                    "message": r.get::<_, String>(1)?,
                    "number": r.get::<_, i64>(2)?,
                    "auto_resend": false,
                }))
            })
            .map_err(|e| MigrationError::Unavailable(e.to_string()))?
            .collect::<Result<_, _>>()
            .map_err(|e| MigrationError::Unavailable(e.to_string()))?;

        let delta = json!({
            "format": 1,
            "since_seq": since_seq,
            "head_seq": head_seq,
            "commitments": commitments,
            "memory_mutations": memory_mutations,
            "confirmed_receipts": confirmed_receipts,
            "unknown_actions": unknown_actions,
            "unrepresentable_in_legacy": [
                {
                    "capability": "silian_world_deterministic_steps",
                    "fallback_target": "prior_silian_reader",
                    "note": "keep paused on legacy stack; read via prior Silian binary"
                }
            ]
        });
        if let Some(parent) = out_path.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent)
                .map_err(|e| MigrationError::Unavailable(e.to_string()))?;
        }
        std::fs::write(
            out_path,
            serde_json::to_vec_pretty(&delta)
                .map_err(|e| MigrationError::Corrupt(e.to_string()))?,
        )
        .map_err(|e| MigrationError::Unavailable(e.to_string()))?;
        Ok(delta)
    }
}

impl MigrationStore for Store {
    fn apply_page(
        &self,
        manifest: &Manifest,
        dataset: &Dataset,
        rows: &[Row],
    ) -> Result<PageCounts, MigrationError> {
        self.apply_page_with_bundle(manifest, dataset, rows, None)
    }

    fn verify_candidate(&self, expected: &Expected) -> Result<Reconciliation, MigrationError> {
        self.verify_candidate_impl(expected)
    }
}

impl Store {
    pub(super) fn apply_page_with_bundle(
        &self,
        manifest: &Manifest,
        dataset: &Dataset,
        rows: &[Row],
        bundle_dir: Option<&Path>,
    ) -> Result<PageCounts, MigrationError> {
        let profile = manifest.profile.as_ref().ok_or_else(|| {
            MigrationError::Unauthorized("manifest missing trusted profile mapping".into())
        })?;
        if !profile.allowed_datasets.is_empty()
            && !profile
                .allowed_datasets
                .iter()
                .any(|d| d == &dataset.dataset)
        {
            return Err(MigrationError::Unauthorized(format!(
                "dataset {} not in allowed_datasets",
                dataset.dataset
            )));
        }
        let manifest_digest = canonical_manifest_digest(manifest)?;
        let now = now_ms();

        // Pre-stage visual_asset files OUTSIDE any SQLite lock or transaction!
        let mut staged_visual_assets: BTreeMap<usize, StagedVisualAsset> = BTreeMap::new();
        for (row_idx, row) in rows.iter().enumerate() {
            if row.kind == "visual_asset" && row.state != "deleted" {
                let staged = stage_visual_asset(&self.data_dir, bundle_dir, row, now)?;
                staged_visual_assets.insert(row_idx, staged);
            }
        }

        let mut c = self
            .db
            .lock()
            .map_err(|_| MigrationError::Unavailable("db lock".into()))?;
        let tx = c
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| MigrationError::Unavailable(e.to_string()))?;

        // Re-verify writer term inside transaction!
        let cur_term: i64 = tx
            .query_row(
                "select writer_term from metadata where domain='local'",
                [],
                |r| r.get(0),
            )
            .map_err(|e| MigrationError::Unavailable(e.to_string()))?;
        if cur_term != self.term {
            return Err(MigrationError::Conflict("stale writer term".into()));
        }

        // Check existing dataset cursor continuity: allow full replay (from==0) or contiguous next page (from==cur_cursor).
        let prev_cursor: Option<i64> = tx
            .query_row(
                "select cursor from migration_datasets where source_instance=?1 and dataset=?2",
                params![dataset.source_instance, dataset.dataset],
                |r| r.get(0),
            )
            .optional()
            .map_err(|e| MigrationError::Unavailable(e.to_string()))?;
        if let Some(prev) = prev_cursor {
            let from_i64 = i64::try_from(dataset.from).unwrap_or(0);
            if from_i64 > prev {
                return Err(MigrationError::Conflict(format!(
                    "discontinuous cursor for {}:{}: expected <= {prev}, got {from_i64}",
                    dataset.source_instance, dataset.dataset
                )));
            }
        } else if dataset.from != 0 {
            return Err(MigrationError::Conflict(format!(
                "first page for {}:{} must start at 0, got {}",
                dataset.source_instance, dataset.dataset, dataset.from
            )));
        }

        let mut counts = PageCounts {
            cursor: dataset.to,
            ..Default::default()
        };

        for (row_idx, row) in rows.iter().enumerate() {
            counts.read += 1;
            let digest = row_digest(row)?;
            let rev_i64 = i64::try_from(row.rev)
                .map_err(|_| MigrationError::Corrupt("rev overflow".into()))?;
            let pos_i64 = i64::try_from(row.pos)
                .map_err(|_| MigrationError::Corrupt("pos overflow".into()))?;

            // Exact key+rev idempotency & conflict detection!
            let existing: Option<(String, String)> = tx
                .query_row(
                    "select input_digest,outcome from migration_ledger
                     where source_instance=?1 and dataset=?2 and kind=?3 and old_id=?4 and rev=?5",
                    params![
                        dataset.source_instance,
                        dataset.dataset,
                        row.kind,
                        row.old_id,
                        rev_i64
                    ],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()
                .map_err(|e| MigrationError::Unavailable(e.to_string()))?;
            if let Some((prev_digest, _)) = existing {
                if prev_digest == digest {
                    counts.duplicate += 1;
                    continue;
                } else {
                    return Err(MigrationError::Conflict(format!(
                        "conflicting payload for {}:{}:{}:{} rev={}",
                        dataset.source_instance, dataset.dataset, row.kind, row.old_id, row.rev
                    )));
                }
            }

            // Check if a higher revision already exists for this entity -> stale!
            let max_rev: Option<i64> = tx
                .query_row(
                    "select max(rev) from migration_ledger
                     where source_instance=?1 and dataset=?2 and kind=?3 and old_id=?4",
                    params![
                        dataset.source_instance,
                        dataset.dataset,
                        row.kind,
                        row.old_id
                    ],
                    |r| r.get(0),
                )
                .optional()
                .map_err(|e| MigrationError::Unavailable(e.to_string()))?
                .flatten();
            if max_rev.is_some_and(|mr| rev_i64 < mr) {
                tx.execute(
                    "insert into migration_ledger values(?1,?2,?3,?4,?5,?6,?7,null,null,'stale','superseded_by_newer_rev','migration',?8)",
                    params![
                        dataset.source_instance,
                        dataset.dataset,
                        row.kind,
                        row.old_id,
                        rev_i64,
                        pos_i64,
                        digest,
                        now
                    ],
                )
                .map_err(|e| MigrationError::Unavailable(e.to_string()))?;
                counts.stale += 1;
                continue;
            }

            // Check explicit row dependencies (`refs`): if any referenced source isn't applied yet, quarantine!
            let mut missing_dep: Option<String> = None;
            for rref in &row.refs {
                let dep_ok: bool = tx
                    .query_row(
                        "select exists(select 1 from migration_ledger
                         where source_instance=?1 and dataset=?2 and kind=?3 and old_id=?4 and rev=?5 and outcome in ('applied','tombstone'))",
                        params![rref.instance, rref.dataset, rref.kind, rref.old_id, rref.rev as i64],
                        |r| r.get(0),
                    )
                    .map_err(|e| MigrationError::Unavailable(e.to_string()))?;
                if !dep_ok {
                    missing_dep = Some(format!(
                        "{}:{}:{}:{}@{}",
                        rref.instance, rref.dataset, rref.kind, rref.old_id, rref.rev
                    ));
                    break;
                }
            }
            if let Some(dep) = missing_dep {
                tx.execute(
                    "insert into migration_ledger values(?1,?2,?3,?4,?5,?6,?7,null,null,'quarantined',?8,'migration',?9)",
                    params![
                        dataset.source_instance,
                        dataset.dataset,
                        row.kind,
                        row.old_id,
                        rev_i64,
                        pos_i64,
                        digest,
                        format!("missing_dependency:{dep}"),
                        now
                    ],
                )
                .map_err(|e| MigrationError::Unavailable(e.to_string()))?;
                counts.quarantined += 1;
                continue;
            }

            // Dispatch by row kind.
            let mut outcome = "applied";
            let mut target_table: Option<&str> = None;
            let mut target_id: Option<String> = None;
            let mut reason: Option<String> = None;
            let mut owner = "migration".to_owned();

            match row.kind.as_str() {
                "memory" => {
                    let Some(mapping) = resolve_scope(profile, &row.scope) else {
                        outcome = "quarantined";
                        reason = Some(format!("untrusted_scope:{}", row.scope));
                        counts.quarantined += 1;
                        tx.execute(
                            "insert into migration_ledger values(?1,?2,?3,?4,?5,?6,?7,null,null,?8,?9,?10,?11)",
                            params![
                                dataset.source_instance,
                                dataset.dataset,
                                row.kind,
                                row.old_id,
                                rev_i64,
                                pos_i64,
                                digest,
                                outcome,
                                reason,
                                owner,
                                now
                            ],
                        )
                        .map_err(|e| MigrationError::Unavailable(e.to_string()))?;
                        continue;
                    };
                    ensure_conversation_for_scope(&tx, profile, mapping)?;
                    let known = row.known_ms.or(row.occurred_ms).unwrap_or(100);
                    let scope_label = if mapping.kind == "private" {
                        if row
                            .payload
                            .as_object()
                            .and_then(|o| o.get("original_private"))
                            .and_then(Value::as_bool)
                            == Some(true)
                        {
                            "original_private"
                        } else {
                            "private"
                        }
                    } else {
                        "group"
                    };
                    let text_opt = match &row.payload {
                        Value::String(s) => Some(s.clone()),
                        Value::Object(o) => {
                            o.get("text").and_then(Value::as_str).map(str::to_owned)
                        }
                        _ => None,
                    };
                    let person = mapping.person_id.clone().or_else(|| {
                        row.payload
                            .as_object()
                            .and_then(|o| o.get("person_id"))
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(str::to_owned)
                    });
                    let speaker = row.speaker.clone().or_else(|| mapping.actor_id.clone());

                    if row.state == "deleted" {
                        tx.execute(
                            "insert into memory_sources(instance,kind,id,rev,scope,room,speaker,person,known_at,state,text)
                             values(?1,'memory',?2,?3,?4,?5,?6,?7,?8,'deleted',null)
                             on conflict(instance,kind,id) do update set rev=excluded.rev,state='deleted',text=null",
                            params![
                                dataset.source_instance,
                                row.old_id,
                                rev_i64,
                                scope_label,
                                mapping.conversation_id,
                                speaker,
                                person,
                                known
                            ],
                        )
                        .map_err(|e| MigrationError::Unavailable(e.to_string()))?;
                        tx.execute(
                            "update memory_revisions set text=null where instance=?1 and kind='memory' and id=?2",
                            params![dataset.source_instance, row.old_id],
                        )
                        .map_err(|e| MigrationError::Unavailable(e.to_string()))?;
                        tx.execute(
                            "insert into memory_delete_watermarks values(?1,1) on conflict(domain) do update set watermark=watermark+1",
                            [format!("room:{}", mapping.conversation_id)],
                        )
                        .map_err(|e| MigrationError::Unavailable(e.to_string()))?;
                        if let Some(p) = &person {
                            tx.execute(
                                "insert into memory_delete_watermarks values(?1,1) on conflict(domain) do update set watermark=watermark+1",
                                [p],
                            )
                            .map_err(|e| MigrationError::Unavailable(e.to_string()))?;
                        }
                        outcome = "tombstone";
                        counts.applied += 1;
                        counts.tombstones += 1;
                    } else {
                        let Some(body) = text_opt.filter(|s| !s.trim().is_empty()) else {
                            outcome = "quarantined";
                            reason = Some("empty_memory_payload".into());
                            counts.quarantined += 1;
                            tx.execute(
                                "insert into migration_ledger values(?1,?2,?3,?4,?5,?6,?7,null,null,?8,?9,?10,?11)",
                                params![dataset.source_instance, dataset.dataset, row.kind, row.old_id, rev_i64, pos_i64, digest, outcome, reason, owner, now],
                            )
                            .map_err(|e| MigrationError::Unavailable(e.to_string()))?;
                            continue;
                        };
                        tx.execute(
                            "insert into memory_sources(instance,kind,id,rev,scope,room,speaker,person,known_at,state,text)
                             values(?1,'memory',?2,?3,?4,?5,?6,?7,?8,'active',?9)
                             on conflict(instance,kind,id) do update set rev=excluded.rev,state='active',text=excluded.text,known_at=excluded.known_at",
                            params![
                                dataset.source_instance,
                                row.old_id,
                                rev_i64,
                                scope_label,
                                mapping.conversation_id,
                                speaker,
                                person,
                                known,
                                body
                            ],
                        )
                        .map_err(|e| MigrationError::Unavailable(e.to_string()))?;
                        tx.execute(
                            "insert or replace into memory_revisions(instance,kind,id,rev,text,basis_input,occurred_at)
                             values(?1,'memory',?2,?3,?4,null,?5)",
                            params![dataset.source_instance, row.old_id, rev_i64, body, known],
                        )
                        .map_err(|e| MigrationError::Unavailable(e.to_string()))?;
                        upsert_memory_meta_and_disclosure_in_tx(
                            &tx,
                            &dataset.source_instance,
                            &row.old_id,
                            person.as_deref(),
                            &row.payload,
                            known,
                        )?;
                        counts.applied += 1;
                    }
                    target_table = Some("memory_sources");
                    target_id = Some(format!("{}:memory:{}", dataset.source_instance, row.old_id));
                }
                "summary" => {
                    // Reject mixed-scope summaries (quarantined, 0 adoption into memory_sources).
                    let mixed = row
                        .payload
                        .as_object()
                        .and_then(|o| o.get("scopes"))
                        .and_then(Value::as_array)
                        .is_some_and(|arr| {
                            let uniq: BTreeSet<&str> =
                                arr.iter().filter_map(Value::as_str).collect();
                            uniq.len() > 1
                        });
                    if mixed {
                        outcome = "quarantined";
                        reason = Some("mixed_scope_summary".into());
                        counts.quarantined += 1;
                    } else if let Some(mapping) = resolve_scope(profile, &row.scope) {
                        ensure_conversation_for_scope(&tx, profile, mapping)?;
                        let text = row
                            .payload
                            .as_object()
                            .and_then(|o| o.get("text"))
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_owned();
                        let known = row.known_ms.unwrap_or(100);
                        tx.execute(
                            "insert into memory_sources(instance,kind,id,rev,scope,room,speaker,person,known_at,state,text)
                             values(?1,'summary',?2,?3,?4,?5,?6,?7,?8,'active',?9)
                             on conflict(instance,kind,id) do update set rev=excluded.rev,text=excluded.text,state='active'",
                            params![
                                dataset.source_instance,
                                row.old_id,
                                rev_i64,
                                mapping.kind,
                                mapping.conversation_id,
                                mapping.actor_id,
                                mapping.person_id,
                                known,
                                text
                            ],
                        )
                        .map_err(|e| MigrationError::Unavailable(e.to_string()))?;
                        for rref in &row.refs {
                            tx.execute(
                                "insert or ignore into memory_supports values(?1,'summary',?2,?3,?4,?5,?6,?7)",
                                params![
                                    dataset.source_instance,
                                    row.old_id,
                                    rev_i64,
                                    rref.instance,
                                    rref.kind,
                                    rref.old_id,
                                    rref.rev as i64
                                ],
                            )
                            .map_err(|e| MigrationError::Unavailable(e.to_string()))?;
                        }
                        target_table = Some("memory_sources");
                        target_id = Some(format!(
                            "{}:summary:{}",
                            dataset.source_instance, row.old_id
                        ));
                        counts.applied += 1;
                    } else {
                        outcome = "quarantined";
                        reason = Some(format!("untrusted_scope:{}", row.scope));
                        counts.quarantined += 1;
                    }
                }
                "learning_pending" => {
                    // Preserve pending_review items ONLY in migration_review_queue (NEVER adopt into active memory!).
                    let text = match &row.payload {
                        Value::String(s) => s.clone(),
                        Value::Object(o) => o
                            .get("text")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_owned(),
                        _ => String::new(),
                    };
                    tx.execute(
                        "insert or replace into migration_review_queue values(?1,?2,?3,?4,?5,?6,'pending_review',?7)",
                        params![
                            dataset.source_instance,
                            dataset.dataset,
                            row.old_id,
                            rev_i64,
                            row.scope,
                            text,
                            now
                        ],
                    )
                    .map_err(|e| MigrationError::Unavailable(e.to_string()))?;
                    target_table = Some("migration_review_queue");
                    target_id = Some(row.old_id.clone());
                    counts.applied += 1;
                }
                "action" | "history_only_send" => {
                    let Some(mapping) = resolve_scope(profile, &row.scope) else {
                        outcome = "quarantined";
                        reason = Some(format!("untrusted_action_target:{}", row.scope));
                        owner = "operator".into();
                        counts.quarantined += 1;
                        tx.execute(
                            "insert into migration_ledger values(?1,?2,?3,?4,?5,?6,?7,null,null,?8,?9,?10,?11)",
                            params![dataset.source_instance, dataset.dataset, row.kind, row.old_id, rev_i64, pos_i64, digest, outcome, reason, owner, now],
                        )
                        .map_err(|e| MigrationError::Unavailable(e.to_string()))?;
                        continue;
                    };
                    ensure_conversation_for_scope(&tx, profile, mapping)?;
                    // History-only sends without platform confirmation MUST remain unknown (never confirmed!).
                    let (deliv_state, held_state) = if row.kind == "history_only_send"
                        || row.state == "unknown"
                        || row.state == "sending"
                        || row.state == "offering"
                    {
                        ("unknown", "held_unknown")
                    } else if row.state == "pending" {
                        ("pending", "held_pending")
                    } else {
                        ("unknown", "held_unknown")
                    };
                    let mid = format!("mig-msg:{}:{}", dataset.source_instance, row.old_id);
                    let aid = format!("mig-act:{}:{}", dataset.source_instance, row.old_id);
                    let body = match &row.payload {
                        Value::String(s) => s.clone(),
                        Value::Object(o) => o
                            .get("text")
                            .and_then(Value::as_str)
                            .unwrap_or("[迁移待核动作]")
                            .to_owned(),
                        _ => "[迁移待核动作]".to_owned(),
                    };
                    let occ = row.sent_ms.or(row.occurred_ms).unwrap_or(now);
                    tx.execute(
                        "update conversations set head=head+1 where id=?1",
                        [&mapping.conversation_id],
                    )
                    .map_err(|e| MigrationError::Unavailable(e.to_string()))?;
                    tx.execute(
                        "insert or ignore into events(message_id,conversation,seq,input_id,kind,body,occurred_at,audience_version)
                         select ?1,id,head,null,'assistant_message',?2,?3,audience_version from conversations where id=?4",
                        params![mid, body, occ, mapping.conversation_id],
                    )
                    .map_err(|e| MigrationError::Unavailable(e.to_string()))?;
                    tx.execute(
                        "insert or ignore into event_readers select distinct ?1,actor from members where conversation=?2 and until is null",
                        params![mid, mapping.conversation_id],
                    )
                    .map_err(|e| MigrationError::Unavailable(e.to_string()))?;
                    tx.execute(
                        "insert or replace into delivery(action,message,state,number,receipt) values(?1,?2,?3,?4,null)",
                        params![aid, mid, deliv_state, i64::from(deliv_state == "unknown")],
                    )
                    .map_err(|e| MigrationError::Unavailable(e.to_string()))?;
                    onebot::record_delivery_route(&tx, &aid, &mapping.conversation_id)
                        .map_err(|e| MigrationError::Unavailable(format!("{e:?}")))?;
                    tx.execute(
                        "insert or replace into migration_held_actions(action,old_key,target_conversation,held_state,held,owner,recorded_at)
                         values(?1,?2,?3,?4,1,?5,?6)",
                        params![
                            aid,
                            format!("{}:{}", dataset.source_instance, row.old_id),
                            mapping.conversation_id,
                            held_state,
                            owner,
                            now
                        ],
                    )
                    .map_err(|e| MigrationError::Unavailable(e.to_string()))?;
                    target_table = Some("delivery");
                    target_id = Some(aid);
                    counts.applied += 1;
                }
                "commitment" => {
                    let Some(mapping) = resolve_scope(profile, &row.scope) else {
                        outcome = "quarantined";
                        reason = Some(format!("untrusted_scope:{}", row.scope));
                        counts.quarantined += 1;
                        tx.execute(
                            "insert into migration_ledger values(?1,?2,?3,?4,?5,?6,?7,null,null,?8,?9,?10,?11)",
                            params![dataset.source_instance, dataset.dataset, row.kind, row.old_id, rev_i64, pos_i64, digest, outcome, reason, owner, now],
                        )
                        .map_err(|e| MigrationError::Unavailable(e.to_string()))?;
                        continue;
                    };
                    ensure_conversation_for_scope(&tx, profile, mapping)?;
                    let obj = row.payload.as_object().ok_or_else(|| {
                        MigrationError::Corrupt("commitment payload must be object".into())
                    })?;
                    let resource = obj
                        .get("resource")
                        .and_then(Value::as_str)
                        .unwrap_or("silian");
                    let start = obj.get("start").and_then(Value::as_i64).ok_or_else(|| {
                        MigrationError::Corrupt("commitment missing start".into())
                    })?;
                    let end = obj
                        .get("end")
                        .and_then(Value::as_i64)
                        .ok_or_else(|| MigrationError::Corrupt("commitment missing end".into()))?;
                    if start >= end {
                        return Err(MigrationError::Corrupt("commitment start >= end".into()));
                    }
                    let overlap: bool = tx
                        .query_row(
                            "select exists(select 1 from reservations where resource=?1 and start<?2 and end>?3)",
                            params![resource, end, start],
                            |r| r.get(0),
                        )
                        .map_err(|e| MigrationError::Unavailable(e.to_string()))?;
                    if overlap {
                        outcome = "quarantined";
                        reason = Some("overlapping_commitment_conflict".into());
                        counts.quarantined += 1;
                    } else {
                        let summary = obj
                            .get("summary")
                            .and_then(Value::as_str)
                            .unwrap_or("已确认约定");
                        let beneficiary = obj
                            .get("beneficiary")
                            .and_then(Value::as_str)
                            .map(str::to_owned)
                            .or_else(|| mapping.actor_id.clone())
                            .unwrap_or_else(|| "unknown".into());
                        let inp_id = format!("mig-in:{}:{}", dataset.source_instance, row.old_id);
                        let turn_id =
                            format!("mig-turn:{}:{}", dataset.source_instance, row.old_id);
                        let cid = format!("mig-commit:{}:{}", dataset.source_instance, row.old_id);
                        tx.execute(
                            "insert or ignore into actors(id) values(?1)",
                            [&beneficiary],
                        )
                        .map_err(|e| MigrationError::Unavailable(e.to_string()))?;
                        tx.execute(
                            "insert or ignore into inbox(input_id,instance,actor,conversation,client_key,payload,received_at,known_at,disposition)
                             values(?1,?2,?3,?4,?5,?6,?7,?7,'replied')",
                            params![
                                inp_id,
                                dataset.source_instance,
                                beneficiary,
                                mapping.conversation_id,
                                row.old_id,
                                summary,
                                row.occurred_ms.unwrap_or(100)
                            ],
                        )
                        .map_err(|e| MigrationError::Unavailable(e.to_string()))?;
                        tx.execute(
                            "insert or ignore into turns(id,input,attempt,state,reply,decision_version)
                             values(?1,?2,1,'replied',null,1)",
                            params![turn_id, inp_id],
                        )
                        .map_err(|e| MigrationError::Unavailable(e.to_string()))?;
                        tx.execute(
                            "insert into reservations(turn,resource,start,end) values(?1,?2,?3,?4)",
                            params![turn_id, resource, start, end],
                        )
                        .map_err(|e| MigrationError::Unavailable(e.to_string()))?;
                        tx.execute(
                            "insert or replace into world_commitments values(?1,?2,?3,?4,?5,?6,?7,?8,'made',?9)",
                            params![
                                cid,
                                turn_id,
                                beneficiary,
                                mapping.conversation_id,
                                resource,
                                start,
                                end,
                                summary,
                                now
                            ],
                        )
                        .map_err(|e| MigrationError::Unavailable(e.to_string()))?;
                        target_table = Some("world_commitments");
                        target_id = Some(cid);
                        counts.applied += 1;
                    }
                }
                "life_intention" => {
                    let title = row
                        .payload
                        .as_object()
                        .and_then(|o| o.get("title"))
                        .and_then(Value::as_str)
                        .or_else(|| row.payload.as_str())
                        .unwrap_or("")
                        .trim();
                    if title.is_empty() {
                        outcome = "quarantined";
                        reason = Some("empty_life_intention".into());
                        counts.quarantined += 1;
                    } else {
                        let gstate = if row.state == "done" {
                            "completed"
                        } else if row.state == "deleted" {
                            "abandoned"
                        } else {
                            "active"
                        };
                        let gid = format!("{}:{}", dataset.source_instance, row.old_id);
                        tx.execute(
                            "insert into world_goals(id,motive_ref,title,state,updated_at)
                             values(?1,'migrated',?2,?3,?4)
                             on conflict(id) do update set title=excluded.title,state=excluded.state,updated_at=excluded.updated_at",
                            params![gid, title, gstate, now],
                        )
                        .map_err(|e| MigrationError::Unavailable(e.to_string()))?;
                        target_table = Some("world_goals");
                        target_id = Some(gid);
                        counts.applied += 1;
                    }
                }
                "social_baseline" => {
                    let obj = row.payload.as_object();
                    let person_id = obj.and_then(|o| o.get("person_id")).and_then(Value::as_str);
                    let audience = obj.and_then(|o| o.get("audience")).and_then(Value::as_str);
                    let asserted_by = obj
                        .and_then(|o| o.get("asserted_by"))
                        .and_then(Value::as_str);
                    let review_state = obj
                        .and_then(|o| o.get("review_state"))
                        .and_then(Value::as_str);
                    if let (Some(pid), Some(aud), Some(ab), Some(rs)) =
                        (person_id, audience, asserted_by, review_state)
                        && !pid.trim().is_empty()
                        && (aud == "private" || aud == "group")
                        && ab == "user"
                        && rs == "confirmed"
                    {
                        let gscope = obj
                            .and_then(|o| o.get("group_scope"))
                            .and_then(Value::as_str)
                            .unwrap_or("");
                        let fam = obj
                            .and_then(|o| o.get("familiarity"))
                            .and_then(Value::as_i64)
                            .unwrap_or(5000)
                            .clamp(0, 10000);
                        let trust = obj
                            .and_then(|o| o.get("trust"))
                            .and_then(Value::as_i64)
                            .unwrap_or(5000)
                            .clamp(0, 10000);
                        let warmth = obj
                            .and_then(|o| o.get("warmth"))
                            .and_then(Value::as_i64)
                            .unwrap_or(5000)
                            .clamp(0, 10000);
                        let tension = obj
                            .and_then(|o| o.get("tension"))
                            .and_then(Value::as_i64)
                            .unwrap_or(0)
                            .clamp(0, 10000);
                        tx.execute(
                            "insert into social_baselines(person_id,audience,group_scope,familiarity,trust,warmth,tension,asserted_by,review_state,rev,source_ref,updated_at)
                             values(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12)
                             on conflict(person_id,audience,group_scope) do update set
                                familiarity=excluded.familiarity,trust=excluded.trust,warmth=excluded.warmth,tension=excluded.tension,
                                rev=excluded.rev,source_ref=excluded.source_ref,updated_at=excluded.updated_at",
                            params![
                                pid,
                                aud,
                                gscope,
                                fam,
                                trust,
                                warmth,
                                tension,
                                ab,
                                rs,
                                rev_i64,
                                format!("{}:social:{}", dataset.source_instance, row.old_id),
                                now
                            ],
                        )
                        .map_err(|e| MigrationError::Unavailable(e.to_string()))?;
                        tx.execute(
                            "insert into global_social_baselines(person_id,familiarity,trust,warmth,tension,asserted_by,review_state,rev,source_ref,updated_at)
                             values(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10)
                             on conflict(person_id) do update set
                                familiarity=excluded.familiarity,trust=excluded.trust,warmth=excluded.warmth,
                                tension=max(global_social_baselines.tension,excluded.tension),
                                rev=excluded.rev,source_ref=excluded.source_ref,updated_at=excluded.updated_at",
                            params![
                                pid,
                                fam,
                                trust,
                                warmth,
                                tension,
                                ab,
                                rs,
                                rev_i64,
                                format!("{}:social:{}", dataset.source_instance, row.old_id),
                                now
                            ],
                        )
                        .map_err(|e| MigrationError::Unavailable(e.to_string()))?;
                        super::world::recompute_global_social_state(&tx, pid, now)
                            .map_err(|e| MigrationError::Unavailable(format!("{e:?}")))?;
                        target_table = Some("social_baselines");
                        target_id = Some(format!("{pid}:{aud}:{gscope}"));
                        counts.applied += 1;
                    } else {
                        // Missing/unconfirmed baseline: quarantine without resetting existing familiarity!
                        outcome = "quarantined";
                        reason = Some("unconfirmed_or_missing_baseline".into());
                        counts.quarantined += 1;
                    }
                }
                "member_revoke" => {
                    let Some(mapping) = resolve_scope(profile, &row.scope) else {
                        outcome = "quarantined";
                        reason = Some(format!("untrusted_scope:{}", row.scope));
                        counts.quarantined += 1;
                        tx.execute(
                            "insert into migration_ledger values(?1,?2,?3,?4,?5,?6,?7,null,null,?8,?9,?10,?11)",
                            params![dataset.source_instance, dataset.dataset, row.kind, row.old_id, rev_i64, pos_i64, digest, outcome, reason, owner, now],
                        )
                        .map_err(|e| MigrationError::Unavailable(e.to_string()))?;
                        continue;
                    };
                    let actor = row
                        .payload
                        .as_object()
                        .and_then(|o| o.get("actor_id"))
                        .and_then(Value::as_str)
                        .or_else(|| row.payload.as_str())
                        .ok_or_else(|| {
                            MigrationError::Corrupt("member_revoke missing actor_id".into())
                        })?;
                    let at = row.occurred_ms.unwrap_or(now);
                    tx.execute(
                        "update members set until=?1 where conversation=?2 and actor=?3 and (until is null or until>?1)",
                        params![at, mapping.conversation_id, actor],
                    )
                    .map_err(|e| MigrationError::Unavailable(e.to_string()))?;
                    tx.execute(
                        "update conversations set audience_version=audience_version+1 where id=?1",
                        [&mapping.conversation_id],
                    )
                    .map_err(|e| MigrationError::Unavailable(e.to_string()))?;
                    tx.execute("update memory_policy_epoch set rev=rev+1 where id=1", [])
                        .map_err(|e| MigrationError::Unavailable(e.to_string()))?;
                    target_table = Some("members");
                    target_id = Some(format!("{}:{}", mapping.conversation_id, actor));
                    counts.applied += 1;
                }
                "recall" => {
                    let Some(mapping) = resolve_scope(profile, &row.scope) else {
                        outcome = "quarantined";
                        reason = Some(format!("untrusted_scope:{}", row.scope));
                        counts.quarantined += 1;
                        tx.execute(
                            "insert into migration_ledger values(?1,?2,?3,?4,?5,?6,?7,null,null,?8,?9,?10,?11)",
                            params![dataset.source_instance, dataset.dataset, row.kind, row.old_id, rev_i64, pos_i64, digest, outcome, reason, owner, now],
                        )
                        .map_err(|e| MigrationError::Unavailable(e.to_string()))?;
                        continue;
                    };
                    let pk = mapping
                        .peer_kind
                        .as_deref()
                        .unwrap_or(mapping.kind.as_str());
                    let pid = mapping
                        .peer_id
                        .as_deref()
                        .unwrap_or(mapping.conversation_id.as_str());
                    let ch_kind = if profile.route_instance == "local:dev" {
                        "local"
                    } else {
                        "onebot"
                    };
                    tx.execute(
                        "insert or ignore into platform_recalls values(?1,?2,?3,?4,?5,?6,?7)",
                        params![
                            ch_kind,
                            profile.route_instance,
                            profile.self_id,
                            pk,
                            pid,
                            row.old_id,
                            row.occurred_ms.unwrap_or(now)
                        ],
                    )
                    .map_err(|e| MigrationError::Unavailable(e.to_string()))?;
                    target_table = Some("platform_recalls");
                    target_id = Some(row.old_id.clone());
                    outcome = "tombstone";
                    counts.applied += 1;
                    counts.tombstones += 1;
                }
                "divination_record" => {
                    let Some(mapping) = resolve_scope(profile, &row.scope) else {
                        outcome = "quarantined";
                        reason = Some(format!("untrusted_scope:{}", row.scope));
                        counts.quarantined += 1;
                        tx.execute(
                            "insert into migration_ledger values(?1,?2,?3,?4,?5,?6,?7,null,null,?8,?9,?10,?11)",
                            params![dataset.source_instance, dataset.dataset, row.kind, row.old_id, rev_i64, pos_i64, digest, outcome, reason, owner, now],
                        )
                        .map_err(|e| MigrationError::Unavailable(e.to_string()))?;
                        continue;
                    };
                    ensure_conversation_for_scope(&tx, profile, mapping)?;
                    let obj = row.payload.as_object().ok_or_else(|| {
                        MigrationError::Corrupt("divination_record payload must be object".into())
                    })?;
                    let rec_id = obj.get("id").and_then(Value::as_i64).unwrap_or(pos_i64);
                    tx.execute(
                        "insert or replace into divination_records values(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11)",
                        params![
                            rec_id,
                            obj.get("trace_id").and_then(Value::as_str).unwrap_or(""),
                            obj.get("created_at").and_then(Value::as_str).unwrap_or(""),
                            mapping.conversation_id,
                            obj.get("person_id").and_then(Value::as_str),
                            obj.get("method").and_then(Value::as_str).unwrap_or("fixture"),
                            obj.get("route").and_then(Value::as_str).unwrap_or("local"),
                            obj.get("question").and_then(Value::as_str),
                            obj.get("chart_text").and_then(Value::as_str).unwrap_or(""),
                            obj.get("reading").and_then(Value::as_str),
                            obj.get("status").and_then(Value::as_str).unwrap_or("done"),
                        ],
                    )
                    .map_err(|e| MigrationError::Unavailable(e.to_string()))?;
                    target_table = Some("divination_records");
                    target_id = Some(rec_id.to_string());
                    counts.applied += 1;
                }
                "divination_pending" => {
                    let Some(mapping) = resolve_scope(profile, &row.scope) else {
                        outcome = "quarantined";
                        reason = Some(format!("untrusted_scope:{}", row.scope));
                        counts.quarantined += 1;
                        tx.execute(
                            "insert into migration_ledger values(?1,?2,?3,?4,?5,?6,?7,null,null,?8,?9,?10,?11)",
                            params![dataset.source_instance, dataset.dataset, row.kind, row.old_id, rev_i64, pos_i64, digest, outcome, reason, owner, now],
                        )
                        .map_err(|e| MigrationError::Unavailable(e.to_string()))?;
                        continue;
                    };
                    ensure_conversation_for_scope(&tx, profile, mapping)?;
                    let obj = row.payload.as_object().ok_or_else(|| {
                        MigrationError::Corrupt("divination_pending payload must be object".into())
                    })?;
                    tx.execute(
                        "insert or replace into divination_pending values(?1,?2,?3,?4,?5,?6)",
                        params![
                            mapping.conversation_id,
                            obj.get("method")
                                .and_then(Value::as_str)
                                .unwrap_or("liuyao"),
                            obj.get("missing_json")
                                .and_then(Value::as_str)
                                .unwrap_or("[]"),
                            obj.get("input_json").and_then(Value::as_str),
                            obj.get("created_at").and_then(Value::as_str).unwrap_or(""),
                            obj.get("expires_at")
                                .and_then(Value::as_str)
                                .unwrap_or("2099-01-01T00:00:00Z"),
                        ],
                    )
                    .map_err(|e| MigrationError::Unavailable(e.to_string()))?;
                    target_table = Some("divination_pending");
                    target_id = Some(mapping.conversation_id.clone());
                    counts.applied += 1;
                }
                "divination_counter" => {
                    let Some(mapping) = resolve_scope(profile, &row.scope) else {
                        outcome = "quarantined";
                        reason = Some(format!("untrusted_scope:{}", row.scope));
                        counts.quarantined += 1;
                        tx.execute(
                            "insert into migration_ledger values(?1,?2,?3,?4,?5,?6,?7,null,null,?8,?9,?10,?11)",
                            params![dataset.source_instance, dataset.dataset, row.kind, row.old_id, rev_i64, pos_i64, digest, outcome, reason, owner, now],
                        )
                        .map_err(|e| MigrationError::Unavailable(e.to_string()))?;
                        continue;
                    };
                    ensure_conversation_for_scope(&tx, profile, mapping)?;
                    let obj = row.payload.as_object().ok_or_else(|| {
                        MigrationError::Corrupt("divination_counter payload must be object".into())
                    })?;
                    let day = obj
                        .get("day")
                        .and_then(Value::as_str)
                        .unwrap_or("2026-11-16");
                    let cnt = obj.get("count").and_then(Value::as_i64).unwrap_or(0);
                    tx.execute(
                        "insert or replace into divination_counters values(?1,?2,?3)",
                        params![mapping.conversation_id, day, cnt],
                    )
                    .map_err(|e| MigrationError::Unavailable(e.to_string()))?;
                    target_table = Some("divination_counters");
                    target_id = Some(format!("{}:{day}", mapping.conversation_id));
                    counts.applied += 1;
                }
                "history_message" => {
                    let Some(mapping) = resolve_scope(profile, &row.scope) else {
                        outcome = "quarantined";
                        reason = Some(format!("untrusted_scope:{}", row.scope));
                        counts.quarantined += 1;
                        tx.execute(
                            "insert into migration_ledger values(?1,?2,?3,?4,?5,?6,?7,null,null,?8,?9,?10,?11)",
                            params![dataset.source_instance, dataset.dataset, row.kind, row.old_id, rev_i64, pos_i64, digest, outcome, reason, owner, now],
                        )
                        .map_err(|e| MigrationError::Unavailable(e.to_string()))?;
                        continue;
                    };
                    ensure_conversation_for_scope(&tx, profile, mapping)?;
                    let obj = row.payload.as_object().ok_or_else(|| {
                        MigrationError::Corrupt("history_message payload must be object".into())
                    })?;
                    let role = obj.get("role").and_then(Value::as_str).unwrap_or("");
                    let content = obj.get("content").and_then(Value::as_str).unwrap_or("");
                    let occ = row.occurred_ms.unwrap_or(100);
                    let mid = format!("hist:{}:{}", dataset.source_instance, row.old_id);
                    if role == "system" {
                        // Imported historical system instructions are NEVER injected as runtime wire system!
                        outcome = "quarantined";
                        reason = Some("historical_system_isolated".into());
                        counts.quarantined += 1;
                    } else if role == "user" || role == "assistant" {
                        let ev_kind = if role == "user" {
                            "user_message"
                        } else {
                            "assistant_message"
                        };
                        tx.execute(
                            "update conversations set head=head+1 where id=?1",
                            [&mapping.conversation_id],
                        )
                        .map_err(|e| MigrationError::Unavailable(e.to_string()))?;
                        tx.execute(
                            "insert or ignore into events(message_id,conversation,seq,input_id,kind,body,occurred_at,audience_version)
                             select ?1,id,head,null,?2,?3,?4,audience_version from conversations where id=?5",
                            params![mid, ev_kind, content, occ, mapping.conversation_id],
                        )
                        .map_err(|e| MigrationError::Unavailable(e.to_string()))?;
                        tx.execute(
                            "insert or ignore into event_readers select distinct ?1,actor from members where conversation=?2 and until is null",
                            params![mid, mapping.conversation_id],
                        )
                        .map_err(|e| MigrationError::Unavailable(e.to_string()))?;
                        target_table = Some("events");
                        target_id = Some(mid);
                        counts.applied += 1;
                    } else {
                        outcome = "quarantined";
                        reason = Some(format!("unsupported_history_role:{role}"));
                        counts.quarantined += 1;
                    }
                }
                "history_checkpoint" => {
                    // Legacy `_checkpoint` (`{"role":"_checkpoint","content":{"id":"p17"}}`):
                    // Bind to preceding provable history event; never enter events/wire/summary/search.
                    let Some(mapping) = resolve_scope(profile, &row.scope) else {
                        outcome = "quarantined";
                        reason = Some(format!("untrusted_scope:{}", row.scope));
                        counts.quarantined += 1;
                        tx.execute(
                            "insert into migration_ledger values(?1,?2,?3,?4,?5,?6,?7,null,null,?8,?9,?10,?11)",
                            params![dataset.source_instance, dataset.dataset, row.kind, row.old_id, rev_i64, pos_i64, digest, outcome, reason, owner, now],
                        )
                        .map_err(|e| MigrationError::Unavailable(e.to_string()))?;
                        continue;
                    };
                    ensure_conversation_for_scope(&tx, profile, mapping)?;
                    let obj = row.payload.as_object().ok_or_else(|| {
                        MigrationError::Corrupt("history_checkpoint payload must be object".into())
                    })?;
                    let cp_id = obj
                        .get("checkpoint_id")
                        .and_then(Value::as_str)
                        .or_else(|| {
                            obj.get("content")
                                .and_then(Value::as_object)
                                .and_then(|c| c.get("id"))
                                .and_then(Value::as_str)
                        })
                        .unwrap_or(&row.old_id);
                    let raw_anchor = obj.get("anchor_message_id").and_then(Value::as_str);
                    let resolved_anchor: Option<(String, i64)> = if let Some(aid) = raw_anchor {
                        let prefixed = format!("hist:{}:{aid}", dataset.source_instance);
                        tx.query_row(
                            "select message_id,seq from events where conversation=?1 and (message_id=?2 or message_id=?3)",
                            params![mapping.conversation_id, aid, prefixed],
                            |r| Ok((r.get(0)?, r.get(1)?)),
                        )
                        .optional()
                        .map_err(|e| MigrationError::Unavailable(e.to_string()))?
                    } else {
                        None
                    };
                    let existing: Option<(Option<String>, Option<i64>, String)> = tx
                        .query_row(
                            "select anchor_message_id,anchor_seq,status from history_checkpoints
                             where source_instance=?1 and conversation=?2 and checkpoint_id=?3",
                            params![dataset.source_instance, mapping.conversation_id, cp_id],
                            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                        )
                        .optional()
                        .map_err(|e| MigrationError::Unavailable(e.to_string()))?;
                    match (existing, resolved_anchor) {
                        (Some((ex_mid, ex_seq, _)), Some((mid, seq)))
                            if ex_mid.as_deref() == Some(mid.as_str()) && ex_seq == Some(seq) =>
                        {
                            outcome = "duplicate";
                            counts.duplicate += 1;
                        }
                        (Some(_), _) => {
                            outcome = "quarantined";
                            reason = Some("conflicting_checkpoint_anchor".into());
                            counts.quarantined += 1;
                        }
                        (None, None) => {
                            tx.execute(
                                "insert into history_checkpoints values(?1,?2,?3,null,null,'quarantined','orphan_checkpoint',?4)",
                                params![dataset.source_instance, mapping.conversation_id, cp_id, now],
                            )
                            .map_err(|e| MigrationError::Unavailable(e.to_string()))?;
                            outcome = "quarantined";
                            reason = Some("orphan_checkpoint".into());
                            counts.quarantined += 1;
                        }
                        (None, Some((mid, seq))) => {
                            tx.execute(
                                "insert into history_checkpoints values(?1,?2,?3,?4,?5,'anchored',null,?6)",
                                params![dataset.source_instance, mapping.conversation_id, cp_id, mid, seq, now],
                            )
                            .map_err(|e| MigrationError::Unavailable(e.to_string()))?;
                            target_table = Some("history_checkpoints");
                            target_id = Some(format!(
                                "{}:{}:{}",
                                dataset.source_instance, mapping.conversation_id, cp_id
                            ));
                            counts.applied += 1;
                        }
                    }
                }
                "owner_actor" => {
                    let actor_id = row
                        .payload
                        .as_object()
                        .and_then(|o| o.get("actor_id"))
                        .and_then(Value::as_str)
                        .or_else(|| row.payload.as_str())
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .ok_or_else(|| {
                            MigrationError::Corrupt("owner_actor missing actor_id".into())
                        })?;
                    tx.execute("insert or ignore into actors(id) values(?1)", [actor_id])
                        .map_err(|e| MigrationError::Unavailable(e.to_string()))?;
                    tx.execute(
                        "insert or ignore into owner_actors(actor) values(?1)",
                        [actor_id],
                    )
                    .map_err(|e| MigrationError::Unavailable(e.to_string()))?;
                    target_table = Some("owner_actors");
                    target_id = Some(actor_id.to_owned());
                    counts.applied += 1;
                }
                "actor_binding" => {
                    let obj = row.payload.as_object().ok_or_else(|| {
                        MigrationError::Corrupt("actor_binding payload must be object".into())
                    })?;
                    let actor_id = req_nonempty_str(obj, "actor_id", "actor_binding")?;
                    let person_id = req_nonempty_str(obj, "person_id", "actor_binding")?;
                    let Some(person_suffix) = person_id.strip_prefix("person:") else {
                        return Err(MigrationError::Corrupt(format!(
                            "actor_binding person_id must start with 'person:': {person_id}"
                        )));
                    };
                    if person_suffix.trim().is_empty() {
                        return Err(MigrationError::Corrupt(
                            "actor_binding person_id suffix is empty".into(),
                        ));
                    }
                    tx.execute("insert or ignore into actors(id) values(?1)", [actor_id])
                        .map_err(|e| MigrationError::Unavailable(e.to_string()))?;
                    tx.execute(
                        "insert into memory_bindings(actor,person) values(?1,?2)
                         on conflict(actor) do update set person=excluded.person",
                        params![actor_id, person_id],
                    )
                    .map_err(|e| MigrationError::Unavailable(e.to_string()))?;
                    target_table = Some("memory_bindings");
                    target_id = Some(format!("{actor_id}:{person_id}"));
                    counts.applied += 1;
                }
                "group_allowlist" => {
                    let obj = row.payload.as_object().ok_or_else(|| {
                        MigrationError::Corrupt("group_allowlist payload must be object".into())
                    })?;
                    let group_id = req_nonempty_str(obj, "group_id", "group_allowlist")?;
                    let route_instance = obj
                        .get("route_instance")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .unwrap_or(profile.route_instance.as_str());
                    let self_id = obj
                        .get("self_id")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .unwrap_or(profile.self_id.as_str());
                    let enabled = i64::from(opt_bool_flag(obj, "enabled", true));
                    let require_mention = i64::from(opt_bool_flag(obj, "require_mention", false));
                    let natural_join = i64::from(opt_bool_flag(obj, "natural_join", true));
                    let cooldown_ms = obj
                        .get("cooldown_ms")
                        .and_then(Value::as_i64)
                        .unwrap_or(0)
                        .max(0);
                    let note = obj.get("note").and_then(Value::as_str).unwrap_or("");
                    let updated_by = obj
                        .get("updated_by")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .unwrap_or("migration");
                    let updated_at = obj
                        .get("updated_at")
                        .and_then(Value::as_i64)
                        .or(row.occurred_ms)
                        .unwrap_or(now);
                    tx.execute(
                        "insert into group_allowlist(
                            route_instance,self_id,group_id,enabled,require_mention,
                            natural_join,cooldown_ms,note,updated_at,updated_by
                         ) values(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10)
                         on conflict(route_instance,self_id,group_id) do update set
                            enabled=excluded.enabled,
                            require_mention=excluded.require_mention,
                            natural_join=excluded.natural_join,
                            cooldown_ms=excluded.cooldown_ms,
                            note=excluded.note,
                            updated_at=excluded.updated_at,
                            updated_by=excluded.updated_by",
                        params![
                            route_instance,
                            self_id,
                            group_id,
                            enabled,
                            require_mention,
                            natural_join,
                            cooldown_ms,
                            note,
                            updated_at,
                            updated_by
                        ],
                    )
                    .map_err(|e| MigrationError::Unavailable(e.to_string()))?;

                    let matched_scope = resolve_scope(profile, &row.scope).or_else(|| {
                        profile
                            .scope_map
                            .values()
                            .find(|m| m.kind == "group" && m.peer_id.as_deref() == Some(group_id))
                    });
                    if let Some(mapping) = matched_scope {
                        ensure_conversation_for_scope(&tx, profile, mapping)?;
                        tx.execute(
                            "insert into group_policies(conversation,enabled,require_mention,cooldown_ms,last_reply_at)
                             values(?1,?2,?3,?4,coalesce((select last_reply_at from group_policies where conversation=?1),null))
                             on conflict(conversation) do update set
                                enabled=excluded.enabled,
                                require_mention=excluded.require_mention,
                                cooldown_ms=excluded.cooldown_ms",
                            params![
                                mapping.conversation_id,
                                enabled,
                                require_mention,
                                cooldown_ms
                            ],
                        )
                        .map_err(|e| MigrationError::Unavailable(e.to_string()))?;
                    }
                    target_table = Some("group_allowlist");
                    target_id = Some(format!("{route_instance}:{self_id}:{group_id}"));
                    counts.applied += 1;
                }
                "private_allowlist" => {
                    let obj = row.payload.as_object().ok_or_else(|| {
                        MigrationError::Corrupt("private_allowlist payload must be object".into())
                    })?;
                    let user_id = req_nonempty_str(obj, "user_id", "private_allowlist")?;
                    let feature = obj
                        .get("feature")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .unwrap_or("chat");
                    let enabled = i64::from(opt_bool_flag(obj, "enabled", true));
                    let note = obj.get("note").and_then(Value::as_str).unwrap_or("");
                    let route_instance = obj
                        .get("route_instance")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .unwrap_or(profile.route_instance.as_str());
                    let self_id = obj
                        .get("self_id")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .unwrap_or(profile.self_id.as_str());
                    let updated_by = obj
                        .get("updated_by")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .unwrap_or("migration");
                    let updated_at = obj
                        .get("updated_at")
                        .and_then(Value::as_i64)
                        .or(row.occurred_ms)
                        .unwrap_or(now);
                    tx.execute(
                        "insert into private_allowlist(
                            route_instance,self_id,user_id,feature,enabled,note,updated_at,updated_by
                         ) values(?1,?2,?3,?4,?5,?6,?7,?8)
                         on conflict(route_instance,self_id,user_id,feature) do update set
                            enabled=excluded.enabled,
                            note=excluded.note,
                            updated_at=excluded.updated_at,
                            updated_by=excluded.updated_by",
                        params![
                            route_instance,
                            self_id,
                            user_id,
                            feature,
                            enabled,
                            note,
                            updated_at,
                            updated_by
                        ],
                    )
                    .map_err(|e| MigrationError::Unavailable(e.to_string()))?;
                    target_table = Some("private_allowlist");
                    target_id = Some(format!("{route_instance}:{self_id}:{user_id}:{feature}"));
                    counts.applied += 1;
                }
                "feature_gate" => {
                    let obj = row.payload.as_object().ok_or_else(|| {
                        MigrationError::Corrupt("feature_gate payload must be object".into())
                    })?;
                    let raw_scope = obj
                        .get("scope_key")
                        .or_else(|| obj.get("scope"))
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .unwrap_or_else(|| row.scope.trim());
                    if raw_scope.is_empty() {
                        return Err(MigrationError::Corrupt(
                            "feature_gate missing scope_key".into(),
                        ));
                    }
                    let scope_key = resolve_scope(profile, raw_scope)
                        .map(|m| m.conversation_id.as_str())
                        .unwrap_or(raw_scope);
                    let feature = req_nonempty_str(obj, "feature", "feature_gate")?;
                    let enabled = i64::from(req_bool_flag(obj, "enabled", "feature_gate")?);
                    let updated_by = obj
                        .get("updated_by")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .unwrap_or("migration");
                    let updated_at = obj
                        .get("updated_at")
                        .and_then(Value::as_i64)
                        .or(row.occurred_ms)
                        .unwrap_or(now);
                    tx.execute(
                        "insert into feature_gates(scope,feature,enabled,updated_by,updated_at)
                         values(?1,?2,?3,?4,?5)
                         on conflict(scope,feature) do update set
                            enabled=excluded.enabled,
                            updated_by=excluded.updated_by,
                            updated_at=excluded.updated_at",
                        params![scope_key, feature, enabled, updated_by, updated_at],
                    )
                    .map_err(|e| MigrationError::Unavailable(e.to_string()))?;
                    target_table = Some("feature_gates");
                    target_id = Some(format!("{scope_key}:{feature}"));
                    counts.applied += 1;
                }
                "graph_node" => {
                    let obj = row.payload.as_object().ok_or_else(|| {
                        MigrationError::Corrupt("graph_node payload must be object".into())
                    })?;
                    let node_key = req_nonempty_str(obj, "node_key", "graph_node")?;
                    let canonical_value = req_nonempty_str(obj, "canonical_value", "graph_node")?;
                    let display_value = req_nonempty_str(obj, "display_value", "graph_node")?;
                    let node_type = obj
                        .get("node_type")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .unwrap_or("entity");
                    let updated_at = obj
                        .get("updated_at")
                        .and_then(Value::as_i64)
                        .or(row.occurred_ms)
                        .or(row.known_ms)
                        .unwrap_or(now);
                    tx.execute(
                        "insert into memory_graph_nodes(node_key,node_type,canonical_value,display_value,updated_at)
                         values(?1,?2,?3,?4,?5)
                         on conflict(node_key) do update set
                            node_type=excluded.node_type,
                            canonical_value=excluded.canonical_value,
                            display_value=excluded.display_value,
                            updated_at=max(memory_graph_nodes.updated_at, excluded.updated_at)",
                        params![node_key, node_type, canonical_value, display_value, updated_at],
                    )
                    .map_err(|e| MigrationError::Unavailable(e.to_string()))?;
                    target_table = Some("memory_graph_nodes");
                    target_id = Some(node_key.to_owned());
                    counts.applied += 1;
                }
                "graph_relation" => {
                    let obj = row.payload.as_object().ok_or_else(|| {
                        MigrationError::Corrupt("graph_relation payload must be object".into())
                    })?;
                    let subject = req_nonempty_str(obj, "subject", "graph_relation")?;
                    let predicate = req_nonempty_str(obj, "predicate", "graph_relation")?;
                    let object = req_nonempty_str(obj, "object", "graph_relation")?;
                    let mem_kind = obj
                        .get("memory_kind")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .unwrap_or("graph");
                    let mem_id = obj
                        .get("memory_id")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .unwrap_or(row.old_id.as_str());
                    let subj_canon = canonical_graph_node_value(
                        subject.strip_prefix("person:").unwrap_or(subject),
                    );
                    let obj_canon = canonical_graph_node_value(
                        object.strip_prefix("person:").unwrap_or(object),
                    );
                    let default_subj_type = if subject.starts_with("person:") {
                        "person"
                    } else {
                        "entity"
                    };
                    let default_obj_type = if object.starts_with("person:") {
                        "person"
                    } else {
                        "entity"
                    };
                    let subject_type = obj
                        .get("subject_type")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .unwrap_or(default_subj_type);
                    let object_type = obj
                        .get("object_type")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .unwrap_or(default_obj_type);
                    let subject_node_key = obj
                        .get("subject_node_key")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned)
                        .unwrap_or_else(|| format!("{subject_type}:{subj_canon}"));
                    let object_node_key = obj
                        .get("object_node_key")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned)
                        .unwrap_or_else(|| format!("{object_type}:{obj_canon}"));
                    let weight_bp = obj
                        .get("weight_bp")
                        .and_then(Value::as_i64)
                        .unwrap_or(10_000)
                        .clamp(0, 10_000);
                    let confidence_bp = obj
                        .get("confidence_bp")
                        .and_then(Value::as_i64)
                        .unwrap_or(8_000)
                        .clamp(0, 10_000);
                    let asserted_by = obj
                        .get("asserted_by")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .unwrap_or("migration");
                    let attribution = obj
                        .get("attribution")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .unwrap_or("migration");
                    let status = obj
                        .get("status")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .unwrap_or("active");
                    if !matches!(status, "active" | "superseded" | "deleted") {
                        return Err(MigrationError::Corrupt(format!(
                            "invalid graph_relation status: {status}"
                        )));
                    }
                    let ts = row.occurred_ms.or(row.known_ms).unwrap_or(now);

                    tx.execute(
                        "insert or ignore into memory_graph_nodes(node_key,node_type,canonical_value,display_value,updated_at)
                         values(?1,?2,?3,?4,?5)",
                        params![subject_node_key, subject_type, subj_canon, subject, ts],
                    )
                    .map_err(|e| MigrationError::Unavailable(e.to_string()))?;
                    tx.execute(
                        "insert or ignore into memory_graph_nodes(node_key,node_type,canonical_value,display_value,updated_at)
                         values(?1,?2,?3,?4,?5)",
                        params![object_node_key, object_type, obj_canon, object, ts],
                    )
                    .map_err(|e| MigrationError::Unavailable(e.to_string()))?;

                    tx.execute(
                        "insert into memory_relations(instance,kind,id,rev,subject,predicate,object,asserted_by,attribution)
                         values(?1,?2,?3,?4,?5,?6,?7,?8,?9)
                         on conflict(instance,kind,id,rev,subject,predicate,object) do update set
                            asserted_by=excluded.asserted_by,
                            attribution=excluded.attribution",
                        params![
                            dataset.source_instance,
                            mem_kind,
                            mem_id,
                            rev_i64,
                            subject,
                            predicate,
                            object,
                            asserted_by,
                            attribution
                        ],
                    )
                    .map_err(|e| MigrationError::Unavailable(e.to_string()))?;

                    tx.execute(
                        "insert into memory_relation_meta(
                            instance,kind,id,rev,subject,predicate,object,
                            subject_node_key,object_node_key,weight_bp,confidence_bp,status
                         ) values(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12)
                         on conflict(instance,kind,id,rev,subject,predicate,object) do update set
                            subject_node_key=excluded.subject_node_key,
                            object_node_key=excluded.object_node_key,
                            weight_bp=excluded.weight_bp,
                            confidence_bp=excluded.confidence_bp,
                            status=excluded.status",
                        params![
                            dataset.source_instance,
                            mem_kind,
                            mem_id,
                            rev_i64,
                            subject,
                            predicate,
                            object,
                            subject_node_key,
                            object_node_key,
                            weight_bp,
                            confidence_bp,
                            status
                        ],
                    )
                    .map_err(|e| MigrationError::Unavailable(e.to_string()))?;

                    tx.execute(
                        "delete from memory_graph_fts
                         where instance=?1 and kind=?2 and id=?3 and rev=?4
                           and subject=?5 and predicate=?6 and object=?7",
                        params![
                            dataset.source_instance,
                            mem_kind,
                            mem_id,
                            rev_i64,
                            subject,
                            predicate,
                            object
                        ],
                    )
                    .map_err(|e| MigrationError::Unavailable(e.to_string()))?;
                    if status == "active" {
                        let tokens = silian_memory::tokenize_for_fts(&format!(
                            "{subject} {predicate} {object}"
                        ));
                        if !tokens.is_empty() {
                            tx.execute(
                                "insert into memory_graph_fts(tokens,instance,kind,id,rev,subject,predicate,object)
                                 values(?1,?2,?3,?4,?5,?6,?7,?8)",
                                params![
                                    tokens,
                                    dataset.source_instance,
                                    mem_kind,
                                    mem_id,
                                    rev_i64,
                                    subject,
                                    predicate,
                                    object
                                ],
                            )
                            .map_err(|e| MigrationError::Unavailable(e.to_string()))?;
                        }
                    }

                    target_table = Some("memory_relations");
                    target_id = Some(format!(
                        "{}:{}:{}:{}",
                        dataset.source_instance, mem_kind, mem_id, rev_i64
                    ));
                    counts.applied += 1;
                }
                "social_observation" => {
                    let obj = row.payload.as_object().ok_or_else(|| {
                        MigrationError::Corrupt("social_observation payload must be object".into())
                    })?;
                    let person_id = req_nonempty_str(obj, "person_id", "social_observation")?;
                    let audience = req_nonempty_str(obj, "audience", "social_observation")?;
                    if !matches!(audience, "private" | "group") {
                        return Err(MigrationError::Corrupt(format!(
                            "invalid social_observation audience: {audience}"
                        )));
                    }
                    let group_scope = obj.get("group_scope").and_then(Value::as_str).unwrap_or("");
                    let obs_kind = req_nonempty_str(obj, "kind", "social_observation")?;
                    let valence = obj.get("valence").and_then(Value::as_i64).ok_or_else(|| {
                        MigrationError::Corrupt("social_observation missing valence".into())
                    })?;
                    let intensity =
                        obj.get("intensity")
                            .and_then(Value::as_i64)
                            .ok_or_else(|| {
                                MigrationError::Corrupt(
                                    "social_observation missing intensity".into(),
                                )
                            })?;
                    let judgment = req_nonempty_str(obj, "judgment", "social_observation")?;
                    let asserted_by = req_nonempty_str(obj, "asserted_by", "social_observation")?;
                    let review_state = req_nonempty_str(obj, "review_state", "social_observation")?;
                    let support_ref = req_nonempty_str(obj, "support_ref", "social_observation")?;
                    let counter_ref = obj.get("counter_ref").and_then(Value::as_str);
                    let valid_until = obj.get("valid_until").and_then(Value::as_i64);
                    let superseded_by = obj.get("superseded_by").and_then(Value::as_str);
                    let retracted = i64::from(opt_bool_flag(obj, "retracted", false));
                    let occurred_at = obj
                        .get("occurred_at")
                        .and_then(Value::as_i64)
                        .or(row.occurred_ms)
                        .or(row.known_ms)
                        .unwrap_or(now);
                    let obs_id = obj
                        .get("id")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned)
                        .unwrap_or_else(|| {
                            format!("mig-so:{}:{}", dataset.source_instance, row.old_id)
                        });

                    tx.execute(
                        "insert into social_observations(
                            id,person_id,audience,group_scope,kind,valence,intensity,judgment,
                            asserted_by,review_state,support_ref,counter_ref,valid_until,
                            superseded_by,retracted,occurred_at
                         ) values(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16)
                         on conflict(id) do update set
                            person_id=excluded.person_id,
                            audience=excluded.audience,
                            group_scope=excluded.group_scope,
                            kind=excluded.kind,
                            valence=excluded.valence,
                            intensity=excluded.intensity,
                            judgment=excluded.judgment,
                            asserted_by=excluded.asserted_by,
                            review_state=excluded.review_state,
                            support_ref=excluded.support_ref,
                            counter_ref=excluded.counter_ref,
                            valid_until=excluded.valid_until,
                            superseded_by=excluded.superseded_by,
                            retracted=excluded.retracted,
                            occurred_at=excluded.occurred_at",
                        params![
                            obs_id,
                            person_id,
                            audience,
                            group_scope,
                            obs_kind,
                            valence,
                            intensity,
                            judgment,
                            asserted_by,
                            review_state,
                            support_ref,
                            counter_ref,
                            valid_until,
                            superseded_by,
                            retracted,
                            occurred_at
                        ],
                    )
                    .map_err(|e| MigrationError::Unavailable(e.to_string()))?;
                    super::world::recompute_global_social_state(&tx, person_id, now)
                        .map_err(|e| MigrationError::Unavailable(format!("{e:?}")))?;
                    target_table = Some("social_observations");
                    target_id = Some(obs_id);
                    counts.applied += 1;
                }
                "mood_state" => {
                    let obj = row.payload.as_object().ok_or_else(|| {
                        MigrationError::Corrupt("mood_state payload must be object".into())
                    })?;
                    let valence_bp = obj
                        .get("valence_bp")
                        .and_then(Value::as_i64)
                        .ok_or_else(|| {
                            MigrationError::Corrupt("mood_state missing valence_bp".into())
                        })?
                        .clamp(-10_000, 10_000);
                    let arousal_bp = obj
                        .get("arousal_bp")
                        .and_then(Value::as_i64)
                        .ok_or_else(|| {
                            MigrationError::Corrupt("mood_state missing arousal_bp".into())
                        })?
                        .clamp(0, 10_000);
                    let stress_carry_bp = obj
                        .get("stress_carry_bp")
                        .and_then(Value::as_i64)
                        .ok_or_else(|| {
                            MigrationError::Corrupt("mood_state missing stress_carry_bp".into())
                        })?
                        .clamp(0, 10_000);
                    let last_event_tag = obj
                        .get("last_event_tag")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .unwrap_or("migrated");
                    let updated_at_ms = obj
                        .get("updated_at_ms")
                        .and_then(Value::as_i64)
                        .or(row.occurred_ms)
                        .unwrap_or(now);
                    tx.execute(
                        "insert into persona_mood_state(
                            id,valence_bp,arousal_bp,stress_carry_bp,last_event_tag,updated_at_ms
                         ) values(1,?1,?2,?3,?4,?5)
                         on conflict(id) do update set
                            valence_bp=excluded.valence_bp,
                            arousal_bp=excluded.arousal_bp,
                            stress_carry_bp=excluded.stress_carry_bp,
                            last_event_tag=excluded.last_event_tag,
                            updated_at_ms=excluded.updated_at_ms",
                        params![
                            valence_bp,
                            arousal_bp,
                            stress_carry_bp,
                            last_event_tag,
                            updated_at_ms
                        ],
                    )
                    .map_err(|e| MigrationError::Unavailable(e.to_string()))?;
                    target_table = Some("persona_mood_state");
                    target_id = Some("1".into());
                    counts.applied += 1;
                }
                "life_diary" => {
                    let obj = row.payload.as_object().ok_or_else(|| {
                        MigrationError::Corrupt("life_diary payload must be object".into())
                    })?;
                    let local_date = req_nonempty_str(obj, "local_date", "life_diary")?;
                    if !is_valid_iso_date(local_date) {
                        return Err(MigrationError::Corrupt(format!(
                            "invalid life_diary local_date: {local_date}"
                        )));
                    }
                    let diary_text = req_nonempty_str(obj, "diary_text", "life_diary")?;
                    let highlights_json = if let Some(raw_hl) =
                        obj.get("highlights_json").and_then(Value::as_str)
                    {
                        let parsed: Vec<String> = serde_json::from_str(raw_hl).map_err(|e| {
                            MigrationError::Corrupt(format!(
                                "invalid life_diary highlights_json: {e}"
                            ))
                        })?;
                        serde_json::to_string(&parsed)
                            .map_err(|e| MigrationError::Corrupt(e.to_string()))?
                    } else {
                        serde_json::to_string(&opt_string_vec(obj, "highlights"))
                            .map_err(|e| MigrationError::Corrupt(e.to_string()))?
                    };
                    let used_fallback = i64::from(opt_bool_flag(obj, "used_fallback", false));
                    let created_at_ms = obj
                        .get("created_at_ms")
                        .and_then(Value::as_i64)
                        .or(row.occurred_ms)
                        .unwrap_or(now);
                    let updated_at_ms = obj
                        .get("updated_at_ms")
                        .and_then(Value::as_i64)
                        .unwrap_or(created_at_ms);
                    tx.execute(
                        "insert into life_diaries(
                            local_date,diary_text,highlights_json,used_fallback,created_at_ms,updated_at_ms
                         ) values(?1,?2,?3,?4,?5,?6)
                         on conflict(local_date) do update set
                            diary_text=excluded.diary_text,
                            highlights_json=excluded.highlights_json,
                            used_fallback=excluded.used_fallback,
                            updated_at_ms=excluded.updated_at_ms",
                        params![
                            local_date,
                            diary_text,
                            highlights_json,
                            used_fallback,
                            created_at_ms,
                            updated_at_ms
                        ],
                    )
                    .map_err(|e| MigrationError::Unavailable(e.to_string()))?;
                    target_table = Some("life_diaries");
                    target_id = Some(local_date.to_owned());
                    counts.applied += 1;
                }
                "world_goal" => {
                    let obj = row.payload.as_object().ok_or_else(|| {
                        MigrationError::Corrupt("world_goal payload must be object".into())
                    })?;
                    let title = req_nonempty_str(obj, "title", "world_goal")?;
                    let gid = obj
                        .get("id")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned)
                        .unwrap_or_else(|| {
                            format!("mig-goal:{}:{}", dataset.source_instance, row.old_id)
                        });
                    let motive_ref = obj
                        .get("motive_ref")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .unwrap_or("migrated");
                    let state = obj
                        .get("state")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .unwrap_or("active");
                    if !matches!(
                        state,
                        "brewing" | "active" | "paused" | "completed" | "abandoned"
                    ) {
                        return Err(MigrationError::Corrupt(format!(
                            "invalid world_goal state: {state}"
                        )));
                    }
                    let updated_at = obj
                        .get("updated_at")
                        .and_then(Value::as_i64)
                        .or(row.occurred_ms)
                        .unwrap_or(now);
                    tx.execute(
                        "insert into world_goals(id,motive_ref,title,state,updated_at)
                         values(?1,?2,?3,?4,?5)
                         on conflict(id) do update set
                            motive_ref=excluded.motive_ref,
                            title=excluded.title,
                            state=excluded.state,
                            updated_at=excluded.updated_at",
                        params![gid, motive_ref, title, state, updated_at],
                    )
                    .map_err(|e| MigrationError::Unavailable(e.to_string()))?;
                    target_table = Some("world_goals");
                    target_id = Some(gid);
                    counts.applied += 1;
                }
                "living_self" => {
                    let obj = row.payload.as_object().ok_or_else(|| {
                        MigrationError::Corrupt("living_self payload must be object".into())
                    })?;
                    let state_val = obj.get("state").ok_or_else(|| {
                        MigrationError::Corrupt("living_self missing state".into())
                    })?;
                    let mut parsed_state: silian_world::LivingSelfState = match state_val {
                        Value::Object(_) => {
                            serde_json::from_value(state_val.clone()).map_err(|e| {
                                MigrationError::Corrupt(format!("invalid living_self state: {e}"))
                            })?
                        }
                        Value::String(s) => serde_json::from_str(s).map_err(|e| {
                            MigrationError::Corrupt(format!("invalid living_self state JSON: {e}"))
                        })?,
                        _ => {
                            return Err(MigrationError::Corrupt(
                                "living_self state must be object or JSON string".into(),
                            ));
                        }
                    };
                    parsed_state.sanitize();
                    let state_json = serde_json::to_string(&parsed_state)
                        .map_err(|e| MigrationError::Corrupt(e.to_string()))?;
                    let pinned_keys =
                        living_self::sanitize_pinned_keys(&opt_string_vec(obj, "pinned_keys"));
                    let pins_json = serde_json::to_string(&pinned_keys)
                        .map_err(|e| MigrationError::Corrupt(e.to_string()))?;
                    let summary = obj
                        .get("summary")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .unwrap_or("migrated initial living self");
                    let updated_by = obj
                        .get("updated_by")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .unwrap_or("migration");
                    let updated_at_ms = obj
                        .get("updated_at_ms")
                        .and_then(Value::as_i64)
                        .or(row.occurred_ms)
                        .unwrap_or(now);

                    let existing: Option<(i64, String, String, String)> = tx
                        .query_row(
                            "select active_version, state_json, pinned_keys_json, last_auto_evolved_day
                             from persona_living_self where id=1",
                            [],
                            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
                        )
                        .optional()
                        .map_err(|e| MigrationError::Unavailable(e.to_string()))?;

                    let needs_version = match &existing {
                        None => true,
                        Some((_, cur_state_json, cur_pins_json, _)) => {
                            cur_state_json != &state_json || cur_pins_json != &pins_json
                        }
                    };
                    if needs_version {
                        let parent_ver = existing.as_ref().map(|e| e.0).unwrap_or(0);
                        let last_day = existing.as_ref().map(|e| e.3.as_str()).unwrap_or("");
                        tx.execute(
                            "insert into persona_living_self_versions(
                                parent_version,origin,state_json,diff_json,evidence_refs_json,
                                summary,created_at_ms,created_by
                             ) values(?1,'init',?2,'{}','[]',?3,?4,?5)",
                            params![parent_ver, state_json, summary, updated_at_ms, updated_by],
                        )
                        .map_err(|e| MigrationError::Unavailable(e.to_string()))?;
                        let new_ver = tx.last_insert_rowid();
                        tx.execute(
                            "insert into persona_living_self(
                                id,active_version,state_json,pinned_keys_json,
                                last_auto_evolved_day,updated_at_ms,updated_by
                             ) values(1,?1,?2,?3,?4,?5,?6)
                             on conflict(id) do update set
                                active_version=excluded.active_version,
                                state_json=excluded.state_json,
                                pinned_keys_json=excluded.pinned_keys_json,
                                last_auto_evolved_day=excluded.last_auto_evolved_day,
                                updated_at_ms=excluded.updated_at_ms,
                                updated_by=excluded.updated_by",
                            params![
                                new_ver,
                                state_json,
                                pins_json,
                                last_day,
                                updated_at_ms,
                                updated_by
                            ],
                        )
                        .map_err(|e| MigrationError::Unavailable(e.to_string()))?;
                    }
                    target_table = Some("persona_living_self");
                    target_id = Some("1".into());
                    counts.applied += 1;
                }
                "qzone_post_audit" => {
                    let obj = row.payload.as_object().ok_or_else(|| {
                        MigrationError::Corrupt("qzone_post_audit payload must be object".into())
                    })?;
                    let record_id = obj
                        .get("record_id")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned)
                        .unwrap_or_else(|| {
                            format!("mig-qz:{}:{}", dataset.source_instance, row.old_id)
                        });
                    let trigger_kind = req_nonempty_str(obj, "trigger_kind", "qzone_post_audit")?;
                    if !matches!(
                        trigger_kind,
                        "auto"
                            | "command_preview"
                            | "command_draft"
                            | "command_direct"
                            | "reply_comment"
                            | "delete"
                    ) {
                        return Err(MigrationError::Corrupt(format!(
                            "invalid qzone_post_audit trigger_kind: {trigger_kind}"
                        )));
                    }
                    let status = req_nonempty_str(obj, "status", "qzone_post_audit")?;
                    if !matches!(
                        status,
                        "dry_run"
                            | "pending"
                            | "published"
                            | "blocked_review"
                            | "failed"
                            | "deleted"
                    ) {
                        return Err(MigrationError::Corrupt(format!(
                            "invalid qzone_post_audit status: {status}"
                        )));
                    }
                    let content_preview = match obj.get("content_preview") {
                        Some(Value::String(s)) => s.as_str(),
                        None => "",
                        Some(_) => {
                            return Err(MigrationError::Corrupt(
                                "qzone_post_audit content_preview must be string".into(),
                            ));
                        }
                    };
                    let tid = obj.get("tid").and_then(Value::as_str);
                    let review_reason = obj.get("review_reason").and_then(Value::as_str);
                    let created_at = obj
                        .get("created_at")
                        .and_then(Value::as_i64)
                        .or(row.occurred_ms)
                        .unwrap_or(now);
                    let updated_at = obj
                        .get("updated_at")
                        .and_then(Value::as_i64)
                        .unwrap_or(created_at);
                    tx.execute(
                        "insert into qzone_posts_audit(
                            record_id,tid,trigger_kind,status,content_preview,
                            review_reason,created_at,updated_at
                         ) values(?1,?2,?3,?4,?5,?6,?7,?8)
                         on conflict(record_id) do update set
                            tid=excluded.tid,
                            trigger_kind=excluded.trigger_kind,
                            status=excluded.status,
                            content_preview=excluded.content_preview,
                            review_reason=excluded.review_reason,
                            updated_at=excluded.updated_at",
                        params![
                            record_id,
                            tid,
                            trigger_kind,
                            status,
                            content_preview,
                            review_reason,
                            created_at,
                            updated_at
                        ],
                    )
                    .map_err(|e| MigrationError::Unavailable(e.to_string()))?;
                    target_table = Some("qzone_posts_audit");
                    target_id = Some(record_id);
                    counts.applied += 1;
                }
                "qq_admin_config" => {
                    let obj = row.payload.as_object().ok_or_else(|| {
                        MigrationError::Corrupt("qq_admin_config payload must be object".into())
                    })?;
                    let cfg_val = obj.get("config").ok_or_else(|| {
                        MigrationError::Corrupt("qq_admin_config missing config".into())
                    })?;
                    let cfg_obj: Value = match cfg_val {
                        Value::Object(_) => cfg_val.clone(),
                        Value::String(s) => {
                            let parsed: Value = serde_json::from_str(s).map_err(|e| {
                                MigrationError::Corrupt(format!(
                                    "invalid qq_admin_config JSON string: {e}"
                                ))
                            })?;
                            if !parsed.is_object() {
                                return Err(MigrationError::Corrupt(
                                    "qq_admin_config config must be JSON object".into(),
                                ));
                            }
                            parsed
                        }
                        _ => {
                            return Err(MigrationError::Corrupt(
                                "qq_admin_config config must be JSON object".into(),
                            ));
                        }
                    };
                    let config_json = serde_json::to_string(&cfg_obj)
                        .map_err(|e| MigrationError::Corrupt(e.to_string()))?;
                    let updated_by = obj
                        .get("updated_by")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .unwrap_or("migration");
                    let updated_at = obj
                        .get("updated_at")
                        .and_then(Value::as_i64)
                        .or(row.occurred_ms)
                        .unwrap_or(now);
                    tx.execute(
                        "insert into qq_admin_config(id,config_json,updated_at,updated_by)
                         values(1,?1,?2,?3)
                         on conflict(id) do update set
                            config_json=excluded.config_json,
                            updated_at=excluded.updated_at,
                            updated_by=excluded.updated_by",
                        params![config_json, updated_at, updated_by],
                    )
                    .map_err(|e| MigrationError::Unavailable(e.to_string()))?;
                    target_table = Some("qq_admin_config");
                    target_id = Some("1".into());
                    counts.applied += 1;
                }
                "visual_asset" => {
                    if row.state == "deleted" {
                        let obj = row.payload.as_object().ok_or_else(|| {
                            MigrationError::Corrupt("visual_asset payload must be object".into())
                        })?;
                        let asset_id = req_nonempty_str(obj, "asset_id", "visual_asset")?;
                        if !visual_assets::is_valid_asset_id(asset_id) {
                            return Err(MigrationError::Corrupt(format!(
                                "invalid visual_asset asset_id: {asset_id}"
                            )));
                        }
                        tx.execute(
                            "delete from visual_reference_assets where asset_id=?1",
                            [asset_id],
                        )
                        .map_err(|e| MigrationError::Unavailable(e.to_string()))?;
                        target_table = Some("visual_reference_assets");
                        target_id = Some(asset_id.to_owned());
                        outcome = "tombstone";
                        counts.applied += 1;
                        counts.tombstones += 1;
                    } else {
                        let staged = staged_visual_assets.get(&row_idx).ok_or_else(|| {
                            MigrationError::Corrupt(format!(
                                "visual_asset row {row_idx} was not pre-staged"
                            ))
                        })?;
                        tx.execute(
                            "insert into visual_reference_assets(
                                asset_id,category,variant,display_name,caption_template,tags_json,
                                priority,enabled,sha256,mime_type,byte_size,file_rel_path,
                                created_at_ms,updated_at_ms
                             ) values(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14)
                             on conflict(asset_id) do update set
                                category=excluded.category,
                                variant=excluded.variant,
                                display_name=excluded.display_name,
                                caption_template=excluded.caption_template,
                                tags_json=excluded.tags_json,
                                priority=excluded.priority,
                                enabled=excluded.enabled,
                                sha256=excluded.sha256,
                                mime_type=excluded.mime_type,
                                byte_size=excluded.byte_size,
                                file_rel_path=excluded.file_rel_path,
                                updated_at_ms=excluded.updated_at_ms",
                            params![
                                staged.asset_id,
                                staged.category,
                                staged.variant,
                                staged.display_name,
                                staged.caption_template,
                                staged.tags_json,
                                staged.priority,
                                staged.enabled,
                                staged.sha256,
                                staged.mime_type,
                                staged.byte_size,
                                staged.file_rel_path,
                                staged.created_at_ms,
                                staged.updated_at_ms
                            ],
                        )
                        .map_err(|e| MigrationError::Unavailable(e.to_string()))?;
                        target_table = Some("visual_reference_assets");
                        target_id = Some(staged.asset_id.clone());
                        counts.applied += 1;
                    }
                }
                other => {
                    outcome = "excluded";
                    reason = Some(format!("unsupported_row_kind:{other}"));
                    counts.excluded += 1;
                }
            }

            tx.execute(
                "insert into migration_ledger values(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13)",
                params![
                    dataset.source_instance,
                    dataset.dataset,
                    row.kind,
                    row.old_id,
                    rev_i64,
                    pos_i64,
                    digest,
                    target_table,
                    target_id,
                    outcome,
                    reason,
                    owner,
                    now
                ],
            )
            .map_err(|e| MigrationError::Unavailable(e.to_string()))?;
        }

        // Update dataset ledger counters & cursor atomically!
        tx.execute(
            "insert into migration_datasets(
                source_instance,dataset,manifest_digest,schema_id,file_digest,capture_method,
                cursor,delete_through,proof_type,
                read_count,applied_count,tombstone_count,duplicate_count,stale_count,quarantined_count,excluded_count
             ) values(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16)
             on conflict(source_instance,dataset) do update set
                manifest_digest=excluded.manifest_digest,
                cursor=max(migration_datasets.cursor, excluded.cursor),
                delete_through=max(migration_datasets.delete_through, excluded.delete_through),
                read_count=migration_datasets.read_count+excluded.read_count,
                applied_count=migration_datasets.applied_count+excluded.applied_count,
                tombstone_count=migration_datasets.tombstone_count+excluded.tombstone_count,
                duplicate_count=migration_datasets.duplicate_count+excluded.duplicate_count,
                stale_count=migration_datasets.stale_count+excluded.stale_count,
                quarantined_count=migration_datasets.quarantined_count+excluded.quarantined_count,
                excluded_count=migration_datasets.excluded_count+excluded.excluded_count",
            params![
                dataset.source_instance,
                dataset.dataset,
                manifest_digest,
                dataset.schema_id,
                dataset.file_digest,
                dataset.capture_method,
                dataset.to as i64,
                dataset.delete_through as i64,
                dataset.proof_type,
                counts.read as i64,
                counts.applied as i64,
                counts.tombstones as i64,
                counts.duplicate as i64,
                counts.stale as i64,
                counts.quarantined as i64,
                counts.excluded as i64,
            ],
        )
        .map_err(|e| MigrationError::Unavailable(e.to_string()))?;

        history::flush(&tx).map_err(|e| MigrationError::Unavailable(format!("{e:?}")))?;
        tx.commit()
            .map_err(|e| MigrationError::Unavailable(e.to_string()))?;
        self.invalidate_cache();
        Ok(counts)
    }

    fn verify_candidate_impl(&self, expected: &Expected) -> Result<Reconciliation, MigrationError> {
        let c = self
            .db
            .lock()
            .map_err(|_| MigrationError::Unavailable("db lock".into()))?;
        let (state_str, m_digest_opt): (String, Option<String>) = c
            .query_row(
                "select state,manifest_digest from migration_state where id=1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .map_err(|_| MigrationError::Incomplete("migration_state missing".into()))?;
        let state = MigrationState::parse(&state_str).ok_or_else(|| {
            MigrationError::Corrupt(format!("invalid migration state: {state_str}"))
        })?;
        let manifest_digest = m_digest_opt
            .ok_or_else(|| MigrationError::Incomplete("no manifest applied yet".into()))?;
        let (journal_seq, journal_digest): (i64, String) = c
            .query_row(
                "select seq,hex(digest) from watermark where id=1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .map_err(|e| MigrationError::Corrupt(e.to_string()))?;

        let mut counts_by_dataset = BTreeMap::new();
        {
            let mut stmt = c
                .prepare("select source_instance,dataset,read_count,applied_count,tombstone_count,duplicate_count,stale_count,quarantined_count,excluded_count,cursor from migration_datasets order by source_instance,dataset")
                .map_err(|e| MigrationError::Unavailable(e.to_string()))?;
            let mut rows = stmt
                .query([])
                .map_err(|e| MigrationError::Unavailable(e.to_string()))?;
            while let Some(r) = rows
                .next()
                .map_err(|e| MigrationError::Unavailable(e.to_string()))?
            {
                let si: String = r
                    .get(0)
                    .map_err(|e| MigrationError::Unavailable(e.to_string()))?;
                let ds: String = r
                    .get(1)
                    .map_err(|e| MigrationError::Unavailable(e.to_string()))?;
                counts_by_dataset.insert(
                    format!("{si}:{ds}"),
                    PageCounts {
                        read: r.get::<_, i64>(2).unwrap_or(0).max(0) as u64,
                        applied: r.get::<_, i64>(3).unwrap_or(0).max(0) as u64,
                        tombstones: r.get::<_, i64>(4).unwrap_or(0).max(0) as u64,
                        duplicate: r.get::<_, i64>(5).unwrap_or(0).max(0) as u64,
                        stale: r.get::<_, i64>(6).unwrap_or(0).max(0) as u64,
                        quarantined: r.get::<_, i64>(7).unwrap_or(0).max(0) as u64,
                        excluded: r.get::<_, i64>(8).unwrap_or(0).max(0) as u64,
                        cursor: r.get::<_, i64>(9).unwrap_or(0).max(0) as u64,
                    },
                );
            }
        }

        let q = |sql: &str| -> Result<u64, MigrationError> {
            let v: i64 = c
                .query_row(sql, [], |r| r.get(0))
                .map_err(|e| MigrationError::Unavailable(e.to_string()))?;
            Ok(v.max(0) as u64)
        };
        let active_memories = q("select count(*) from memory_sources where state='active'")?;
        let deleted_memories = q("select count(*) from memory_sources where state='deleted'")?;
        let commitments = q("select count(*) from world_commitments where state='made'")?;
        let intentions = q("select count(*) from world_goals where state='active'")?;
        let held_pending = q(
            "select count(*) from migration_held_actions where held=1 and held_state='held_pending'",
        )?;
        let held_unknown = q(
            "select count(*) from migration_held_actions where held=1 and held_state='held_unknown'",
        )?;
        let divination_records = q("select count(*) from divination_records")?;
        let divination_pending = q("select count(*) from divination_pending")?;
        let divination_counters = q("select count(*) from divination_counters")?;
        let graph_nodes = q("select count(*) from memory_graph_nodes")?;
        let graph_relations = q("select count(*) from memory_relation_meta where status='active'")?;
        let access_entries = q("select count(*) from group_allowlist")?
            + q("select count(*) from private_allowlist")?
            + q("select count(*) from feature_gates")?
            + q("select count(*) from owner_actors")?;
        let social_observations = q("select count(*) from social_observations")?;
        let life_diaries = q("select count(*) from life_diaries")?;
        let world_goals = q("select count(*) from world_goals")?;
        let qzone_posts = q("select count(*) from qzone_posts_audit")?;
        let visual_assets = q("select count(*) from visual_reference_assets")?;
        let unresolved_quarantined =
            q("select count(*) from migration_ledger where outcome='quarantined'")?;

        let mut issues = Vec::new();
        if let Some(exp_md) = &expected.manifest_digest
            && exp_md != &manifest_digest
        {
            issues.push(format!(
                "manifest_digest mismatch: expected {exp_md}, got {manifest_digest}"
            ));
        }
        for (ds_key, exp_cur) in &expected.expected_datasets {
            match counts_by_dataset.get(ds_key) {
                Some(pc) if pc.cursor >= *exp_cur => {}
                Some(pc) => issues.push(format!(
                    "dataset {ds_key} cursor {} < expected {exp_cur}",
                    pc.cursor
                )),
                None => issues.push(format!("missing expected dataset {ds_key}")),
            }
        }
        if let Some(exp) = expected.expected_active_memories
            && active_memories != exp
        {
            issues.push(format!(
                "active_memories mismatch: expected {exp}, got {active_memories}"
            ));
        }
        if let Some(exp) = expected.expected_deleted_memories
            && deleted_memories != exp
        {
            issues.push(format!(
                "deleted_memories mismatch: expected {exp}, got {deleted_memories}"
            ));
        }
        if let Some(exp) = expected.expected_commitments
            && commitments != exp
        {
            issues.push(format!(
                "commitments mismatch: expected {exp}, got {commitments}"
            ));
        }
        if let Some(exp) = expected.expected_intentions
            && intentions != exp
        {
            issues.push(format!(
                "intentions mismatch: expected {exp}, got {intentions}"
            ));
        }
        if let Some(exp) = expected.expected_held_pending
            && held_pending != exp
        {
            issues.push(format!(
                "held_pending mismatch: expected {exp}, got {held_pending}"
            ));
        }
        if let Some(exp) = expected.expected_held_unknown
            && held_unknown != exp
        {
            issues.push(format!(
                "held_unknown mismatch: expected {exp}, got {held_unknown}"
            ));
        }
        if let Some(exp) = expected.expected_divination_records
            && divination_records != exp
        {
            issues.push(format!(
                "divination_records mismatch: expected {exp}, got {divination_records}"
            ));
        }
        if let Some(exp) = expected.expected_divination_pending
            && divination_pending != exp
        {
            issues.push(format!(
                "divination_pending mismatch: expected {exp}, got {divination_pending}"
            ));
        }
        if let Some(exp) = expected.expected_graph_nodes
            && graph_nodes != exp
        {
            issues.push(format!(
                "graph_nodes mismatch: expected {exp}, got {graph_nodes}"
            ));
        }
        if let Some(exp) = expected.expected_graph_relations
            && graph_relations != exp
        {
            issues.push(format!(
                "graph_relations mismatch: expected {exp}, got {graph_relations}"
            ));
        }
        if let Some(exp) = expected.expected_access_entries
            && access_entries != exp
        {
            issues.push(format!(
                "access_entries mismatch: expected {exp}, got {access_entries}"
            ));
        }
        if let Some(exp) = expected.expected_social_observations
            && social_observations != exp
        {
            issues.push(format!(
                "social_observations mismatch: expected {exp}, got {social_observations}"
            ));
        }
        if let Some(exp) = expected.expected_life_diaries
            && life_diaries != exp
        {
            issues.push(format!(
                "life_diaries mismatch: expected {exp}, got {life_diaries}"
            ));
        }
        if let Some(exp) = expected.expected_world_goals
            && world_goals != exp
        {
            issues.push(format!(
                "world_goals mismatch: expected {exp}, got {world_goals}"
            ));
        }
        if let Some(exp) = expected.expected_qzone_posts
            && qzone_posts != exp
        {
            issues.push(format!(
                "qzone_posts mismatch: expected {exp}, got {qzone_posts}"
            ));
        }
        if let Some(exp) = expected.expected_visual_assets
            && visual_assets != exp
        {
            issues.push(format!(
                "visual_assets mismatch: expected {exp}, got {visual_assets}"
            ));
        }
        if !expected.allow_quarantined && unresolved_quarantined > 0 {
            issues.push(format!(
                "unresolved quarantined rows: {unresolved_quarantined}"
            ));
        }

        if !issues.is_empty() {
            return Err(MigrationError::Incomplete(issues.join("; ")));
        }

        Ok(Reconciliation {
            manifest_digest,
            state,
            journal_seq,
            journal_digest,
            counts_by_dataset,
            active_memories,
            deleted_memories,
            commitments,
            intentions,
            held_pending,
            held_unknown,
            divination_records,
            divination_pending,
            divination_counters,
            graph_nodes,
            graph_relations,
            access_entries,
            social_observations,
            life_diaries,
            world_goals,
            qzone_posts,
            visual_assets,
            unresolved_quarantined,
            issues,
        })
    }
}

/// P6-06 native business commands (owner feature switches, divination continuation, and local
/// `/搜索 开|关|状态`), reachable identically via both `chat` HTTP and `serve` WS.
/// Note: `/搜索 <query>` returns `false` here so it flows out-of-transaction into `cognition.rs`
/// (`ToolRegistry::execute`) without ever performing network I/O inside a SQLite write lock.
pub(super) fn is_business_command(text: &str) -> bool {
    let t = text.trim();
    if t.starts_with("/聊天") || t.starts_with("/权限") || t.starts_with("/占筮") {
        return true;
    }
    if let Some(rest) = t.strip_prefix("/群管") {
        let arg = rest.trim();
        return arg.is_empty() || matches!(arg, "开" | "关" | "状态");
    }
    if let Some(rest) = t.strip_prefix("/搜索") {
        let arg = rest.trim();
        return arg.is_empty() || matches!(arg, "开" | "关" | "状态");
    }
    if let Some(rest) = t.strip_prefix("/占卜")
        && rest.starts_with(char::is_whitespace)
    {
        let arg = rest.trim();
        return matches!(arg, "开" | "关" | "状态");
    }
    if let Some(rest) = t.strip_prefix("/算命")
        && (rest.is_empty() || rest.starts_with(char::is_whitespace))
    {
        let arg = rest.trim();
        return arg.is_empty() || matches!(arg, "开" | "关" | "状态");
    }
    if let Some(rest) = t.strip_prefix("/开启").or_else(|| t.strip_prefix("/关闭"))
        && (rest.is_empty() || rest.starts_with(char::is_whitespace))
    {
        return true;
    }
    if let Some(rest) = t.strip_prefix("/life").or_else(|| t.strip_prefix("/生活"))
        && (rest.is_empty() || rest.starts_with(char::is_whitespace))
    {
        return true;
    }
    if let Some(rest) = t.strip_prefix("/reset").or_else(|| t.strip_prefix("/重置"))
        && (rest.is_empty() || rest.starts_with(char::is_whitespace))
    {
        return true;
    }
    false
}

pub(super) fn is_owner_actor_for_instance(
    tx: &Transaction,
    actor: &str,
    instance: &str,
) -> Result<bool, Error> {
    if !instance.starts_with("onebot:") && actor == "a" {
        return Ok(true);
    }
    db(tx.query_row(
        "select exists(select 1 from owner_actors where actor=?1)",
        [actor],
        |r| r.get(0),
    ))
}

fn validate_positive_qq_id(raw: &str) -> Option<String> {
    if raw.is_empty() || raw.starts_with('0') || !raw.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    raw.parse::<u64>()
        .ok()
        .filter(|&v| v > 0)
        .map(|v| v.to_string())
}

pub(super) struct BizCommandOutcome {
    pub reply: Option<String>,
    pub access_changed: bool,
    pub refresh_group_id: Option<String>,
}

pub(super) fn feature_enabled(tx: &Transaction, scope: &str, feature: &str) -> Result<bool, Error> {
    let local: Option<i64> = db(tx
        .query_row(
            "select enabled from feature_gates where scope=?1 and feature=?2",
            params![scope, feature],
            |r| r.get(0),
        )
        .optional())?;
    if let Some(v) = local {
        return Ok(v != 0);
    }
    let global: Option<i64> = db(tx
        .query_row(
            "select enabled from feature_gates where scope='*' and feature=?1",
            [feature],
            |r| r.get(0),
        )
        .optional())?;
    Ok(global.unwrap_or(1) != 0)
}

fn utc_day_string(now_ms: i64, tz_offset_ms: i64) -> String {
    let local_secs = (now_ms + tz_offset_ms).div_euclid(1000);
    let days = local_secs.div_euclid(86_400);
    // Howard Hinnant's civil_from_days (UTC days since 1970-01-01 -> YYYY-MM-DD).
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let yr = if m <= 2 { y + 1 } else { y };
    format!("{yr:04}-{m:02}-{d:02}")
}

pub(super) fn handle_business_command(
    tx: &Transaction,
    v: &silian_kernel::TurnView,
    now: i64,
) -> Result<BizCommandOutcome, Error> {
    let none = BizCommandOutcome {
        reply: None,
        access_changed: false,
        refresh_group_id: None,
    };
    let Some(raw) = v.presented.first() else {
        return Ok(none);
    };
    let t = raw.trim();
    if !is_business_command(t) {
        return Ok(none);
    }
    let (actor, instance): (String, String) = db(tx.query_row(
        "select actor, instance from inbox where input_id=?1",
        [&v.input],
        |r| Ok((r.get(0)?, r.get(1)?)),
    ))?;
    let is_onebot = instance.starts_with("onebot:");
    let is_owner = is_owner_actor_for_instance(tx, &actor, &instance)?;
    let (ck, route_inst, route_self_id, peer_kind_opt, peer_id_opt) =
        super::onebot::lookup_conversation_route(tx, &v.audience)?;

    // `/权限 ...` owner-only private management commands (non-owner or group -> silent!).
    if let Some(rest) = t.strip_prefix("/权限") {
        if !is_owner || v.kind != "private" || ck != "onebot" {
            return Ok(none);
        }
        let tokens: Vec<&str> = rest.split_whitespace().collect();
        match tokens.as_slice() {
            ["私聊", "允许", feat, uid_raw] => {
                if !matches!(
                    *feat,
                    "chat"
                        | "search"
                        | "divination"
                        | "proactive"
                        | "qqadmin"
                        | "qzone"
                        | "channel_admin"
                        | "social_feed"
                ) && silian_protocol::validate_feature_name(feat).is_err()
                {
                    return Ok(BizCommandOutcome {
                        reply: Some(
                            "不支持的功能名，请使用合法的小写功能标识（如 chat / search / proactive / channel_admin / social_feed）。"
                                .into(),
                        ),
                        access_changed: false,
                        refresh_group_id: None,
                    });
                }
                let Some(uid) = validate_positive_qq_id(uid_raw) else {
                    return Ok(BizCommandOutcome {
                        reply: Some("无效的 QQ 号。".into()),
                        access_changed: false,
                        refresh_group_id: None,
                    });
                };
                if uid == route_self_id {
                    return Ok(BizCommandOutcome {
                        reply: Some("不能添加机器人自身账号。".into()),
                        access_changed: false,
                        refresh_group_id: None,
                    });
                }
                let route = Route {
                    instance: route_inst.clone(),
                    self_id: route_self_id.clone(),
                };
                super::admin_store::upsert_private_allow_in_tx(
                    tx,
                    &route,
                    &super::admin_store::PrivateAllowWrite {
                        user_id: &uid,
                        feature: feat,
                        enabled: true,
                        note: "",
                        updated_by: &actor,
                    },
                    now,
                )?;
                return Ok(BizCommandOutcome {
                    reply: Some(format!("已允许私聊 {uid} 使用 {feat}。")),
                    access_changed: true,
                    refresh_group_id: None,
                });
            }
            ["私聊", "撤销", feat, uid_raw] => {
                let Some(uid) = validate_positive_qq_id(uid_raw) else {
                    return Ok(BizCommandOutcome {
                        reply: Some("无效的 QQ 号。".into()),
                        access_changed: false,
                        refresh_group_id: None,
                    });
                };
                let route = Route {
                    instance: route_inst.clone(),
                    self_id: route_self_id.clone(),
                };
                super::admin_store::remove_private_allow_in_tx(
                    tx, &route, &uid, feat, &actor, now,
                )?;
                return Ok(BizCommandOutcome {
                    reply: Some(format!("已撤销私聊 {uid} 的 {feat} 权限。")),
                    access_changed: true,
                    refresh_group_id: None,
                });
            }
            ["私聊", "列表"] | ["私聊", "列表", _] => {
                let feat_filter = tokens.get(2).copied();
                let mut stmt = db(tx.prepare(
                    "select user_id, feature from private_allowlist
                     where route_instance=?1 and self_id=?2 and enabled=1
                       and (?3 is null or feature=?3)
                     order by user_id, feature",
                ))?;
                let rows: Vec<String> = db(db(stmt.query_map(
                    params![route_inst, route_self_id, feat_filter],
                    |r| {
                        Ok(format!(
                            "{}({})",
                            r.get::<_, String>(0)?,
                            r.get::<_, String>(1)?
                        ))
                    },
                ))?
                .collect())?;
                let reply = if rows.is_empty() {
                    "当前无已授权私聊名单。".into()
                } else {
                    format!("已授权私聊：{}", rows.join("，"))
                };
                return Ok(BizCommandOutcome {
                    reply: Some(reply),
                    access_changed: false,
                    refresh_group_id: None,
                });
            }
            ["群", "允许", gid_raw] => {
                let Some(gid) = validate_positive_qq_id(gid_raw) else {
                    return Ok(BizCommandOutcome {
                        reply: Some("无效的群号。".into()),
                        access_changed: false,
                        refresh_group_id: None,
                    });
                };
                let route = Route {
                    instance: route_inst.clone(),
                    self_id: route_self_id.clone(),
                };
                super::admin_store::upsert_group_allow_in_tx(
                    tx, &route, &gid, true, false, true, 0, "", &actor, now,
                )?;
                return Ok(BizCommandOutcome {
                    reply: Some(format!("已允许群 {gid}，正在同步群成员。")),
                    access_changed: true,
                    refresh_group_id: Some(gid),
                });
            }
            ["群", "撤销", gid_raw] => {
                let Some(gid) = validate_positive_qq_id(gid_raw) else {
                    return Ok(BizCommandOutcome {
                        reply: Some("无效的群号。".into()),
                        access_changed: false,
                        refresh_group_id: None,
                    });
                };
                let route = Route {
                    instance: route_inst.clone(),
                    self_id: route_self_id.clone(),
                };
                super::admin_store::disable_group_allow_in_tx(tx, &route, &gid, &actor, now)?;
                return Ok(BizCommandOutcome {
                    reply: Some(format!("已撤销群 {gid} 授权。")),
                    access_changed: true,
                    refresh_group_id: None,
                });
            }
            ["群", "列表"] => {
                let mut stmt = db(tx.prepare(
                    "select group_id from group_allowlist
                     where route_instance=?1 and self_id=?2 and enabled=1
                     order by group_id",
                ))?;
                let rows: Vec<String> = db(db(
                    stmt.query_map(params![route_inst, route_self_id], |r| r.get(0))
                )?
                .collect())?;
                let reply = if rows.is_empty() {
                    "当前无已授权群聊。".into()
                } else {
                    format!("已授权群聊：{}", rows.join("，"))
                };
                return Ok(BizCommandOutcome {
                    reply: Some(reply),
                    access_changed: false,
                    refresh_group_id: None,
                });
            }
            _ => {
                return Ok(BizCommandOutcome {
                    reply: Some("用法：/权限 私聊 允许|撤销 <功能> <QQ号> | /权限 私聊 列表 | /权限 群 允许|撤销 <群号> | /权限 群 列表".into()),
                    access_changed: false,
                    refresh_group_id: None,
                });
            }
        }
    }

    // `/聊天 开|关|状态`
    if let Some(rest) = t.strip_prefix("/聊天") {
        let arg = rest.trim();
        if matches!(arg, "关" | "开" | "状态") {
            if !is_owner {
                // OneBot production alignment with access_guard: non-owner stays strictly silent!
                if is_onebot {
                    return Ok(none);
                }
                return Ok(BizCommandOutcome {
                    reply: Some("无权限执行此管理命令。".into()),
                    access_changed: false,
                    refresh_group_id: None,
                });
            }
            if arg == "状态" {
                let text = if v.kind == "group" {
                    let en: i64 = db(tx
                        .query_row(
                            "select enabled from group_policies where conversation=?1",
                            [&v.audience],
                            |r| r.get(0),
                        )
                        .optional())?
                    .unwrap_or(0);
                    format!(
                        "当前群聊天状态：{}。",
                        if en != 0 { "开启" } else { "关闭" }
                    )
                } else {
                    let en: i64 = db(tx
                        .query_row(
                            "select private_chat_enabled from access_policy where id=1",
                            [],
                            |r| r.get(0),
                        )
                        .optional())?
                    .unwrap_or(1);
                    format!(
                        "全局私聊白名单开关：{}。",
                        if en != 0 { "开启" } else { "关闭" }
                    )
                };
                return Ok(BizCommandOutcome {
                    reply: Some(text),
                    access_changed: false,
                    refresh_group_id: None,
                });
            }
            let en = i64::from(arg == "开");
            if v.kind == "group" {
                db(tx.execute(
                    "insert into feature_gates(scope,feature,enabled,updated_by,updated_at)
                     values(?1,'chat',?2,?3,?4)
                     on conflict(scope,feature) do update set enabled=excluded.enabled,updated_by=excluded.updated_by,updated_at=excluded.updated_at",
                    params![v.audience, en, actor, now],
                ))?;
                db(tx.execute(
                    "update group_policies set enabled=?1 where conversation=?2",
                    params![en, v.audience],
                ))?;
                if ck == "onebot"
                    && peer_kind_opt.as_deref() == Some("group")
                    && let Some(gid) = peer_id_opt.as_deref()
                {
                    db(tx.execute(
                        "update group_allowlist set enabled=?1, updated_at=?2, updated_by=?3
                         where route_instance=?4 and self_id=?5 and group_id=?6",
                        params![en, now, actor, route_inst, route_self_id, gid],
                    ))?;
                }
                return Ok(BizCommandOutcome {
                    reply: Some(format!(
                        "已将本群聊天设为{}。",
                        if en == 1 { "开启" } else { "关闭" }
                    )),
                    access_changed: true,
                    refresh_group_id: None,
                });
            } else {
                // Owner private chat toggles global private_chat_enabled.
                db(tx.execute(
                    "insert into access_policy(id,private_chat_enabled,auto_record_pending,updated_at,updated_by)
                     values(1,?1,1,?2,?3)
                     on conflict(id) do update set private_chat_enabled=excluded.private_chat_enabled,updated_at=excluded.updated_at,updated_by=excluded.updated_by",
                    params![en, now, actor],
                ))?;
                return Ok(BizCommandOutcome {
                    reply: Some(format!(
                        "已将全局私聊开关设为{}。",
                        if en == 1 { "开启" } else { "关闭" }
                    )),
                    access_changed: true,
                    refresh_group_id: None,
                });
            }
        }
    }

    // `/群管 开|关|状态` (Owner only, per-group fail-closed feature gate `qqadmin`)
    if let Some(rest) = t.strip_prefix("/群管") {
        let arg = rest.trim();
        if !is_owner {
            if is_onebot {
                return Ok(none);
            }
            return Ok(BizCommandOutcome {
                reply: Some("无权限执行此管理命令。".into()),
                access_changed: false,
                refresh_group_id: None,
            });
        }
        if v.kind != "group" {
            return Ok(BizCommandOutcome {
                reply: Some("请在目标群聊中使用 /群管 开|关|状态。".into()),
                access_changed: false,
                refresh_group_id: None,
            });
        }
        if arg.is_empty() || arg == "状态" {
            let en: i64 = db(tx
                .query_row(
                    "select coalesce((select enabled from feature_gates where scope=?1 and feature='qqadmin'), 0)",
                    [&v.audience],
                    |r| r.get(0),
                ))?;
            let role: String = db(tx
                .query_row(
                    "select role from group_member_roles where conversation=?1 and user_id=?2",
                    params![v.audience, route_self_id],
                    |r| r.get(0),
                )
                .optional())?
            .unwrap_or_else(|| "unknown".into());
            return Ok(BizCommandOutcome {
                reply: Some(format!(
                    "本群群管开关：{}（当前群内身份：{}）。",
                    if en != 0 { "开启" } else { "关闭" },
                    GroupRole::parse(&role).zh_label()
                )),
                access_changed: false,
                refresh_group_id: None,
            });
        }
        if arg == "开" || arg == "关" {
            let en = i64::from(arg == "开");
            db(tx.execute(
                "insert into feature_gates(scope,feature,enabled,updated_by,updated_at)
                 values(?1,'qqadmin',?2,?3,?4)
                 on conflict(scope,feature) do update set enabled=excluded.enabled,updated_by=excluded.updated_by,updated_at=excluded.updated_at",
                params![v.audience, en, actor, now],
            ))?;
            return Ok(BizCommandOutcome {
                reply: Some(format!(
                    "已将本群群管功能设为{}。",
                    if en == 1 { "开启" } else { "关闭" }
                )),
                access_changed: false,
                refresh_group_id: None,
            });
        }
    }

    // `/life` / `/生活` read-only world-life status summary (`CAP-01`).
    if let Some(rest) = t.strip_prefix("/life").or_else(|| t.strip_prefix("/生活"))
        && (rest.is_empty() || rest.starts_with(char::is_whitespace))
    {
        let summary = match super::world_life::format_life_status_command_in_tx(tx, now)? {
            Some(wl) => wl,
            None => super::world::life_status_reply(tx, &v.kind, now)?,
        };
        return Ok(BizCommandOutcome {
            reply: Some(summary),
            access_changed: false,
            refresh_group_id: None,
        });
    }

    // `/reset` / `/重置` Owner-only conversation hot-history reset (`CAP-01`).
    // Inserts an anchored `user_reset` checkpoint without touching long-term memories or relations.
    if let Some(rest) = t.strip_prefix("/reset").or_else(|| t.strip_prefix("/重置"))
        && (rest.is_empty() || rest.starts_with(char::is_whitespace))
    {
        if !is_owner {
            if is_onebot {
                return Ok(none);
            }
            return Ok(BizCommandOutcome {
                reply: Some("无权限执行此管理命令。".into()),
                access_changed: false,
                refresh_group_id: None,
            });
        }
        let latest: Option<(i64, String)> = db(tx
            .query_row(
                "select seq, message_id from events where conversation=?1 order by seq desc limit 1",
                [&v.audience],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional())?;
        if let Some((anchor_seq, anchor_mid)) = latest {
            let cp_id = format!("reset-{}", uid());
            db(tx.execute(
                "insert into history_checkpoints(
                    source_instance,conversation,checkpoint_id,anchor_message_id,anchor_seq,status,reason,recorded_at
                 ) values(?1,?2,?3,?4,?5,'anchored','user_reset',?6)",
                params![instance, v.audience, cp_id, anchor_mid, anchor_seq, now],
            ))?;
            super::decision::append(
                tx,
                json!({
                    "conversation_reset": v.audience,
                    "checkpoint_id": cp_id,
                    "anchor_seq": anchor_seq,
                    "actor": actor,
                }),
            )?;
        }
        return Ok(BizCommandOutcome {
            reply: Some("已重置当前对话的热上下文（长期记忆与关系不受影响）。".into()),
            access_changed: false,
            refresh_group_id: None,
        });
    }

    // Generic owner feature toggles: `/开启 <feature>`, `/关闭 <feature>`
    if let Some((is_open, rest)) = t
        .strip_prefix("/开启")
        .map(|r| (true, r))
        .or_else(|| t.strip_prefix("/关闭").map(|r| (false, r)))
        && (rest.is_empty() || rest.starts_with(char::is_whitespace))
    {
        if !is_owner {
            if is_onebot {
                return Ok(none);
            }
            return Ok(BizCommandOutcome {
                reply: Some("无权限执行此管理命令。".into()),
                access_changed: false,
                refresh_group_id: None,
            });
        }
        let feat = rest.trim();
        if feat.is_empty() {
            return Ok(BizCommandOutcome {
                reply: Some("用法：/开启 <功能名> | /关闭 <功能名>（例如 /开启 hello）".into()),
                access_changed: false,
                refresh_group_id: None,
            });
        }
        if silian_protocol::validate_feature_name(feat).is_err() {
            return Ok(BizCommandOutcome {
                reply: Some(format!(
                    "无效的功能名：{feat}（须以小写字母开头，仅含小写字母/数字/_/-）。"
                )),
                access_changed: false,
                refresh_group_id: None,
            });
        }
        let en = i64::from(is_open);
        db(tx.execute(
            "insert into feature_gates(scope,feature,enabled,updated_by,updated_at)
             values(?1,?2,?3,?4,?5)
             on conflict(scope,feature) do update set enabled=excluded.enabled,updated_by=excluded.updated_by,updated_at=excluded.updated_at",
            params![v.audience, feat, en, actor, now],
        ))?;
        return Ok(BizCommandOutcome {
            reply: Some(format!(
                "已将本会话的 {feat} 设为{}。",
                if en == 1 { "开启" } else { "关闭" }
            )),
            access_changed: false,
            refresh_group_id: None,
        });
    }

    // `/占卜 开|关|状态` and `/算命 [开|关|状态]` (Owner only, per-conversation feature gate `divination`)
    let div_toggle_arg = t
        .strip_prefix("/占卜")
        .filter(|r| r.starts_with(char::is_whitespace))
        .map(str::trim)
        .filter(|a| matches!(*a, "开" | "关" | "状态"))
        .or_else(|| {
            t.strip_prefix("/算命")
                .filter(|r| r.is_empty() || r.starts_with(char::is_whitespace))
                .map(str::trim)
                .filter(|a| a.is_empty() || matches!(*a, "开" | "关" | "状态"))
        });
    if let Some(arg) = div_toggle_arg {
        if !is_owner {
            if is_onebot {
                return Ok(none);
            }
            return Ok(BizCommandOutcome {
                reply: Some("无权限执行此管理命令。".into()),
                access_changed: false,
                refresh_group_id: None,
            });
        }
        if arg.is_empty() || arg == "状态" {
            let en = feature_enabled(tx, &v.audience, "divination")?;
            return Ok(BizCommandOutcome {
                reply: Some(format!(
                    "本会话占卜(divination)功能开关：{}。用法：/占卜 开 | /占卜 关 | /占卜 状态",
                    if en { "开启" } else { "关闭" }
                )),
                access_changed: false,
                refresh_group_id: None,
            });
        }
        let en = i64::from(arg == "开");
        db(tx.execute(
            "insert into feature_gates(scope,feature,enabled,updated_by,updated_at)
             values(?1,'divination',?2,?3,?4)
             on conflict(scope,feature) do update set enabled=excluded.enabled,updated_by=excluded.updated_by,updated_at=excluded.updated_at",
            params![v.audience, en, actor, now],
        ))?;
        return Ok(BizCommandOutcome {
            reply: Some(format!(
                "已将本会话的 divination 设为{}。",
                if en == 1 { "开启" } else { "关闭" }
            )),
            access_changed: false,
            refresh_group_id: None,
        });
    }

    // Owner feature toggles: `/占筮 关|开`, `/搜索 关|开`
    for (prefix, feature) in [("/占筮", "divination"), ("/搜索", "search")] {
        if let Some(rest) = t.strip_prefix(prefix) {
            let arg = rest.trim();
            if arg == "关" || arg == "开" {
                if !is_owner {
                    if is_onebot {
                        return Ok(none);
                    }
                    return Ok(BizCommandOutcome {
                        reply: Some("无权限执行此管理命令。".into()),
                        access_changed: false,
                        refresh_group_id: None,
                    });
                }
                let en = i64::from(arg == "开");
                db(tx.execute(
                    "insert into feature_gates(scope,feature,enabled,updated_by,updated_at)
                     values(?1,?2,?3,?4,?5)
                     on conflict(scope,feature) do update set enabled=excluded.enabled,updated_by=excluded.updated_by,updated_at=excluded.updated_at",
                    params![v.audience, feature, en, actor, now],
                ))?;
                return Ok(BizCommandOutcome {
                    reply: Some(format!(
                        "已将本会话的 {feature} 设为{}。",
                        if en == 1 { "开启" } else { "关闭" }
                    )),
                    access_changed: false,
                    refresh_group_id: None,
                });
            }
        }
    }

    // Native divination continuation & status (`/占筮 ...`)
    if let Some(rest) = t.strip_prefix("/占筮") {
        if !feature_enabled(tx, &v.audience, "divination")? {
            return Ok(BizCommandOutcome {
                reply: Some("当前会话的占筮功能已关闭。".into()),
                access_changed: false,
                refresh_group_id: None,
            });
        }
        let arg = rest.trim();
        let tz_offset: i64 = db(tx
            .query_row("select tz_offset_ms from world_head where id=1", [], |r| {
                r.get(0)
            })
            .optional())?
        .unwrap_or(8 * 3600 * 1000);
        let day = utc_day_string(now, tz_offset);

        if arg.is_empty() || arg == "状态" {
            let rec_cnt: i64 = db(tx.query_row(
                "select count(*) from divination_records where conversation=?1",
                [&v.audience],
                |r| r.get(0),
            ))?;
            let pend: Option<String> = db(tx
                .query_row(
                    "select method from divination_pending where conversation=?1",
                    [&v.audience],
                    |r| r.get(0),
                )
                .optional())?;
            let day_cnt: i64 = db(tx
                .query_row(
                    "select count from divination_counters where conversation=?1 and day=?2",
                    params![v.audience, day],
                    |r| r.get(0),
                )
                .optional())?
            .unwrap_or(0);
            let pend_desc = pend.map_or_else(|| "无待续请求".into(), |m| format!("待续({m})"));
            return Ok(BizCommandOutcome {
                reply: Some(format!(
                    "占筮记录 {rec_cnt} 条，{pend_desc}，今日({day})计数 {day_cnt}。"
                )),
                access_changed: false,
                refresh_group_id: None,
            });
        }

        if arg.starts_with("继续") || arg.starts_with("起卦") {
            let pending: Option<(String, String)> = db(tx
                .query_row(
                    "select method,expires_at from divination_pending where conversation=?1",
                    [&v.audience],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional())?;
            if let Some((_, exp)) = pending
                && exp.as_str() < day.as_str()
            {
                db(tx.execute(
                    "delete from divination_pending where conversation=?1",
                    [&v.audience],
                ))?;
                return Ok(BizCommandOutcome {
                    reply: Some("原占筮待续请求已过期，且当前未配置占筮服务。".into()),
                    access_changed: false,
                    refresh_group_id: None,
                });
            }
            return Ok(BizCommandOutcome {
                reply: Some("占筮服务未配置：保留已有记录，未生成伪造卦象。".into()),
                access_changed: false,
                refresh_group_id: None,
            });
        }
    }

    if t.starts_with("/搜索") {
        let conv_enabled = feature_enabled(tx, &v.audience, "search")?;
        let (tool_cfg, _, _) = super::admin_store::load_tools_config_in_tx(tx)?;
        let hour_cutoff = now.saturating_sub(3_600_000);
        let hour_total: i64 = db(tx.query_row(
            "select count(*) from tool_audits
             where tool_name='web_search' and created_at>?1
               and status not in ('disabled','denied_feature','denied_sensitive','denied_memory_leak','invalid_args','rate_limited')",
            [hour_cutoff],
            |r| r.get(0),
        ))?;
        return Ok(BizCommandOutcome {
            reply: Some(format!(
                "搜索状态：本会话开关={}，全局 web_search={}，近1小时有效搜索次数={}/{}。用法：/搜索 <关键词> | /搜索 开 | /搜索 关 | /搜索 状态",
                if conv_enabled { "开启" } else { "关闭" },
                if tool_cfg.enabled && tool_cfg.web_search.enabled {
                    "已启用"
                } else {
                    "未启用"
                },
                hour_total,
                tool_cfg.web_search.global_hourly_limit
            )),
            access_changed: false,
            refresh_group_id: None,
        });
    }

    Ok(none)
}
