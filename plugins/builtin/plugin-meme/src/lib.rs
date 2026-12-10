//! Pure-Rust persona-neutral native plugin `plugin-meme` (Phase C benchmark).
//!
//! Features:
//! - Autonomous & command-driven meme saving from inbound conversation media (`host/media/recent`)
//!   or sandbox-verified local import roots (strict anti-LFI canonicalization check).
//! - Reuses `silian-memory` magic-byte sniffing, decompression-bomb-guarded decoding, 64-bit dHash
//!   perceptual deduplication, SHA-256 exact deduplication, and CJK bigram + ASCII FTS5 tokenization.
//! - Strict privacy domain isolation:
//!   - Private chat saves default to `private:<person_id>` and NEVER leak to groups or other DMs.
//!   - Group chat saves default to `group:<conversation>` and NEVER leak to other groups/DMs.
//!   - `public` scope requires Owner privilege (`is_owner == true`).
//! - Independent SQLite WAL (`memes.db`, 0700/0600) + `assets/<meme_id>.<ext>` (zero core schema changes).
//! - Legacy model marker scrubber (`strip_legacy_meme_markers`) handling `<TAG:meme:...>`,
//!   `&&meme:...&&`, and `&meme:...&` without touching normal `A&B` text.
//!
//! Hard invariant: 100% persona-neutral and account-neutral.

use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use silian_memory::{
    build_fts_match_query, compute_image_dhash, dhash_from_hex, dhash_hamming_distance,
    dhash_to_hex, sha256_hex, tokenize_for_fts,
};
use silian_plugin_api::{
    NativePlugin, PluginCommandRequest, PluginCommandResponse, PluginCommandSpec,
    PluginContextHookRequest, PluginContextHookResponse, PluginError, PluginHealth, PluginHost,
    PluginManifest, PluginToolCallRequest, PluginToolCallResponse, PluginToolFact,
};
use silian_protocol::{OutboundSegment, SideEffectClass, ToolSpec};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
    sync::{Mutex, RwLock},
};
use uuid::Uuid;

pub const PLUGIN_ID: &str = "plugin-meme";
const DEFAULT_DHASH_MAX_DISTANCE: u32 = 6;
const DEFAULT_MAX_IMAGE_BYTES: usize = 5 * 1024 * 1024;
const HARD_MAX_IMAGE_BYTES: usize = 10 * 1024 * 1024;
const DEFAULT_SEND_COOLDOWN_MS: i64 = 30_000;
const DEFAULT_MAX_MEMES_PER_SCOPE: usize = 500;

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(default)]
pub struct MemePluginSettings {
    pub data_dir: Option<String>,
    pub dhash_max_distance: u32,
    pub max_image_bytes: usize,
    pub send_cooldown_ms: i64,
    pub max_memes_per_scope: usize,
    pub allowed_import_roots: Vec<String>,
}

impl Default for MemePluginSettings {
    fn default() -> Self {
        Self {
            data_dir: None,
            dhash_max_distance: DEFAULT_DHASH_MAX_DISTANCE,
            max_image_bytes: DEFAULT_MAX_IMAGE_BYTES,
            send_cooldown_ms: DEFAULT_SEND_COOLDOWN_MS,
            max_memes_per_scope: DEFAULT_MAX_MEMES_PER_SCOPE,
            allowed_import_roots: Vec::new(),
        }
    }
}

impl MemePluginSettings {
    fn sanitized(mut self) -> Self {
        self.dhash_max_distance = self.dhash_max_distance.min(16);
        self.max_image_bytes = self.max_image_bytes.clamp(1024, HARD_MAX_IMAGE_BYTES);
        self.send_cooldown_ms = self.send_cooldown_ms.clamp(0, 86_400_000);
        self.max_memes_per_scope = self.max_memes_per_scope.clamp(10, 5_000);
        self
    }
}

#[derive(Clone, Debug, Serialize)]
struct MemeRow {
    meme_id: String,
    scope: String,
    scope_kind: String,
    sha256: String,
    dhash: Option<String>,
    mime: String,
    ext: String,
    file_path: String,
    width: Option<i64>,
    height: Option<i64>,
    byte_size: i64,
    caption: String,
    tags: Vec<String>,
    mood: String,
    ocr_text: String,
    use_count: i64,
    last_used_at: i64,
    created_at: i64,
}

struct MemeState {
    settings: MemePluginSettings,
    data_dir: PathBuf,
}

/// Pure-Rust native `plugin-meme` implementation.
pub struct MemePlugin {
    default_data_dir: PathBuf,
    host_allowed_local_roots: Vec<String>,
    state: RwLock<MemeState>,
    conn: Mutex<Option<Connection>>,
}

impl MemePlugin {
    pub fn new(default_data_dir: PathBuf, host_allowed_local_roots: Vec<String>) -> Self {
        let initial_dir = default_data_dir.clone();
        Self {
            default_data_dir,
            host_allowed_local_roots,
            state: RwLock::new(MemeState {
                settings: MemePluginSettings::default(),
                data_dir: initial_dir,
            }),
            conn: Mutex::new(None),
        }
    }

    fn effective_allowed_import_roots(&self, settings: &MemePluginSettings) -> Vec<PathBuf> {
        let mut out = Vec::new();
        for raw in self
            .host_allowed_local_roots
            .iter()
            .chain(settings.allowed_import_roots.iter())
        {
            if let Ok(canon) = fs::canonicalize(raw) {
                out.push(canon);
            }
        }
        out
    }

    fn open_db(data_dir: &Path) -> Result<Connection, PluginError> {
        ensure_private_dir(data_dir)?;
        let assets_dir = data_dir.join("assets");
        ensure_private_dir(&assets_dir)?;
        let db_path = data_dir.join("memes.db");
        let conn = Connection::open(&db_path)
            .map_err(|e| PluginError::Execution(format!("open memes.db failed: {e}")))?;
        conn.execute_batch(
            "PRAGMA journal_mode=WAL;
             PRAGMA synchronous=NORMAL;
             PRAGMA busy_timeout=3000;
             CREATE TABLE IF NOT EXISTS memes (
                 meme_id TEXT PRIMARY KEY,
                 scope TEXT NOT NULL,
                 scope_kind TEXT NOT NULL CHECK(scope_kind IN ('public','private','group')),
                 sha256 TEXT NOT NULL,
                 dhash TEXT,
                 mime TEXT NOT NULL,
                 ext TEXT NOT NULL,
                 file_path TEXT NOT NULL,
                 width INTEGER,
                 height INTEGER,
                 byte_size INTEGER NOT NULL,
                 caption TEXT NOT NULL DEFAULT '',
                 tags_json TEXT NOT NULL DEFAULT '[]',
                 mood TEXT NOT NULL DEFAULT '',
                 ocr_text TEXT NOT NULL DEFAULT '',
                 source_conversation TEXT,
                 source_media_id TEXT,
                 saved_by TEXT NOT NULL DEFAULT '',
                 use_count INTEGER NOT NULL DEFAULT 0,
                 last_used_at INTEGER NOT NULL DEFAULT 0,
                 created_at INTEGER NOT NULL,
                 deleted INTEGER NOT NULL DEFAULT 0 CHECK(deleted IN (0,1))
             );
             CREATE INDEX IF NOT EXISTS idx_memes_scope_active ON memes(scope, deleted, last_used_at DESC);
             CREATE INDEX IF NOT EXISTS idx_memes_scope_sha ON memes(scope, sha256, deleted);
             CREATE VIRTUAL TABLE IF NOT EXISTS memes_fts USING fts5(
                 meme_id UNINDEXED,
                 scope UNINDEXED,
                 tokens,
                 content='',
                 tokenize='unicode61'
             );",
        )
        .map_err(|e| PluginError::Execution(format!("init memes.db schema failed: {e}")))?;
        secure_file(&db_path);
        Ok(conn)
    }

    fn with_db<F, T>(&self, f: F) -> Result<T, PluginError>
    where
        F: FnOnce(&Connection, &MemePluginSettings, &Path) -> Result<T, PluginError>,
    {
        let (settings, data_dir) = {
            let st = self.state.read().unwrap_or_else(|e| e.into_inner());
            (st.settings.clone(), st.data_dir.clone())
        };
        let mut conn_guard = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let conn = match conn_guard.as_ref() {
            Some(c) => c,
            None => {
                let opened = Self::open_db(&data_dir)?;
                conn_guard.insert(opened)
            }
        };
        f(conn, &settings, &data_dir)
    }

    fn allowed_scopes(conversation: &str, audience_kind: &str, person_id: &str) -> Vec<String> {
        let mut scopes = Vec::with_capacity(2);
        if audience_kind == "private" {
            let key = if !person_id.trim().is_empty() {
                person_id.trim()
            } else {
                conversation.trim()
            };
            scopes.push(format!("private:{key}"));
        } else {
            scopes.push(format!("group:{}", conversation.trim()));
        }
        scopes.push("public".to_owned());
        scopes
    }

    fn default_write_scope(
        conversation: &str,
        audience_kind: &str,
        person_id: &str,
        visibility: &str,
        is_owner: bool,
    ) -> Result<(String, &'static str), PluginError> {
        match visibility.trim().to_ascii_lowercase().as_str() {
            "" | "scope" | "local" => {
                if audience_kind == "private" {
                    let key = if !person_id.trim().is_empty() {
                        person_id.trim()
                    } else {
                        conversation.trim()
                    };
                    Ok((format!("private:{key}"), "private"))
                } else {
                    Ok((format!("group:{}", conversation.trim()), "group"))
                }
            }
            "public" | "shared" => {
                if !is_owner {
                    return Err(PluginError::Forbidden(
                        "only owner can save memes into public scope".into(),
                    ));
                }
                Ok(("public".to_owned(), "public"))
            }
            other => Err(PluginError::InvalidArgs(format!(
                "invalid visibility '{other}'; expected 'scope' or 'public'"
            ))),
        }
    }

    fn resolve_verified_source_file(
        &self,
        settings: &MemePluginSettings,
        raw_path: &str,
    ) -> Result<PathBuf, PluginError> {
        let roots = self.effective_allowed_import_roots(settings);
        if roots.is_empty() {
            return Err(PluginError::Forbidden(
                "no allowed_local_roots or allowed_import_roots configured".into(),
            ));
        }
        let canon = fs::canonicalize(raw_path).map_err(|_| {
            PluginError::Forbidden("source image path does not exist or cannot resolve".into())
        })?;
        if !roots.iter().any(|r| canon.starts_with(r)) {
            return Err(PluginError::Forbidden(
                "source image path escapes allowed import roots".into(),
            ));
        }
        let meta = fs::metadata(&canon)
            .map_err(|_| PluginError::Forbidden("cannot stat source image".into()))?;
        if !meta.is_file() {
            return Err(PluginError::Forbidden(
                "source image is not a regular file".into(),
            ));
        }
        if meta.len() as usize > settings.max_image_bytes {
            return Err(PluginError::InvalidArgs(format!(
                "source image exceeds max_image_bytes ({})",
                settings.max_image_bytes
            )));
        }
        Ok(canon)
    }

    #[allow(clippy::too_many_arguments)]
    fn save_meme_impl(
        &self,
        host: &dyn PluginHost,
        conversation: &str,
        audience_kind: &str,
        actor: &str,
        person_id: &str,
        is_owner: bool,
        now_ms: i64,
        media_id_arg: Option<&str>,
        source_path_arg: Option<&str>,
        caption_arg: Option<&str>,
        tags_arg: Vec<String>,
        mood_arg: Option<&str>,
        visibility_arg: &str,
    ) -> Result<(MemeRow, bool), PluginError> {
        let (scope, scope_kind) = Self::default_write_scope(
            conversation,
            audience_kind,
            person_id,
            visibility_arg,
            is_owner,
        )?;
        let settings = self
            .state
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .settings
            .clone();

        // 1. Resolve image path + optional Vision metadata outside DB lock.
        let mut source_media_id: Option<String> = None;
        let mut inherited_caption = String::new();
        let mut inherited_tags: Vec<String> = Vec::new();
        let mut inherited_mood = String::new();
        let mut inherited_ocr = String::new();

        let src_path = if let Some(sp) = source_path_arg.map(str::trim).filter(|s| !s.is_empty()) {
            self.resolve_verified_source_file(&settings, sp)?
        } else {
            let recent = host.recent_conversation_media(PLUGIN_ID, conversation, 8, now_ms)?;
            let target = if let Some(mid) = media_id_arg.map(str::trim).filter(|s| !s.is_empty()) {
                recent.into_iter().find(|m| m.media_id == mid)
            } else {
                recent.into_iter().find(|m| {
                    m.local_path
                        .as_deref()
                        .is_some_and(|p| !p.trim().is_empty())
                })
            };
            let Some(item) = target else {
                return Err(PluginError::InvalidArgs(
                    "no recent inbound image found in current conversation".into(),
                ));
            };
            let Some(lp) = item.local_path.as_deref().filter(|s| !s.trim().is_empty()) else {
                return Err(PluginError::InvalidArgs(
                    "recent inbound media has no staged local_path".into(),
                ));
            };
            let verified = self.resolve_verified_source_file(&settings, lp)?;
            source_media_id = Some(item.media_id);
            inherited_caption = item.caption.unwrap_or_default();
            inherited_tags = item.tags;
            inherited_mood = item.mood.unwrap_or_default();
            inherited_ocr = item.ocr_text.unwrap_or_default();
            verified
        };
        let bytes = fs::read(&src_path)
            .map_err(|e| PluginError::Execution(format!("read source image failed: {e}")))?;
        if bytes.len() > settings.max_image_bytes {
            return Err(PluginError::InvalidArgs(format!(
                "image exceeds max_image_bytes ({})",
                settings.max_image_bytes
            )));
        }
        let fp = compute_image_dhash(&bytes)
            .map_err(|e| PluginError::InvalidArgs(format!("invalid image: {e}")))?;
        let sha = sha256_hex(&bytes);
        let dhash_hex = dhash_to_hex(fp.dhash);

        let caption = caption_arg
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .unwrap_or(inherited_caption);
        let mood = mood_arg
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .unwrap_or(inherited_mood);
        let mut merged_tags: BTreeSet<String> = inherited_tags
            .into_iter()
            .chain(tags_arg)
            .map(|t| t.trim().to_owned())
            .filter(|t| !t.is_empty())
            .take(16)
            .collect();
        if !mood.is_empty() {
            merged_tags.insert(mood.clone());
        }
        let tags: Vec<String> = merged_tags.into_iter().collect();

        // 2. Deduplicate (exact SHA-256 + perceptual dHash within SAME scope) and persist.
        self.with_db(|conn, cfg, data_dir| {
            // Exact sha256 check in same scope.
            let exact: Option<MemeRow> = conn
                .query_row(
                    "SELECT meme_id,scope,scope_kind,sha256,dhash,mime,ext,file_path,width,height,
                            byte_size,caption,tags_json,mood,ocr_text,use_count,last_used_at,created_at
                     FROM memes
                     WHERE scope=?1 AND sha256=?2 AND deleted=0
                     LIMIT 1",
                    params![scope, sha],
                    parse_meme_row,
                )
                .optional()
                .map_err(db_err)?;
            if let Some(existing) = exact {
                let updated = merge_existing_metadata(conn, existing, &caption, &tags, &mood)?;
                return Ok((updated, true));
            }

            // Perceptual dHash check within SAME scope (strictly no cross-scope dedup leak).
            let mut stmt = conn
                .prepare(
                    "SELECT meme_id,scope,scope_kind,sha256,dhash,mime,ext,file_path,width,height,
                            byte_size,caption,tags_json,mood,ocr_text,use_count,last_used_at,created_at
                     FROM memes
                     WHERE scope=?1 AND deleted=0 AND dhash IS NOT NULL
                     ORDER BY created_at DESC
                     LIMIT 500",
                )
                .map_err(db_err)?;
            let candidates: Vec<MemeRow> = stmt
                .query_map(params![scope], parse_meme_row)
                .map_err(db_err)?
                .collect::<Result<Vec<_>, _>>()
                .map_err(db_err)?;
            drop(stmt);
            for cand in candidates {
                if let Some(ref dh_s) = cand.dhash
                    && let Some(dh_u) = dhash_from_hex(dh_s)
                    && dhash_hamming_distance(fp.dhash, dh_u) <= cfg.dhash_max_distance
                {
                    let updated = merge_existing_metadata(conn, cand, &caption, &tags, &mood)?;
                    return Ok((updated, true));
                }
            }

            // Capacity check per scope.
            let count: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM memes WHERE scope=?1 AND deleted=0",
                    params![scope],
                    |r| r.get(0),
                )
                .map_err(db_err)?;
            if count as usize >= cfg.max_memes_per_scope {
                return Err(PluginError::InvalidArgs(format!(
                    "scope meme capacity reached (max {})",
                    cfg.max_memes_per_scope
                )));
            }

            let meme_uuid = Uuid::new_v4().simple().to_string();
            let meme_id = format!("meme_{}", meme_uuid.get(..12).unwrap_or(&meme_uuid));
            let ext = fp.format.ext();
            let asset_path = data_dir.join("assets").join(format!("{meme_id}.{ext}"));
            fs::write(&asset_path, &bytes)
                .map_err(|e| PluginError::Execution(format!("write meme asset failed: {e}")))?;
            secure_file(&asset_path);
            let file_path_str = asset_path.to_string_lossy().into_owned();
            let tags_json = serde_json::to_string(&tags).unwrap_or_else(|_| "[]".into());

            conn.execute(
                "INSERT INTO memes(
                    meme_id,scope,scope_kind,sha256,dhash,mime,ext,file_path,width,height,
                    byte_size,caption,tags_json,mood,ocr_text,source_conversation,source_media_id,
                    saved_by,use_count,last_used_at,created_at,deleted
                 ) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,0,0,?19,0)",
                params![
                    meme_id,
                    scope,
                    scope_kind,
                    sha,
                    dhash_hex,
                    fp.format.mime(),
                    ext,
                    file_path_str,
                    i64::from(fp.width),
                    i64::from(fp.height),
                    bytes.len() as i64,
                    caption,
                    tags_json,
                    mood,
                    inherited_ocr,
                    conversation,
                    source_media_id,
                    actor,
                    now_ms,
                ],
            )
            .map_err(db_err)?;

            sync_fts_row(conn, &meme_id, &scope, &caption, &tags, &mood, &inherited_ocr)?;

            let row = MemeRow {
                meme_id,
                scope,
                scope_kind: scope_kind.to_owned(),
                sha256: sha,
                dhash: Some(dhash_hex),
                mime: fp.format.mime().to_owned(),
                ext: ext.to_owned(),
                file_path: file_path_str,
                width: Some(i64::from(fp.width)),
                height: Some(i64::from(fp.height)),
                byte_size: bytes.len() as i64,
                caption,
                tags,
                mood,
                ocr_text: inherited_ocr,
                use_count: 0,
                last_used_at: 0,
                created_at: now_ms,
            };
            Ok((row, false))
        })
    }

    fn search_memes_impl(
        &self,
        scope: (&str, &str, &str),
        query: Option<&str>,
        mood: Option<&str>,
        tag: Option<&str>,
        limit: usize,
        now_ms: i64,
    ) -> Result<Vec<(MemeRow, f64)>, PluginError> {
        let (conversation, audience_kind, person_id) = scope;
        let scopes = Self::allowed_scopes(conversation, audience_kind, person_id);
        let lim = limit.clamp(1, 20);
        let q_text = query.unwrap_or("").trim();
        let mood_f = mood.unwrap_or("").trim().to_lowercase();
        let tag_f = tag.unwrap_or("").trim().to_lowercase();

        self.with_db(|conn, cfg, _| {
            let mut fts_scores: BTreeMap<String, f64> = BTreeMap::new();
            let combined_query = [q_text, mood_f.as_str(), tag_f.as_str()]
                .into_iter()
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>()
                .join(" ");
            if let Some(match_expr) = build_fts_match_query(&combined_query) {
                let mut stmt = conn
                    .prepare(
                        "SELECT meme_id, bm25(memes_fts)
                         FROM memes_fts
                         WHERE memes_fts MATCH ?1 AND scope IN (?2, ?3)
                         ORDER BY bm25(memes_fts) ASC
                         LIMIT 60",
                    )
                    .map_err(db_err)?;
                let s0 = scopes.first().map(String::as_str).unwrap_or("public");
                let s1 = scopes.get(1).map(String::as_str).unwrap_or(s0);
                let rows = stmt
                    .query_map(params![match_expr, s0, s1], |r| {
                        Ok((r.get::<_, String>(0)?, r.get::<_, f64>(1)?))
                    })
                    .map_err(db_err)?;
                for r in rows {
                    let (id, bm25) = r.map_err(db_err)?;
                    // SQLite bm25() is negative for better matches; invert to positive bonus.
                    fts_scores.insert(id, (-bm25).max(0.1) + 2.0);
                }
            }

            let s0 = scopes.first().map(String::as_str).unwrap_or("public");
            let s1 = scopes.get(1).map(String::as_str).unwrap_or(s0);
            let mut stmt = conn
                .prepare(
                    "SELECT meme_id,scope,scope_kind,sha256,dhash,mime,ext,file_path,width,height,
                            byte_size,caption,tags_json,mood,ocr_text,use_count,last_used_at,created_at
                     FROM memes
                     WHERE deleted=0 AND scope IN (?1, ?2)
                     ORDER BY created_at DESC
                     LIMIT 300",
                )
                .map_err(db_err)?;
            let all_rows: Vec<MemeRow> = stmt
                .query_map(params![s0, s1], parse_meme_row)
                .map_err(db_err)?
                .collect::<Result<Vec<_>, _>>()
                .map_err(db_err)?;

            let q_low = q_text.to_lowercase();
            let mut scored = Vec::new();
            for row in all_rows {
                let mut score = fts_scores.get(&row.meme_id).copied().unwrap_or(0.0);
                let cap_low = row.caption.to_lowercase();
                let mood_low = row.mood.to_lowercase();
                let ocr_low = row.ocr_text.to_lowercase();
                let tags_low: Vec<String> = row.tags.iter().map(|t| t.to_lowercase()).collect();

                if !mood_f.is_empty() {
                    if mood_low == mood_f || tags_low.iter().any(|t| t == &mood_f) {
                        score += 4.0;
                    } else if mood_low.contains(&mood_f) || cap_low.contains(&mood_f) {
                        score += 2.0;
                    }
                }
                if !tag_f.is_empty() {
                    if tags_low.iter().any(|t| t == &tag_f) {
                        score += 4.0;
                    } else if tags_low.iter().any(|t| t.contains(&tag_f)) {
                        score += 2.0;
                    }
                }
                if !q_low.is_empty() {
                    if cap_low.contains(&q_low) || ocr_low.contains(&q_low) {
                        score += 3.0;
                    }
                    if tags_low.iter().any(|t| t.contains(&q_low)) {
                        score += 3.0;
                    }
                    if mood_low.contains(&q_low) {
                        score += 2.5;
                    }
                }

                // If user supplied filters, require positive match score.
                if (!q_low.is_empty() || !mood_f.is_empty() || !tag_f.is_empty()) && score <= 0.0 {
                    continue;
                }
                if q_low.is_empty() && mood_f.is_empty() && tag_f.is_empty() {
                    score = 1.0;
                }

                // Soft cooldown penalty for very recently sent meme.
                if row.last_used_at > 0 && now_ms.saturating_sub(row.last_used_at) < cfg.send_cooldown_ms {
                    score -= 1.5;
                }
                // Slight preference for scope-specific memes over generic public ones.
                if scopes.first().is_some_and(|s| row.scope == *s) {
                    score += 0.25;
                }
                scored.push((row, score));
            }
            scored.sort_by(|a, b| {
                b.1.partial_cmp(&a.1)
                    .unwrap_or(std::cmp::Ordering::Equal)
                    .then_with(|| b.0.created_at.cmp(&a.0.created_at))
            });
            scored.truncate(lim);
            Ok(scored)
        })
    }

    fn pick_and_mark_send(
        &self,
        scope: (&str, &str, &str),
        meme_id: Option<&str>,
        query: Option<&str>,
        mood: Option<&str>,
        now_ms: i64,
    ) -> Result<MemeRow, PluginError> {
        let (conversation, audience_kind, person_id) = scope;
        let scopes = Self::allowed_scopes(conversation, audience_kind, person_id);
        let chosen = if let Some(mid) = meme_id.map(str::trim).filter(|s| !s.is_empty()) {
            let row = self.with_db(|conn, _, _| {
                conn.query_row(
                    "SELECT meme_id,scope,scope_kind,sha256,dhash,mime,ext,file_path,width,height,
                            byte_size,caption,tags_json,mood,ocr_text,use_count,last_used_at,created_at
                     FROM memes
                     WHERE meme_id=?1 AND deleted=0",
                    params![mid],
                    parse_meme_row,
                )
                .optional()
                .map_err(db_err)
            })?;
            let Some(row) = row else {
                return Err(PluginError::InvalidArgs(format!("meme not found: {mid}")));
            };
            if !scopes.iter().any(|s| s == &row.scope) {
                return Err(PluginError::Forbidden(
                    "meme belongs to a different privacy scope".into(),
                ));
            }
            row
        } else {
            let hits = self.search_memes_impl(
                (conversation, audience_kind, person_id),
                query,
                mood,
                None,
                5,
                now_ms,
            )?;
            let Some((best, _)) = hits.into_iter().next() else {
                return Err(PluginError::InvalidArgs(
                    "no matching meme found in allowed scope".into(),
                ));
            };
            best
        };

        self.with_db(|conn, cfg, _| {
            if chosen.last_used_at > 0
                && now_ms.saturating_sub(chosen.last_used_at) < cfg.send_cooldown_ms
            {
                return Err(PluginError::InvalidArgs(
                    "meme is on send cooldown; pick another or wait".into(),
                ));
            }
            conn.execute(
                "UPDATE memes SET use_count = use_count + 1, last_used_at = ?1 WHERE meme_id = ?2",
                params![now_ms, chosen.meme_id],
            )
            .map_err(db_err)?;
            Ok(())
        })?;
        Ok(chosen)
    }

    fn delete_meme_impl(
        &self,
        conversation: &str,
        audience_kind: &str,
        person_id: &str,
        is_owner: bool,
        meme_id: &str,
    ) -> Result<bool, PluginError> {
        let mid = meme_id.trim();
        if mid.is_empty() {
            return Err(PluginError::InvalidArgs("missing meme_id".into()));
        }
        let own_scope = if audience_kind == "private" {
            let key = if !person_id.trim().is_empty() {
                person_id.trim()
            } else {
                conversation.trim()
            };
            format!("private:{key}")
        } else {
            format!("group:{}", conversation.trim())
        };
        self.with_db(|conn, _, _| {
            let row: Option<(String, String)> = conn
                .query_row(
                    "SELECT scope, file_path FROM memes WHERE meme_id=?1 AND deleted=0",
                    params![mid],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()
                .map_err(db_err)?;
            let Some((scope, file_path)) = row else {
                return Ok(false);
            };
            if !is_owner && scope != own_scope {
                return Err(PluginError::Forbidden(
                    "cannot delete meme outside current scope".into(),
                ));
            }
            conn.execute("UPDATE memes SET deleted=1 WHERE meme_id=?1", params![mid])
                .map_err(db_err)?;
            let _ = conn.execute("DELETE FROM memes_fts WHERE meme_id=?1", params![mid]);
            let _ = fs::remove_file(&file_path);
            Ok(true)
        })
    }

    fn promote_public_impl(&self, is_owner: bool, meme_id: &str) -> Result<bool, PluginError> {
        if !is_owner {
            return Err(PluginError::Forbidden(
                "only owner can promote memes to public scope".into(),
            ));
        }
        let mid = meme_id.trim();
        if mid.is_empty() {
            return Err(PluginError::InvalidArgs("missing meme_id".into()));
        }
        self.with_db(|conn, _, _| {
            let row: Option<MemeRow> = conn
                .query_row(
                    "SELECT meme_id,scope,scope_kind,sha256,dhash,mime,ext,file_path,width,height,
                            byte_size,caption,tags_json,mood,ocr_text,use_count,last_used_at,created_at
                     FROM memes WHERE meme_id=?1 AND deleted=0",
                    params![mid],
                    parse_meme_row,
                )
                .optional()
                .map_err(db_err)?;
            let Some(row) = row else {
                return Ok(false);
            };
            conn.execute(
                "UPDATE memes SET scope='public', scope_kind='public' WHERE meme_id=?1",
                params![mid],
            )
            .map_err(db_err)?;
            sync_fts_row(
                conn,
                &row.meme_id,
                "public",
                &row.caption,
                &row.tags,
                &row.mood,
                &row.ocr_text,
            )?;
            Ok(true)
        })
    }
}

impl NativePlugin for MemePlugin {
    fn manifest(&self) -> PluginManifest {
        PluginManifest {
            id: PLUGIN_ID.into(),
            version: "0.1.0".into(),
            display_name: "表情包管理（Native）".into(),
            description: "纯 Rust 原生按需存图、dHash 去重、隐私域隔离与语义发表情包插件".into(),
            requires_feature: None,
        }
    }

    fn init(&self, settings_val: &Value) -> Result<(), PluginError> {
        let parsed: MemePluginSettings = if settings_val.is_null() {
            MemePluginSettings::default()
        } else {
            serde_json::from_value(settings_val.clone()).map_err(|e| {
                PluginError::InvalidArgs(format!("invalid plugin-meme settings: {e}"))
            })?
        }
        .sanitized();
        let data_dir = parsed
            .data_dir
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| self.default_data_dir.clone());
        let conn = Self::open_db(&data_dir)?;
        {
            let mut st = self.state.write().unwrap_or_else(|e| e.into_inner());
            st.settings = parsed;
            st.data_dir = data_dir;
        }
        let mut cg = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        *cg = Some(conn);
        Ok(())
    }

    fn shutdown(&self) -> Result<(), PluginError> {
        let mut cg = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        *cg = None;
        Ok(())
    }

    fn health(&self) -> PluginHealth {
        PluginHealth::healthy()
    }

    fn tools(&self) -> Vec<ToolSpec> {
        vec![
            ToolSpec {
                name: "meme_save".into(),
                description: "将当前会话最近的入站图片或表情包按需存入表情库（自动 dHash 去重并遵守私聊/群聊隐私域隔离）".into(),
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "media_id": { "type": "string", "description": "可选：指定当前会话的入站 media_id；省略时取最近一张图片" },
                        "source_path": { "type": "string", "description": "可选：沙箱允许目录内的图片路径" },
                        "caption": { "type": "string", "description": "表情画面或含义描述（缺省自动继承识图描述）" },
                        "tags": { "type": "array", "items": { "type": "string" }, "description": "语义标签列表" },
                        "mood": { "type": "string", "description": "情绪标签，如 开心/无语/委屈/摸鱼" },
                        "visibility": { "type": "string", "enum": ["scope", "public"], "description": "默认 scope（当前私聊或当前群）；仅 Owner 可设为 public" }
                    }
                }),
                side_effect: SideEffectClass::ExternalWrite,
                allow_private_input: true,
                requires_feature: None,
                mcp_server: Some(PLUGIN_ID.into()),
            },
            ToolSpec {
                name: "meme_search".into(),
                description: "按语义关键词、情绪或标签检索当前会话可见的表情包（严格遵循隐私域隔离）".into(),
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "query": { "type": "string", "description": "检索关键词" },
                        "mood": { "type": "string", "description": "情绪筛选" },
                        "tag": { "type": "string", "description": "标签筛选" },
                        "limit": { "type": "integer", "minimum": 1, "maximum": 10 }
                    }
                }),
                side_effect: SideEffectClass::ReadOnlyLocal,
                allow_private_input: true,
                requires_feature: None,
                mcp_server: Some(PLUGIN_ID.into()),
            },
            ToolSpec {
                name: "meme_send".into(),
                description: "向当前会话发送一张符合语义/情绪的表情包图片（经出站沙箱校验）".into(),
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "meme_id": { "type": "string", "description": "指定表情 ID" },
                        "query": { "type": "string", "description": "按语义检索并发送最匹配的一张" },
                        "mood": { "type": "string", "description": "按情绪检索" }
                    }
                }),
                side_effect: SideEffectClass::ExternalWrite,
                allow_private_input: true,
                requires_feature: None,
                mcp_server: Some(PLUGIN_ID.into()),
            },
            ToolSpec {
                name: "meme_delete".into(),
                description: "删除表情库中的指定表情包".into(),
                parameters: json!({
                    "type": "object",
                    "required": ["meme_id"],
                    "properties": {
                        "meme_id": { "type": "string" }
                    }
                }),
                side_effect: SideEffectClass::ExternalWrite,
                allow_private_input: false,
                requires_feature: None,
                mcp_server: Some(PLUGIN_ID.into()),
            },
        ]
    }

    fn call_tool(
        &self,
        host: &dyn PluginHost,
        req: &PluginToolCallRequest,
    ) -> Result<PluginToolCallResponse, PluginError> {
        let args = &req.arguments;
        match req.tool_name.as_str() {
            "meme_save" => {
                let media_id = args.get("media_id").and_then(Value::as_str);
                let source_path = args.get("source_path").and_then(Value::as_str);
                let caption = args.get("caption").and_then(Value::as_str);
                let mood = args.get("mood").and_then(Value::as_str);
                let visibility = args
                    .get("visibility")
                    .and_then(Value::as_str)
                    .unwrap_or("scope");
                let tags: Vec<String> = args
                    .get("tags")
                    .and_then(Value::as_array)
                    .map(|a| {
                        a.iter()
                            .filter_map(Value::as_str)
                            .map(str::to_owned)
                            .collect()
                    })
                    .unwrap_or_default();
                let (row, deduped) = self.save_meme_impl(
                    host,
                    &req.conversation,
                    &req.audience_kind,
                    &req.actor,
                    &req.person_id,
                    req.is_owner,
                    req.now_ms,
                    media_id,
                    source_path,
                    caption,
                    tags,
                    mood,
                    visibility,
                )?;
                let verb = if deduped {
                    "已存在相似表情（已去重）"
                } else {
                    "已存入表情库"
                };
                let text = format!(
                    "{verb}：id={}，scope={}，mood={}，tags=[{}]",
                    row.meme_id,
                    row.scope_kind,
                    if row.mood.is_empty() {
                        "无"
                    } else {
                        &row.mood
                    },
                    row.tags.join(",")
                );
                Ok(PluginToolCallResponse {
                    is_error: false,
                    text: text.clone(),
                    disclosable_facts: vec![PluginToolFact {
                        text,
                        url: None,
                        label: Some(PLUGIN_ID.into()),
                    }],
                    outbound_segments: Vec::new(),
                    result_hosts: Vec::new(),
                })
            }
            "meme_search" => {
                let query = args.get("query").and_then(Value::as_str);
                let mood = args.get("mood").and_then(Value::as_str);
                let tag = args.get("tag").and_then(Value::as_str);
                let limit = args.get("limit").and_then(Value::as_u64).unwrap_or(5) as usize;
                let hits = self.search_memes_impl(
                    (&req.conversation, &req.audience_kind, &req.person_id),
                    query,
                    mood,
                    tag,
                    limit,
                    req.now_ms,
                )?;
                if hits.is_empty() {
                    return Ok(PluginToolCallResponse {
                        is_error: false,
                        text: "当前可见表情库里没有匹配的表情包。".into(),
                        ..PluginToolCallResponse::default()
                    });
                }
                let lines: Vec<String> = hits
                    .iter()
                    .map(|(m, _)| {
                        format!(
                            "- {} [{}] mood={} tags=[{}] {}",
                            m.meme_id,
                            m.scope_kind,
                            if m.mood.is_empty() { "-" } else { &m.mood },
                            m.tags.join(","),
                            m.caption.chars().take(60).collect::<String>()
                        )
                    })
                    .collect();
                let text = format!("找到 {} 张匹配表情：\n{}", lines.len(), lines.join("\n"));
                Ok(PluginToolCallResponse {
                    is_error: false,
                    text: text.clone(),
                    disclosable_facts: vec![PluginToolFact {
                        text,
                        url: None,
                        label: Some(PLUGIN_ID.into()),
                    }],
                    outbound_segments: Vec::new(),
                    result_hosts: Vec::new(),
                })
            }
            "meme_send" => {
                let meme_id = args.get("meme_id").and_then(Value::as_str);
                let query = args.get("query").and_then(Value::as_str);
                let mood = args.get("mood").and_then(Value::as_str);
                let chosen = self.pick_and_mark_send(
                    (&req.conversation, &req.audience_kind, &req.person_id),
                    meme_id,
                    query,
                    mood,
                    req.now_ms,
                )?;
                let text = format!("已发送表情包 {}（{}）。", chosen.meme_id, chosen.caption);
                Ok(PluginToolCallResponse {
                    is_error: false,
                    text: text.clone(),
                    disclosable_facts: vec![PluginToolFact {
                        text,
                        url: None,
                        label: Some(PLUGIN_ID.into()),
                    }],
                    outbound_segments: vec![OutboundSegment::Image {
                        local_path: chosen.file_path,
                        mime: chosen.mime,
                        alt_text: if chosen.caption.is_empty() {
                            None
                        } else {
                            Some(chosen.caption.chars().take(40).collect())
                        },
                    }],
                    result_hosts: Vec::new(),
                })
            }
            "meme_delete" => {
                let meme_id = args
                    .get("meme_id")
                    .and_then(Value::as_str)
                    .ok_or_else(|| PluginError::InvalidArgs("missing meme_id".into()))?;
                let deleted = self.delete_meme_impl(
                    &req.conversation,
                    &req.audience_kind,
                    &req.person_id,
                    req.is_owner,
                    meme_id,
                )?;
                let text = if deleted {
                    format!("已删除表情包 {meme_id}。")
                } else {
                    format!("未找到表情包 {meme_id}。")
                };
                Ok(PluginToolCallResponse {
                    is_error: false,
                    text,
                    ..PluginToolCallResponse::default()
                })
            }
            other => Err(PluginError::NotSupported(format!(
                "unknown plugin-meme tool: {other}"
            ))),
        }
    }

    fn commands(&self) -> Vec<PluginCommandSpec> {
        vec![PluginCommandSpec {
            name: "/表情".into(),
            aliases: vec!["/meme".into()],
            description: "表情包管理：/表情 列表 | 搜 <词> | 存图 [标签...] | 发 <id|词> | 删 <id> | 公开 <id> | 状态".into(),
            owner_only: false,
            private_only: false,
            group_only: false,
            requires_feature: None,
        }]
    }

    fn handle_command(
        &self,
        host: &dyn PluginHost,
        req: &PluginCommandRequest,
    ) -> Result<PluginCommandResponse, PluginError> {
        let mut tokens = req.args.split_whitespace();
        let sub = tokens.next().unwrap_or("状态");
        let rest: Vec<&str> = tokens.collect();
        match sub {
            "状态" | "status" => {
                let scopes =
                    Self::allowed_scopes(&req.conversation, &req.audience_kind, &req.person_id);
                let (scope_cnt, pub_cnt) = self.with_db(|conn, _, _| {
                    let c0: i64 = conn
                        .query_row(
                            "SELECT COUNT(*) FROM memes WHERE scope=?1 AND deleted=0",
                            params![scopes.first().map(String::as_str).unwrap_or("public")],
                            |r| r.get(0),
                        )
                        .map_err(db_err)?;
                    let c1: i64 = conn
                        .query_row(
                            "SELECT COUNT(*) FROM memes WHERE scope='public' AND deleted=0",
                            [],
                            |r| r.get(0),
                        )
                        .map_err(db_err)?;
                    Ok((c0, c1))
                })?;
                Ok(PluginCommandResponse::text(format!(
                    "表情库状态：当前域 {scope_cnt} 张，公共域 {pub_cnt} 张。用法：/表情 列表 | 搜 <词> | 存图 [标签] | 发 <id|词> | 删 <id>"
                )))
            }
            "列表" | "list" => {
                let hits = self.search_memes_impl(
                    (&req.conversation, &req.audience_kind, &req.person_id),
                    None,
                    None,
                    None,
                    10,
                    req.now_ms,
                )?;
                if hits.is_empty() {
                    return Ok(PluginCommandResponse::text("当前会话可见的表情库为空。"));
                }
                let lines: Vec<String> = hits
                    .into_iter()
                    .map(|(m, _)| {
                        format!(
                            "{} [{}] {} ({})",
                            m.meme_id,
                            m.scope_kind,
                            m.tags.join("/"),
                            m.caption.chars().take(24).collect::<String>()
                        )
                    })
                    .collect();
                Ok(PluginCommandResponse::text(lines.join("\n")))
            }
            "搜" | "search" => {
                let q = rest.join(" ");
                let hits = self.search_memes_impl(
                    (&req.conversation, &req.audience_kind, &req.person_id),
                    Some(&q),
                    None,
                    None,
                    8,
                    req.now_ms,
                )?;
                if hits.is_empty() {
                    return Ok(PluginCommandResponse::text("未找到匹配的表情包。"));
                }
                let lines: Vec<String> = hits
                    .into_iter()
                    .map(|(m, _)| format!("{} [{}] {}", m.meme_id, m.mood, m.caption))
                    .collect();
                Ok(PluginCommandResponse::text(lines.join("\n")))
            }
            "存图" | "save" => {
                let tags: Vec<String> = rest.into_iter().map(str::to_owned).collect();
                let (row, deduped) = self.save_meme_impl(
                    host,
                    &req.conversation,
                    &req.audience_kind,
                    &req.actor,
                    &req.person_id,
                    req.is_owner,
                    req.now_ms,
                    None,
                    None,
                    None,
                    tags,
                    None,
                    "scope",
                )?;
                let msg = if deduped {
                    format!("图库已有相似表情，复用 {}。", row.meme_id)
                } else {
                    format!("已存图：{}（域：{}）。", row.meme_id, row.scope_kind)
                };
                Ok(PluginCommandResponse::text(msg))
            }
            "发" | "send" => {
                let target = rest.join(" ");
                let (mid, q) = if target.starts_with("meme_") {
                    (Some(target.as_str()), None)
                } else {
                    (None, Some(target.as_str()))
                };
                let chosen = self.pick_and_mark_send(
                    (&req.conversation, &req.audience_kind, &req.person_id),
                    mid,
                    q,
                    None,
                    req.now_ms,
                )?;
                Ok(PluginCommandResponse::segments(vec![
                    OutboundSegment::Image {
                        local_path: chosen.file_path,
                        mime: chosen.mime,
                        alt_text: None,
                    },
                ]))
            }
            "删" | "delete" => {
                let Some(mid) = rest.first() else {
                    return Ok(PluginCommandResponse::text("用法：/表情 删 <meme_id>"));
                };
                let ok = self.delete_meme_impl(
                    &req.conversation,
                    &req.audience_kind,
                    &req.person_id,
                    req.is_owner,
                    mid,
                )?;
                Ok(PluginCommandResponse::text(if ok {
                    format!("已删除表情 {mid}。")
                } else {
                    format!("未找到表情 {mid}。")
                }))
            }
            "公开" | "public" => {
                let Some(mid) = rest.first() else {
                    return Ok(PluginCommandResponse::text("用法：/表情 公开 <meme_id>"));
                };
                let ok = self.promote_public_impl(req.is_owner, mid)?;
                Ok(PluginCommandResponse::text(if ok {
                    format!("已将表情 {mid} 设为公共可见。")
                } else {
                    format!("未找到表情 {mid}。")
                }))
            }
            _ => Ok(PluginCommandResponse::text(
                "用法：/表情 列表 | 搜 <词> | 存图 [标签...] | 发 <id|词> | 删 <id> | 公开 <id> | 状态",
            )),
        }
    }

    fn collect_l4_context(
        &self,
        _host: &dyn PluginHost,
        req: &PluginContextHookRequest,
    ) -> Result<PluginContextHookResponse, PluginError> {
        let scopes = Self::allowed_scopes(&req.conversation, &req.audience_kind, &req.person_id);
        let snippet = self.with_db(|conn, _, _| {
            let s0 = scopes.first().map(String::as_str).unwrap_or("public");
            let s1 = scopes.get(1).map(String::as_str).unwrap_or(s0);
            let total: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM memes WHERE deleted=0 AND scope IN (?1, ?2)",
                    params![s0, s1],
                    |r| r.get(0),
                )
                .map_err(db_err)?;
            if total == 0 {
                return Ok(None);
            }
            let mut stmt = conn
                .prepare(
                    "SELECT mood, COUNT(*) as c FROM memes
                     WHERE deleted=0 AND scope IN (?1, ?2) AND mood <> ''
                     GROUP BY mood ORDER BY c DESC LIMIT 5",
                )
                .map_err(db_err)?;
            let moods: Vec<String> = stmt
                .query_map(params![s0, s1], |r| r.get::<_, String>(0))
                .map_err(db_err)?
                .collect::<Result<Vec<_>, _>>()
                .map_err(db_err)?;
            let mood_desc = if moods.is_empty() {
                String::new()
            } else {
                format!("（常见情绪：{}）", moods.join("/"))
            };
            Ok(Some(format!(
                "可用表情包 {total} 张{mood_desc}，合适时可调用 meme_search/meme_send 或 meme_save。"
            )))
        })?;
        Ok(PluginContextHookResponse {
            snippets: snippet.into_iter().collect(),
            active_kb_namespaces: Vec::new(),
        })
    }
}

/// Strip legacy model-emitted meme markers (`<TAG:meme:id>`, `&&meme:id&&`, `&meme:id&`)
/// while preserving ordinary text such as `A&B` untouched.
/// Returns `(cleaned_text, extracted_valid_meme_ids)`.
pub fn strip_legacy_meme_markers(input: &str) -> (String, Vec<String>) {
    let mut out = String::with_capacity(input.len());
    let mut ids = Vec::new();
    let mut i = 0usize;
    while let Some(rest) = input.get(i..) {
        if rest.is_empty() {
            break;
        }
        // 1. `<TAG:meme:...>` or `<TAG:...>`
        if let Some(after_tag) = rest.strip_prefix("<TAG:")
            && let Some(end_rel) = after_tag.find('>')
            && let Some(inner) = after_tag.get(..end_rel)
        {
            if let Some(id) = extract_valid_meme_id(inner) {
                ids.push(id);
            }
            i += "<TAG:".len() + end_rel + 1;
            continue;
        }
        // 2. `&&meme:...&&`
        if rest.starts_with("&&meme:")
            && let Some(after_open) = rest.get(2..)
            && let Some(end_rel) = after_open.find("&&")
            && let Some(inner) = after_open.get(..end_rel)
        {
            if let Some(id) = extract_valid_meme_id(inner) {
                ids.push(id);
            }
            i += 2 + end_rel + 2;
            continue;
        }
        // 3. `&meme:...&` (single ampersand wrapper; never touches `A&B`)
        if rest.starts_with("&meme:")
            && let Some(after_open) = rest.get(1..)
            && let Some(end_rel) = after_open.find('&')
            && let Some(inner) = after_open.get(..end_rel)
        {
            if let Some(id) = extract_valid_meme_id(inner) {
                ids.push(id);
            }
            i += 1 + end_rel + 1;
            continue;
        }
        let Some(ch) = rest.chars().next() else {
            break;
        };
        out.push(ch);
        i += ch.len_utf8();
    }
    (out.trim().to_owned(), ids)
}

fn extract_valid_meme_id(raw: &str) -> Option<String> {
    let body = raw.trim().strip_prefix("meme:")?.trim();
    if body.is_empty()
        || body.len() > 64
        || !body
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        return None;
    }
    Some(body.to_owned())
}

fn parse_meme_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<MemeRow> {
    let tags_raw: String = r.get(12)?;
    let tags: Vec<String> = serde_json::from_str(&tags_raw).unwrap_or_default();
    Ok(MemeRow {
        meme_id: r.get(0)?,
        scope: r.get(1)?,
        scope_kind: r.get(2)?,
        sha256: r.get(3)?,
        dhash: r.get(4)?,
        mime: r.get(5)?,
        ext: r.get(6)?,
        file_path: r.get(7)?,
        width: r.get(8)?,
        height: r.get(9)?,
        byte_size: r.get(10)?,
        caption: r.get(11)?,
        tags,
        mood: r.get(13)?,
        ocr_text: r.get(14)?,
        use_count: r.get(15)?,
        last_used_at: r.get(16)?,
        created_at: r.get(17)?,
    })
}

fn merge_existing_metadata(
    conn: &Connection,
    mut existing: MemeRow,
    caption: &str,
    new_tags: &[String],
    mood: &str,
) -> Result<MemeRow, PluginError> {
    let mut changed = false;
    if existing.caption.is_empty() && !caption.is_empty() {
        existing.caption = caption.to_owned();
        changed = true;
    }
    if existing.mood.is_empty() && !mood.is_empty() {
        existing.mood = mood.to_owned();
        changed = true;
    }
    let mut set: BTreeSet<String> = existing.tags.iter().cloned().collect();
    for t in new_tags {
        if set.insert(t.clone()) {
            changed = true;
        }
    }
    if changed {
        existing.tags = set.into_iter().take(16).collect();
        let tags_json = serde_json::to_string(&existing.tags).unwrap_or_else(|_| "[]".into());
        conn.execute(
            "UPDATE memes SET caption=?1, tags_json=?2, mood=?3 WHERE meme_id=?4",
            params![existing.caption, tags_json, existing.mood, existing.meme_id],
        )
        .map_err(db_err)?;
        sync_fts_row(
            conn,
            &existing.meme_id,
            &existing.scope,
            &existing.caption,
            &existing.tags,
            &existing.mood,
            &existing.ocr_text,
        )?;
    }
    Ok(existing)
}

fn sync_fts_row(
    conn: &Connection,
    meme_id: &str,
    scope: &str,
    caption: &str,
    tags: &[String],
    mood: &str,
    ocr_text: &str,
) -> Result<(), PluginError> {
    let _ = conn.execute("DELETE FROM memes_fts WHERE meme_id=?1", params![meme_id]);
    let combined = format!("{caption} {} {mood} {ocr_text}", tags.join(" "));
    let tokens = tokenize_for_fts(&combined);
    if !tokens.is_empty() {
        conn.execute(
            "INSERT INTO memes_fts(meme_id, scope, tokens) VALUES(?1, ?2, ?3)",
            params![meme_id, scope, tokens],
        )
        .map_err(db_err)?;
    }
    Ok(())
}

fn ensure_private_dir(path: &Path) -> Result<(), PluginError> {
    fs::create_dir_all(path)
        .map_err(|e| PluginError::Execution(format!("create dir failed: {e}")))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o700));
    }
    Ok(())
}

fn secure_file(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
    }
}

fn db_err(e: rusqlite::Error) -> PluginError {
    PluginError::Execution(format!("memes.db error: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_meme_marker_scrubber_preserves_normal_ampersands() {
        let (clean, ids) = strip_legacy_meme_markers(
            "R&D 讨论好了 <TAG:meme:abc123> &&meme:def_456&& &meme:ghi-789& <TAG:meme:bad id>",
        );
        assert_eq!(clean, "R&D 讨论好了");
        assert_eq!(ids, vec!["abc123", "def_456", "ghi-789"]);

        let (plain, empty) = strip_legacy_meme_markers("A&B 一起吃火锅");
        assert_eq!(plain, "A&B 一起吃火锅");
        assert!(empty.is_empty());
    }
}
