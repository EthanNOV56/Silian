//! SQLite `v24` generic domain knowledge base storage (`kb_notes`, `kb_note_revisions`,
//! `kb_notes_fts`). Persona-neutral and namespace-isolated.

use super::*;
use silian_memory::{build_fts_match_query, tokenize_for_fts};
use std::collections::{BTreeMap, BTreeSet};

const MAX_KB_HARD_BODY_CHARS: usize = 8_000;
const MAX_KB_CHANGE_REASON_CHARS: usize = 200;
const MAX_KB_ACTOR_CHARS: usize = 64;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum KbStoreError {
    InvalidArgs(String),
    QuotaExceeded,
    NotFound,
    Unavailable(String),
}

impl std::fmt::Display for KbStoreError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidArgs(msg) => write!(f, "invalid arguments: {msg}"),
            Self::QuotaExceeded => write!(f, "namespace_quota_exceeded"),
            Self::NotFound => write!(f, "knowledge note or revision not found"),
            Self::Unavailable(msg) => write!(f, "knowledge store unavailable: {msg}"),
        }
    }
}

impl std::error::Error for KbStoreError {}

impl From<KbStoreError> for Error {
    fn from(err: KbStoreError) -> Self {
        match err {
            KbStoreError::InvalidArgs(_) => Self::Invalid,
            KbStoreError::QuotaExceeded => Self::Conflict,
            KbStoreError::NotFound => Self::Missing,
            KbStoreError::Unavailable(_) => Self::Unavailable,
        }
    }
}

fn sanitize_single_line(raw: &str, max_chars: usize) -> String {
    let cleaned: String = raw
        .chars()
        .map(|c| {
            if c == '\n' || c == '\r' || c == '\t' {
                ' '
            } else {
                c
            }
        })
        .filter(|c| !c.is_control())
        .collect();
    cleaned
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(max_chars)
        .collect()
}

fn sanitize_body(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .filter(|c| *c == '\n' || *c == '\t' || !c.is_control())
        .collect();
    cleaned.trim().to_owned()
}

fn sanitize_tags(tags: &[String]) -> Vec<String> {
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    for raw in tags {
        let clean = sanitize_single_line(raw, MAX_KB_TAG_CHARS);
        let key = clean.to_lowercase();
        if !clean.is_empty() && seen.insert(key) {
            out.push(clean);
            if out.len() >= MAX_KB_TAGS {
                break;
            }
        }
    }
    out
}

fn sanitize_actor_label(raw: &str, fallback: &str) -> String {
    let clean = sanitize_single_line(raw, MAX_KB_ACTOR_CHARS);
    if clean.is_empty() {
        fallback.to_owned()
    } else {
        clean
    }
}

fn escape_like_pattern(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        match ch {
            '\\' | '%' | '_' => {
                out.push('\\');
                out.push(ch);
            }
            _ => out.push(ch),
        }
    }
    out
}

fn decode_tags_json(raw: &str) -> Vec<String> {
    serde_json::from_str::<Vec<String>>(raw).unwrap_or_default()
}

fn parse_note_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<KbNoteDto> {
    let tags_json: String = r.get(6)?;
    let confidence_raw: String = r.get(8)?;
    let pinned_i: i64 = r.get(10)?;
    Ok(KbNoteDto {
        note_id: r.get(0)?,
        namespace: r.get(1)?,
        slug: r.get(2)?,
        title: r.get(3)?,
        summary: r.get(4)?,
        body: r.get(5)?,
        tags: decode_tags_json(&tags_json),
        source: r.get(7)?,
        confidence: KbConfidence::parse(&confidence_raw).unwrap_or_default(),
        version: r.get(9)?,
        pinned: pinned_i != 0,
        use_count: r.get(11)?,
        last_used_at: r.get(12)?,
        created_at: r.get(13)?,
        updated_at: r.get(14)?,
    })
}

fn parse_revision_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<KbNoteRevisionDto> {
    let tags_json: String = r.get(7)?;
    let confidence_raw: String = r.get(8)?;
    Ok(KbNoteRevisionDto {
        revision_id: r.get(0)?,
        note_id: r.get(1)?,
        namespace: r.get(2)?,
        version: r.get(3)?,
        title: r.get(4)?,
        summary: r.get(5)?,
        body: r.get(6)?,
        tags: decode_tags_json(&tags_json),
        confidence: KbConfidence::parse(&confidence_raw).unwrap_or_default(),
        change_reason: r.get(9)?,
        updated_by: r.get(10)?,
        created_at: r.get(11)?,
    })
}

fn sync_kb_fts_in_tx(
    tx: &Transaction,
    note_id: &str,
    namespace: &str,
    title: &str,
    summary: &str,
    tags: &[String],
    body: &str,
) -> Result<(), Error> {
    db(tx.execute("DELETE FROM kb_notes_fts WHERE note_id = ?1", [note_id]))?;
    let combined = format!("{title} {summary} {} {body}", tags.join(" "));
    let tokens = tokenize_for_fts(&combined);
    if !tokens.is_empty() {
        db(tx.execute(
            "INSERT INTO kb_notes_fts(note_id, namespace, tokens) VALUES(?1, ?2, ?3)",
            params![note_id, namespace, tokens],
        ))?;
    }
    Ok(())
}

fn prune_kb_revisions_in_tx(
    tx: &Transaction,
    note_id: &str,
    max_revisions: usize,
) -> Result<(), Error> {
    let keep = i64::try_from(max_revisions.max(1)).unwrap_or(20);
    db(tx.execute(
        "DELETE FROM kb_note_revisions
         WHERE note_id = ?1
           AND revision_id NOT IN (
               SELECT revision_id FROM kb_note_revisions
               WHERE note_id = ?1
               ORDER BY version DESC, rowid DESC
               LIMIT ?2
           )",
        params![note_id, keep],
    ))?;
    Ok(())
}

fn confidence_multiplier(confidence: KbConfidence) -> f64 {
    match confidence {
        KbConfidence::Verified => 1.25,
        KbConfidence::Tentative => 1.00,
        KbConfidence::Deprecated => 0.45,
    }
}

fn score_note_components(
    note: &KbNoteDto,
    base_relevance: f64,
    query_lower: Option<&str>,
    min_ts: i64,
    max_ts: i64,
) -> f64 {
    let title_boost = match query_lower {
        Some(q) if !q.is_empty() && note.title.to_lowercase().contains(q) => 0.35,
        _ => 0.0,
    };
    let conf_mult = confidence_multiplier(note.confidence);
    let pinned_bonus = if note.pinned { 0.40 } else { 0.0 };
    let use_bonus = ((note.use_count.max(0) as f64).ln_1p() * 0.05).min(0.20);
    let recency_bonus = if max_ts > min_ts {
        let span = (max_ts.saturating_sub(min_ts)) as f64;
        let offset = (note.updated_at.saturating_sub(min_ts).max(0)) as f64;
        0.08 * (offset / span).clamp(0.0, 1.0)
    } else {
        0.0
    };
    ((base_relevance + title_boost) * conf_mult) + pinned_bonus + use_bonus + recency_bonus
}

fn sort_scored_hits(hits: &mut [(KbNoteDto, f64)]) {
    hits.sort_by(|a, b| {
        b.1.total_cmp(&a.1)
            .then_with(|| b.0.pinned.cmp(&a.0.pinned))
            .then_with(|| b.0.updated_at.cmp(&a.0.updated_at))
            .then_with(|| a.0.note_id.cmp(&b.0.note_id))
    });
}

/// Rebuild derived `kb_notes_fts` index in O(N) from active `kb_notes` rows inside an existing
/// write transaction (called by `Store::rebuild_fts_all` and `Store::restore_memory`).
pub(crate) fn rebuild_kb_fts_in_tx(tx: &Transaction) -> Result<usize, Error> {
    db(tx.execute("DELETE FROM kb_notes_fts", []))?;
    let mut stmt = db(tx.prepare(
        "SELECT note_id, namespace, title, summary, tags_json, body
         FROM kb_notes
         WHERE deleted = 0
         ORDER BY rowid ASC",
    ))?;
    let rows: Vec<(String, String, String, String, String, String)> =
        db(db(stmt.query_map([], |r| {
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

    let mut indexed = 0usize;
    for (note_id, namespace, title, summary, tags_json, body) in &rows {
        let tags = decode_tags_json(tags_json);
        let combined = format!("{title} {summary} {} {body}", tags.join(" "));
        let tokens = tokenize_for_fts(&combined);
        if !tokens.is_empty() {
            db(tx.execute(
                "INSERT INTO kb_notes_fts(note_id, namespace, tokens) VALUES(?1, ?2, ?3)",
                params![note_id, namespace, tokens],
            ))?;
            indexed = indexed.saturating_add(1);
        }
    }
    Ok(indexed)
}

impl Store {
    /// Atomically create or update a knowledge base note in `namespace`, append a revision
    /// snapshot, prune old revisions past `max_revisions`, and update `kb_notes_fts`.
    #[allow(clippy::too_many_arguments)]
    pub fn kb_upsert_note(
        &self,
        req: &KbUpsertReq,
        source: &str,
        updated_by: &str,
        max_notes_per_ns: usize,
        max_revisions: usize,
        now_ms: i64,
    ) -> Result<KbNoteDto, KbStoreError> {
        let namespace = validate_kb_namespace(&req.namespace).map_err(KbStoreError::InvalidArgs)?;
        let title = sanitize_single_line(&req.title, MAX_KB_TITLE_CHARS);
        if title.is_empty() {
            return Err(KbStoreError::InvalidArgs("title cannot be empty".into()));
        }
        let summary = sanitize_single_line(&req.summary, MAX_KB_SUMMARY_CHARS);
        let body = sanitize_body(&req.body);
        if body.is_empty() {
            return Err(KbStoreError::InvalidArgs("body cannot be empty".into()));
        }
        if body.chars().count() > MAX_KB_HARD_BODY_CHARS {
            return Err(KbStoreError::InvalidArgs(format!(
                "body exceeds maximum {MAX_KB_HARD_BODY_CHARS} characters"
            )));
        }
        let slug = match req.slug.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            Some(explicit) => validate_kb_slug(explicit).map_err(KbStoreError::InvalidArgs)?,
            None => derive_kb_slug(&title),
        };
        let tags = sanitize_tags(&req.tags);
        let tags_json = serde_json::to_string(&tags)
            .map_err(|e| KbStoreError::InvalidArgs(format!("tags serialization failed: {e}")))?;
        let change_reason = sanitize_single_line(&req.change_reason, MAX_KB_CHANGE_REASON_CHARS);
        let source_clean = sanitize_actor_label(source, "self");
        let updated_by_clean = sanitize_actor_label(updated_by, "self");
        let confidence = req.confidence;
        let confidence_str = confidence.as_str();
        let keep_revs = max_revisions.max(1);

        let mut kb_err: Option<KbStoreError> = None;
        let tx_res = self.write(|tx| {
            let existing: Option<(String, i64, i64, i64, i64, i64)> = db(tx
                .query_row(
                    "SELECT note_id, version, pinned, use_count, last_used_at, created_at
                     FROM kb_notes
                     WHERE namespace = ?1 AND slug = ?2 AND deleted = 0",
                    params![namespace, slug],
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

            let note = if let Some((
                note_id,
                old_version,
                old_pinned,
                use_count,
                last_used_at,
                created_at,
            )) = existing
            {
                let new_version = old_version.saturating_add(1);
                let pinned = req.pinned.unwrap_or(old_pinned != 0);
                let pinned_i = i64::from(pinned);
                db(tx.execute(
                    "UPDATE kb_notes
                     SET title = ?1,
                         summary = ?2,
                         body = ?3,
                         tags_json = ?4,
                         source = ?5,
                         confidence = ?6,
                         version = ?7,
                         pinned = ?8,
                         updated_at = ?9
                     WHERE note_id = ?10",
                    params![
                        title,
                        summary,
                        body,
                        tags_json,
                        source_clean,
                        confidence_str,
                        new_version,
                        pinned_i,
                        now_ms,
                        note_id,
                    ],
                ))?;
                KbNoteDto {
                    note_id,
                    namespace: namespace.clone(),
                    slug: slug.clone(),
                    title: title.clone(),
                    summary: summary.clone(),
                    body: body.clone(),
                    tags: tags.clone(),
                    source: source_clean.clone(),
                    confidence,
                    version: new_version,
                    pinned,
                    use_count,
                    last_used_at,
                    created_at,
                    updated_at: now_ms,
                }
            } else {
                let active_count_i64: i64 = db(tx.query_row(
                    "SELECT COUNT(*) FROM kb_notes WHERE namespace = ?1 AND deleted = 0",
                    [&namespace],
                    |r| r.get(0),
                ))?;
                let active_count = usize::try_from(active_count_i64).unwrap_or(usize::MAX);
                if active_count >= max_notes_per_ns {
                    kb_err = Some(KbStoreError::QuotaExceeded);
                    return Err(Error::Conflict);
                }
                let note_id = format!("kb-{}", uid());
                let pinned = req.pinned.unwrap_or(false);
                let pinned_i = i64::from(pinned);
                db(tx.execute(
                    "INSERT INTO kb_notes(
                        note_id, namespace, slug, title, summary, body, tags_json,
                        source, confidence, version, pinned, use_count, last_used_at,
                        created_at, updated_at, deleted
                     ) VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, 1, ?10, 0, 0, ?11, ?11, 0)",
                    params![
                        note_id,
                        namespace,
                        slug,
                        title,
                        summary,
                        body,
                        tags_json,
                        source_clean,
                        confidence_str,
                        pinned_i,
                        now_ms,
                    ],
                ))?;
                KbNoteDto {
                    note_id,
                    namespace: namespace.clone(),
                    slug: slug.clone(),
                    title: title.clone(),
                    summary: summary.clone(),
                    body: body.clone(),
                    tags: tags.clone(),
                    source: source_clean.clone(),
                    confidence,
                    version: 1,
                    pinned,
                    use_count: 0,
                    last_used_at: 0,
                    created_at: now_ms,
                    updated_at: now_ms,
                }
            };

            let revision_id = format!("kbrev-{}", uid());
            db(tx.execute(
                "INSERT INTO kb_note_revisions(
                    revision_id, note_id, namespace, version, title, summary, body,
                    tags_json, confidence, change_reason, updated_by, created_at
                 ) VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
                params![
                    revision_id,
                    note.note_id,
                    note.namespace,
                    note.version,
                    note.title,
                    note.summary,
                    note.body,
                    tags_json,
                    confidence_str,
                    change_reason,
                    updated_by_clean,
                    now_ms,
                ],
            ))?;
            prune_kb_revisions_in_tx(tx, &note.note_id, keep_revs)?;
            sync_kb_fts_in_tx(
                tx,
                &note.note_id,
                &note.namespace,
                &note.title,
                &note.summary,
                &note.tags,
                &note.body,
            )?;
            Ok(note)
        });

        match tx_res {
            Ok(note) => Ok(note),
            Err(e) => Err(kb_err.unwrap_or_else(|| KbStoreError::Unavailable(format!("{e:?}")))),
        }
    }

    /// Look up an active note in `namespace` by either `slug` or `note_id`.
    pub fn kb_get_note(
        &self,
        namespace: &str,
        slug_or_id: &str,
    ) -> Result<Option<KbNoteDto>, Error> {
        let ns = namespace.trim();
        let key = slug_or_id.trim();
        if ns.is_empty() || key.is_empty() {
            return Ok(None);
        }
        let c = self.db.lock().map_err(|_| Error::Unavailable)?;
        db(c.query_row(
            "SELECT note_id, namespace, slug, title, summary, body, tags_json,
                    source, confidence, version, pinned, use_count, last_used_at,
                    created_at, updated_at
             FROM kb_notes
             WHERE namespace = ?1 AND (slug = ?2 OR note_id = ?2) AND deleted = 0
             ORDER BY (note_id = ?2) DESC
             LIMIT 1",
            params![ns, key],
            parse_note_row,
        )
        .optional())
    }

    /// Look up an active note globally by `note_id`.
    pub fn kb_get_note_by_id(&self, note_id: &str) -> Result<Option<KbNoteDto>, Error> {
        let key = note_id.trim();
        if key.is_empty() {
            return Ok(None);
        }
        let c = self.db.lock().map_err(|_| Error::Unavailable)?;
        db(c.query_row(
            "SELECT note_id, namespace, slug, title, summary, body, tags_json,
                    source, confidence, version, pinned, use_count, last_used_at,
                    created_at, updated_at
             FROM kb_notes
             WHERE note_id = ?1 AND deleted = 0",
            [key],
            parse_note_row,
        )
        .optional())
    }

    /// List active notes optionally filtered by `namespace` and/or `tag`.
    pub fn kb_list_notes(
        &self,
        namespace: Option<&str>,
        tag: Option<&str>,
        limit: usize,
    ) -> Result<Vec<KbNoteDto>, Error> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let lim = i64::try_from(limit.min(500)).unwrap_or(500);
        let ns_filter = namespace.map(str::trim).filter(|s| !s.is_empty());
        let tag_filter = tag.map(str::trim).filter(|s| !s.is_empty());

        let c = self.db.lock().map_err(|_| Error::Unavailable)?;
        let mut stmt = db(c.prepare(
            "SELECT note_id, namespace, slug, title, summary, body, tags_json,
                    source, confidence, version, pinned, use_count, last_used_at,
                    created_at, updated_at
             FROM kb_notes
             WHERE deleted = 0
               AND (?1 IS NULL OR namespace = ?1)
               AND (?2 IS NULL OR EXISTS(
                   SELECT 1 FROM json_each(tags_json) WHERE lower(value) = lower(?2)
               ))
             ORDER BY pinned DESC, updated_at DESC, note_id ASC
             LIMIT ?3",
        ))?;
        let rows: Vec<KbNoteDto> =
            db(db(stmt.query_map(params![ns_filter, tag_filter, lim], parse_note_row))?.collect())?;
        Ok(rows)
    }

    /// Search active knowledge notes using FTS5 BM25 + pinned/confidence/use/recency ranking,
    /// with deterministic LIKE substring fallback for very short or non-tokenized queries.
    pub fn kb_search_notes(
        &self,
        namespace: Option<&str>,
        query: Option<&str>,
        tag: Option<&str>,
        include_deprecated: bool,
        limit: usize,
    ) -> Result<Vec<(KbNoteDto, f64)>, Error> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let lim = limit.min(200);
        let ns_filter = namespace.map(str::trim).filter(|s| !s.is_empty());
        let tag_filter = tag.map(str::trim).filter(|s| !s.is_empty());
        let query_clean = query.map(str::trim).filter(|s| !s.is_empty());
        let inc_dep = i64::from(include_deprecated);

        let c = self.db.lock().map_err(|_| Error::Unavailable)?;

        let Some(q) = query_clean else {
            let fetch_lim = i64::try_from(lim.saturating_mul(2).clamp(32, 256)).unwrap_or(128);
            let mut stmt = db(c.prepare(
                "SELECT note_id, namespace, slug, title, summary, body, tags_json,
                        source, confidence, version, pinned, use_count, last_used_at,
                        created_at, updated_at
                 FROM kb_notes
                 WHERE deleted = 0
                   AND (?1 IS NULL OR namespace = ?1)
                   AND (?2 = 1 OR confidence <> 'deprecated')
                   AND (?3 IS NULL OR EXISTS(
                       SELECT 1 FROM json_each(tags_json) WHERE lower(value) = lower(?3)
                   ))
                 ORDER BY pinned DESC, updated_at DESC, note_id ASC
                 LIMIT ?4",
            ))?;
            let notes: Vec<KbNoteDto> = db(db(stmt.query_map(
                params![ns_filter, inc_dep, tag_filter, fetch_lim],
                parse_note_row,
            ))?
            .collect())?;
            let min_ts = notes.iter().map(|n| n.updated_at).min().unwrap_or(0);
            let max_ts = notes.iter().map(|n| n.updated_at).max().unwrap_or(0);
            let mut scored: Vec<(KbNoteDto, f64)> = notes
                .into_iter()
                .map(|n| {
                    let s = score_note_components(&n, 1.0, None, min_ts, max_ts);
                    (n, s)
                })
                .collect();
            sort_scored_hits(&mut scored);
            scored.truncate(lim);
            return Ok(scored);
        };

        let q_lower = q.to_lowercase();
        let fetch_lim = i64::try_from(lim.saturating_mul(4).clamp(32, 256)).unwrap_or(128);
        let mut raw_hits: Vec<(KbNoteDto, f64)> = Vec::new();

        if let Some(fts_match) = build_fts_match_query(q)
            && let Ok(mut stmt) = c.prepare(
                "SELECT n.note_id, n.namespace, n.slug, n.title, n.summary, n.body, n.tags_json,
                        n.source, n.confidence, n.version, n.pinned, n.use_count, n.last_used_at,
                        n.created_at, n.updated_at, bm25(kb_notes_fts)
                 FROM kb_notes_fts f
                 JOIN kb_notes n ON n.note_id = f.note_id
                 WHERE kb_notes_fts MATCH ?1
                   AND n.deleted = 0
                   AND (?2 IS NULL OR n.namespace = ?2)
                   AND (?3 = 1 OR n.confidence <> 'deprecated')
                   AND (?4 IS NULL OR EXISTS(
                       SELECT 1 FROM json_each(n.tags_json) WHERE lower(value) = lower(?4)
                   ))
                 ORDER BY bm25(kb_notes_fts) ASC, n.pinned DESC, n.updated_at DESC
                 LIMIT ?5",
            )
            && let Ok(rows) = stmt.query_map(
                params![fts_match, ns_filter, inc_dep, tag_filter, fetch_lim],
                |r| {
                    let note = parse_note_row(r)?;
                    let bm25_val: f64 = r.get(15)?;
                    Ok((note, bm25_val))
                },
            )
        {
            for item in rows.flatten() {
                raw_hits.push(item);
            }
        }

        if !raw_hits.is_empty() {
            let min_ts = raw_hits
                .iter()
                .map(|(n, _)| n.updated_at)
                .min()
                .unwrap_or(0);
            let max_ts = raw_hits
                .iter()
                .map(|(n, _)| n.updated_at)
                .max()
                .unwrap_or(0);
            let mut scored: Vec<(KbNoteDto, f64)> = raw_hits
                .into_iter()
                .map(|(note, bm25_val)| {
                    let raw_bm25 = if bm25_val.is_finite() {
                        (-bm25_val).max(0.0)
                    } else {
                        0.0
                    };
                    let bm25_norm = raw_bm25 / (1.0 + raw_bm25);
                    let base = 0.5 + 1.5 * bm25_norm;
                    let score = score_note_components(&note, base, Some(&q_lower), min_ts, max_ts);
                    (note, score)
                })
                .collect();
            sort_scored_hits(&mut scored);
            scored.truncate(lim);
            return Ok(scored);
        }

        // Fallback: case-insensitive LIKE substring match when FTS returns empty (e.g. 1-char CJK).
        let like_pat = format!("%{}%", escape_like_pattern(q));
        let mut stmt = db(c.prepare(
            "SELECT note_id, namespace, slug, title, summary, body, tags_json,
                    source, confidence, version, pinned, use_count, last_used_at,
                    created_at, updated_at
             FROM kb_notes
             WHERE deleted = 0
               AND (?1 IS NULL OR namespace = ?1)
               AND (?2 = 1 OR confidence <> 'deprecated')
               AND (?3 IS NULL OR EXISTS(
                   SELECT 1 FROM json_each(tags_json) WHERE lower(value) = lower(?3)
               ))
               AND (
                   title LIKE ?4 ESCAPE '\\'
                   OR summary LIKE ?4 ESCAPE '\\'
                   OR body LIKE ?4 ESCAPE '\\'
                   OR slug LIKE ?4 ESCAPE '\\'
                   OR tags_json LIKE ?4 ESCAPE '\\'
               )
             ORDER BY pinned DESC, updated_at DESC, note_id ASC
             LIMIT ?5",
        ))?;
        let fallback_notes: Vec<KbNoteDto> = db(db(stmt.query_map(
            params![ns_filter, inc_dep, tag_filter, like_pat, fetch_lim],
            parse_note_row,
        ))?
        .collect())?;
        let min_ts = fallback_notes
            .iter()
            .map(|n| n.updated_at)
            .min()
            .unwrap_or(0);
        let max_ts = fallback_notes
            .iter()
            .map(|n| n.updated_at)
            .max()
            .unwrap_or(0);
        let mut scored: Vec<(KbNoteDto, f64)> = fallback_notes
            .into_iter()
            .map(|note| {
                let base = if note.title.to_lowercase().contains(&q_lower)
                    || note.slug.to_lowercase().contains(&q_lower)
                {
                    1.0
                } else if note.summary.to_lowercase().contains(&q_lower) {
                    0.8
                } else {
                    0.6
                };
                let score = score_note_components(&note, base, Some(&q_lower), min_ts, max_ts);
                (note, score)
            })
            .collect();
        sort_scored_hits(&mut scored);
        scored.truncate(lim);
        Ok(scored)
    }

    /// Soft-delete an active note (`deleted = 1`), removing its `kb_notes_fts` entry while
    /// preserving all historical `kb_note_revisions`.
    pub fn kb_delete_note(
        &self,
        namespace: Option<&str>,
        slug_or_id: &str,
        updated_by: &str,
        now_ms: i64,
    ) -> Result<bool, Error> {
        let key = slug_or_id.trim();
        if key.is_empty() {
            return Ok(false);
        }
        let ns_opt = namespace.map(str::trim).filter(|s| !s.is_empty());
        let _actor = sanitize_actor_label(updated_by, "self");

        self.write(|tx| {
            let found_id: Option<String> = if let Some(ns) = ns_opt {
                db(tx
                    .query_row(
                        "SELECT note_id FROM kb_notes
                         WHERE namespace = ?1 AND (slug = ?2 OR note_id = ?2) AND deleted = 0
                         ORDER BY (note_id = ?2) DESC
                         LIMIT 1",
                        params![ns, key],
                        |r| r.get(0),
                    )
                    .optional())?
            } else {
                db(tx
                    .query_row(
                        "SELECT note_id FROM kb_notes
                         WHERE (note_id = ?1 OR slug = ?1) AND deleted = 0
                         ORDER BY (note_id = ?1) DESC
                         LIMIT 1",
                        [key],
                        |r| r.get(0),
                    )
                    .optional())?
            };

            let Some(note_id) = found_id else {
                return Ok(false);
            };
            db(tx.execute(
                "UPDATE kb_notes SET deleted = 1, updated_at = ?1 WHERE note_id = ?2",
                params![now_ms, note_id],
            ))?;
            db(tx.execute("DELETE FROM kb_notes_fts WHERE note_id = ?1", [&note_id]))?;
            Ok(true)
        })
    }

    /// List historical revisions for `note_id`, ordered newest first (`version DESC`).
    pub fn kb_list_revisions(&self, note_id: &str) -> Result<Vec<KbNoteRevisionDto>, Error> {
        let key = note_id.trim();
        if key.is_empty() {
            return Ok(Vec::new());
        }
        let c = self.db.lock().map_err(|_| Error::Unavailable)?;
        let mut stmt = db(c.prepare(
            "SELECT revision_id, note_id, namespace, version, title, summary, body,
                    tags_json, confidence, change_reason, updated_by, created_at
             FROM kb_note_revisions
             WHERE note_id = ?1
             ORDER BY version DESC, rowid DESC",
        ))?;
        let rows: Vec<KbNoteRevisionDto> =
            db(db(stmt.query_map([key], parse_revision_row))?.collect())?;
        Ok(rows)
    }

    /// Roll back an active note to `target_version` by appending a new strictly monotonic
    /// version (`current_version + 1`) with `change_reason = "rollback:v<target>"` and syncing FTS.
    pub fn kb_rollback_note(
        &self,
        note_id: &str,
        target_version: i64,
        updated_by: &str,
        max_revisions: usize,
        now_ms: i64,
    ) -> Result<KbNoteDto, KbStoreError> {
        let key = note_id.trim();
        if key.is_empty() {
            return Err(KbStoreError::InvalidArgs("note_id cannot be empty".into()));
        }
        if target_version < 1 {
            return Err(KbStoreError::InvalidArgs(
                "target_version must be >= 1".into(),
            ));
        }
        let updated_by_clean = sanitize_actor_label(updated_by, "self");
        let keep_revs = max_revisions.max(1);

        let mut kb_err: Option<KbStoreError> = None;
        let tx_res = self.write(|tx| {
            let current: Option<KbNoteDto> = db(tx
                .query_row(
                    "SELECT note_id, namespace, slug, title, summary, body, tags_json,
                            source, confidence, version, pinned, use_count, last_used_at,
                            created_at, updated_at
                     FROM kb_notes
                     WHERE note_id = ?1 AND deleted = 0",
                    [key],
                    parse_note_row,
                )
                .optional())?;
            let Some(current) = current else {
                kb_err = Some(KbStoreError::NotFound);
                return Err(Error::Missing);
            };

            let snapshot: Option<(String, String, String, String, String)> = db(tx
                .query_row(
                    "SELECT title, summary, body, tags_json, confidence
                     FROM kb_note_revisions
                     WHERE note_id = ?1 AND version = ?2
                     ORDER BY rowid DESC
                     LIMIT 1",
                    params![current.note_id, target_version],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
                )
                .optional())?;
            let Some((title, summary, body, tags_json, confidence_raw)) = snapshot else {
                kb_err = Some(KbStoreError::NotFound);
                return Err(Error::Missing);
            };

            let confidence = KbConfidence::parse(&confidence_raw).unwrap_or_default();
            let confidence_str = confidence.as_str();
            let tags = decode_tags_json(&tags_json);
            let new_version = current.version.saturating_add(1);
            let change_reason = format!("rollback:v{target_version}");

            db(tx.execute(
                "UPDATE kb_notes
                 SET title = ?1,
                     summary = ?2,
                     body = ?3,
                     tags_json = ?4,
                     confidence = ?5,
                     version = ?6,
                     updated_at = ?7
                 WHERE note_id = ?8",
                params![
                    title,
                    summary,
                    body,
                    tags_json,
                    confidence_str,
                    new_version,
                    now_ms,
                    current.note_id,
                ],
            ))?;

            let revision_id = format!("kbrev-{}", uid());
            db(tx.execute(
                "INSERT INTO kb_note_revisions(
                    revision_id, note_id, namespace, version, title, summary, body,
                    tags_json, confidence, change_reason, updated_by, created_at
                 ) VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
                params![
                    revision_id,
                    current.note_id,
                    current.namespace,
                    new_version,
                    title,
                    summary,
                    body,
                    tags_json,
                    confidence_str,
                    change_reason,
                    updated_by_clean,
                    now_ms,
                ],
            ))?;
            prune_kb_revisions_in_tx(tx, &current.note_id, keep_revs)?;
            sync_kb_fts_in_tx(
                tx,
                &current.note_id,
                &current.namespace,
                &title,
                &summary,
                &tags,
                &body,
            )?;

            Ok(KbNoteDto {
                note_id: current.note_id,
                namespace: current.namespace,
                slug: current.slug,
                title,
                summary,
                body,
                tags,
                source: current.source,
                confidence,
                version: new_version,
                pinned: current.pinned,
                use_count: current.use_count,
                last_used_at: current.last_used_at,
                created_at: current.created_at,
                updated_at: now_ms,
            })
        });

        match tx_res {
            Ok(note) => Ok(note),
            Err(e) => Err(kb_err.unwrap_or_else(|| KbStoreError::Unavailable(format!("{e:?}")))),
        }
    }

    /// Count active (non-deleted) notes per namespace.
    pub fn kb_list_namespace_counts(&self) -> Result<BTreeMap<String, usize>, Error> {
        let c = self.db.lock().map_err(|_| Error::Unavailable)?;
        let mut stmt = db(c.prepare(
            "SELECT namespace, COUNT(*)
             FROM kb_notes
             WHERE deleted = 0
             GROUP BY namespace
             ORDER BY namespace ASC",
        ))?;
        let mut out = BTreeMap::new();
        let rows = db(stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))))?;
        for row in rows {
            let (ns, cnt) = db(row)?;
            let count = usize::try_from(cnt).unwrap_or(0);
            out.insert(ns, count);
        }
        Ok(out)
    }

    /// Increment `use_count` and advance `last_used_at` for each distinct active `note_id`.
    pub fn kb_touch_notes_used(&self, note_ids: &[String], now_ms: i64) -> Result<(), Error> {
        let unique: BTreeSet<&str> = note_ids
            .iter()
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .collect();
        if unique.is_empty() {
            return Ok(());
        }
        self.write(|tx| {
            for note_id in unique {
                db(tx.execute(
                    "UPDATE kb_notes
                     SET use_count = use_count + 1,
                         last_used_at = MAX(last_used_at, ?1)
                     WHERE note_id = ?2 AND deleted = 0",
                    params![now_ms, note_id],
                ))?;
            }
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    const T0: i64 = 1_764_600_000_000;

    fn temp_dir(label: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!(
            "silian-kb-{label}-{}",
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&p).unwrap();
        p
    }

    fn seed_v23_database(dir: &Path) {
        let db_path = dir.join("silian.db");
        let conn = Connection::open(&db_path).unwrap();
        conn.execute_batch(include_str!("schema.sql")).unwrap();
        conn.execute_batch(include_str!("v2.sql")).unwrap();
        {
            let mut c = Connection::open(&db_path).unwrap();
            let tx = c.transaction().unwrap();
            history::baseline(&tx).unwrap();
            tx.commit().unwrap();
        }
        for (ver, sql) in [
            (3, include_str!("v3.sql")),
            (4, include_str!("v4.sql")),
            (5, include_str!("v5.sql")),
            (6, include_str!("v6.sql")),
            (7, include_str!("v7.sql")),
            (8, include_str!("v8.sql")),
            (9, include_str!("v9.sql")),
            (10, include_str!("v10.sql")),
            (11, include_str!("v11.sql")),
            (12, include_str!("v12.sql")),
            (13, include_str!("v13.sql")),
            (14, include_str!("v14.sql")),
            (15, include_str!("v15.sql")),
            (16, include_str!("v16.sql")),
            (17, include_str!("v17.sql")),
            (18, include_str!("v18.sql")),
            (19, include_str!("v19.sql")),
            (20, include_str!("v20.sql")),
            (21, include_str!("v21.sql")),
            (22, include_str!("v22.sql")),
            (23, include_str!("v23.sql")),
        ] {
            let mut c = Connection::open(&db_path).unwrap();
            let tx = c.transaction().unwrap();
            tx.execute_batch(sql).unwrap();
            decision::append(
                &tx,
                serde_json::json!({"migration": ver, "instance": "seed-v23"}),
            )
            .unwrap();
            tx.commit().unwrap();
        }
        let ver: i64 = conn
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(ver, 23);
    }

    #[test]
    fn kb_crud_quota_revisions_rollback_and_soft_delete() {
        let dir = temp_dir("crud");
        let store = Store::open(&dir).unwrap();

        let ver: i64 = store
            .db
            .lock()
            .unwrap()
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(ver, CURRENT_SCHEMA_VERSION);
        assert_eq!(ver, 24);

        // Invalid namespace / empty title / empty body rejected.
        let bad_ns = store.kb_upsert_note(
            &KbUpsertReq {
                namespace: "../escape".into(),
                slug: None,
                title: "Test".into(),
                summary: String::new(),
                body: "Content".into(),
                tags: vec![],
                confidence: KbConfidence::Tentative,
                change_reason: String::new(),
                pinned: None,
            },
            "owner",
            "actor:owner_demo",
            200,
            20,
            T0,
        );
        assert!(matches!(bad_ns, Err(KbStoreError::InvalidArgs(_))));

        // Create note v1 with pinned=true and derived CJK slug.
        let n1 = store
            .kb_upsert_note(
                &KbUpsertReq {
                    namespace: "minecraft".into(),
                    slug: None,
                    title: "初次采矿与火把准备".into(),
                    summary: "下矿前先带够火把与木镐".into(),
                    body: "准备木炭或煤炭制作火把，避免矿道漆黑刷怪。".into(),
                    tags: vec!["采矿".into(), "安全".into(), "采矿".into()],
                    confidence: KbConfidence::Tentative,
                    change_reason: "initial".into(),
                    pinned: Some(true),
                },
                "self",
                "actor:owner_demo",
                2,
                3,
                T0,
            )
            .unwrap();
        assert!(n1.note_id.starts_with("kb-"));
        assert!(n1.slug.starts_with("note-"));
        assert_eq!(n1.version, 1);
        assert!(n1.pinned);
        assert_eq!(n1.tags, vec!["采矿", "安全"]);

        // Create second note in same namespace (fills quota=2).
        let n2 = store
            .kb_upsert_note(
                &KbUpsertReq {
                    namespace: "minecraft".into(),
                    slug: Some("smelting-fuel".into()),
                    title: "熔炼燃料选择".into(),
                    summary: "优先煤炭与木炭".into(),
                    body: "一块煤炭可以熔炼八个物品，适合批量烧铁锭。".into(),
                    tags: vec!["熔炼".into()],
                    confidence: KbConfidence::Verified,
                    change_reason: "init".into(),
                    pinned: Some(false),
                },
                "owner",
                "actor:owner_demo",
                2,
                3,
                T0 + 1000,
            )
            .unwrap();
        assert_eq!(n2.slug, "smelting-fuel");

        // Creating a third note in the same namespace hits QuotaExceeded.
        let quota_err = store.kb_upsert_note(
            &KbUpsertReq {
                namespace: "minecraft".into(),
                slug: Some("third-note".into()),
                title: "Third".into(),
                summary: String::new(),
                body: "Should fail quota".into(),
                tags: vec![],
                confidence: KbConfidence::Tentative,
                change_reason: String::new(),
                pinned: None,
            },
            "owner",
            "actor:owner_demo",
            2,
            3,
            T0 + 2000,
        );
        assert_eq!(quota_err, Err(KbStoreError::QuotaExceeded));
        assert_eq!(Error::from(KbStoreError::QuotaExceeded), Error::Conflict);

        // Updating an existing note STILL succeeds at quota=2, preserves pinned when None,
        // and trims revisions when exceeding max_revisions=3.
        let n1_v2 = store
            .kb_upsert_note(
                &KbUpsertReq {
                    namespace: "minecraft".into(),
                    slug: Some(n1.slug.clone()),
                    title: "初次采矿与火把准备".into(),
                    summary: "补充铁镐需求".into(),
                    body: "准备石镐与铁镐，遇到深层岩石优先保证撤退路线。".into(),
                    tags: vec!["采矿".into(), "装备".into()],
                    confidence: KbConfidence::Verified,
                    change_reason: "add iron pickaxe".into(),
                    pinned: None, // must preserve pinned=true
                },
                "owner",
                "actor:owner_demo",
                2,
                3,
                T0 + 3000,
            )
            .unwrap();
        assert_eq!(n1_v2.note_id, n1.note_id);
        assert_eq!(n1_v2.version, 2);
        assert!(n1_v2.pinned, "pinned=true must be preserved on None");

        // v3 and v4 -> max_revisions=3 keeps [v4, v3, v2] (v1 pruned).
        let _n1_v3 = store
            .kb_upsert_note(
                &KbUpsertReq {
                    namespace: "minecraft".into(),
                    slug: Some(n1.slug.clone()),
                    title: "采矿经验 v3".into(),
                    summary: "v3".into(),
                    body: "第三版采矿笔记，记录面包食物补给。".into(),
                    tags: vec!["采矿".into()],
                    confidence: KbConfidence::Verified,
                    change_reason: "v3".into(),
                    pinned: None,
                },
                "owner",
                "actor:owner_demo",
                2,
                3,
                T0 + 4000,
            )
            .unwrap();
        let n1_v4 = store
            .kb_upsert_note(
                &KbUpsertReq {
                    namespace: "minecraft".into(),
                    slug: Some(n1.slug.clone()),
                    title: "采矿经验 v4".into(),
                    summary: "v4".into(),
                    body: "第四版采矿笔记，临时错误草稿。".into(),
                    tags: vec!["采矿".into()],
                    confidence: KbConfidence::Tentative,
                    change_reason: "v4".into(),
                    pinned: None,
                },
                "owner",
                "actor:owner_demo",
                2,
                3,
                T0 + 5000,
            )
            .unwrap();
        assert_eq!(n1_v4.version, 4);

        let revs = store.kb_list_revisions(&n1.note_id).unwrap();
        let rev_vers: Vec<i64> = revs.iter().map(|r| r.version).collect();
        assert_eq!(rev_vers, vec![4, 3, 2]);

        // Rollback to pruned v1 -> NotFound.
        assert_eq!(
            store.kb_rollback_note(&n1.note_id, 1, "admin", 3, T0 + 5500),
            Err(KbStoreError::NotFound)
        );

        // Rollback to v2 -> monotonic v5 with change_reason="rollback:v2" & v2 content + FTS synced.
        let n1_v5 = store
            .kb_rollback_note(&n1.note_id, 2, "admin", 5, T0 + 6000)
            .unwrap();
        assert_eq!(n1_v5.version, 5);
        assert_eq!(n1_v5.body, n1_v2.body);
        assert_eq!(n1_v5.confidence, KbConfidence::Verified);
        let revs_after = store.kb_list_revisions(&n1.note_id).unwrap();
        assert_eq!(revs_after.first().unwrap().version, 5);
        assert_eq!(revs_after.first().unwrap().change_reason, "rollback:v2");

        // FTS reflects rolled-back v2 body ("撤退路线") and no longer matches v4-only text ("错误草稿").
        let hits_v2 = store
            .kb_search_notes(Some("minecraft"), Some("撤退路线"), None, false, 10)
            .unwrap();
        assert_eq!(hits_v2.len(), 1);
        assert_eq!(hits_v2.first().unwrap().0.note_id, n1.note_id);
        let hits_v4 = store
            .kb_search_notes(Some("minecraft"), Some("错误草稿"), None, false, 10)
            .unwrap();
        assert!(hits_v4.is_empty());

        // Lookup by slug and by note_id + touch_notes_used + namespace counts.
        assert_eq!(
            store
                .kb_get_note("minecraft", &n1.slug)
                .unwrap()
                .unwrap()
                .version,
            5
        );
        assert_eq!(
            store.kb_get_note_by_id(&n2.note_id).unwrap().unwrap().slug,
            "smelting-fuel"
        );
        store
            .kb_touch_notes_used(&[n1.note_id.clone(), n1.note_id.clone()], T0 + 7000)
            .unwrap();
        let touched = store.kb_get_note_by_id(&n1.note_id).unwrap().unwrap();
        assert_eq!(touched.use_count, 1);
        assert_eq!(touched.last_used_at, T0 + 7000);

        let counts = store.kb_list_namespace_counts().unwrap();
        assert_eq!(counts.get("minecraft"), Some(&2));

        // Soft delete removes FTS entry and active lookup, preserves revisions, frees slug & quota.
        assert!(
            store
                .kb_delete_note(Some("minecraft"), &n1.slug, "owner", T0 + 8000)
                .unwrap()
        );
        assert!(store.kb_get_note("minecraft", &n1.slug).unwrap().is_none());
        assert!(store.kb_get_note_by_id(&n1.note_id).unwrap().is_none());
        assert!(
            store
                .kb_search_notes(Some("minecraft"), Some("撤退路线"), None, true, 10)
                .unwrap()
                .is_empty()
        );
        assert!(!store.kb_list_revisions(&n1.note_id).unwrap().is_empty());
        assert_eq!(
            store.kb_list_namespace_counts().unwrap().get("minecraft"),
            Some(&1)
        );

        drop(store);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn kb_search_cjk_fts_confidence_ranking_tag_filter_and_short_fallback() {
        let dir = temp_dir("search");
        let store = Store::open(&dir).unwrap();

        let verified = store
            .kb_upsert_note(
                &KbUpsertReq {
                    namespace: "minecraft".into(),
                    slug: Some("iron-verified".into()),
                    title: "铁矿冶炼规范".into(),
                    summary: "高炉熔炼铁矿更快".into(),
                    body: "使用高炉处理粗铁矿可以成倍提升烧制效率。".into(),
                    tags: vec!["冶炼".into(), "Mining".into()],
                    confidence: KbConfidence::Verified,
                    change_reason: String::new(),
                    pinned: Some(false),
                },
                "owner",
                "actor:owner_demo",
                100,
                20,
                T0,
            )
            .unwrap();
        let tentative = store
            .kb_upsert_note(
                &KbUpsertReq {
                    namespace: "minecraft".into(),
                    slug: Some("iron-tentative".into()),
                    title: "铁矿冶炼笔记".into(),
                    summary: "普通熔炉烧制铁矿".into(),
                    body: "普通熔炉也可以烧制铁矿，只是速度稍慢。".into(),
                    tags: vec!["冶炼".into()],
                    confidence: KbConfidence::Tentative,
                    change_reason: String::new(),
                    pinned: Some(false),
                },
                "self",
                "actor:owner_demo",
                100,
                20,
                T0 + 100,
            )
            .unwrap();
        let deprecated = store
            .kb_upsert_note(
                &KbUpsertReq {
                    namespace: "minecraft".into(),
                    slug: Some("iron-deprecated".into()),
                    title: "铁矿冶炼旧记录".into(),
                    summary: "已过时的铁矿记录".into(),
                    body: "旧版本的铁矿冶炼方式已经废弃。".into(),
                    tags: vec!["冶炼".into()],
                    confidence: KbConfidence::Deprecated,
                    change_reason: String::new(),
                    pinned: Some(false),
                },
                "self",
                "actor:owner_demo",
                100,
                20,
                T0 + 200,
            )
            .unwrap();

        // Default search excludes deprecated and ranks Verified above Tentative.
        let hits = store
            .kb_search_notes(Some("minecraft"), Some("铁矿冶炼"), None, false, 10)
            .unwrap();
        assert_eq!(hits.len(), 2);
        assert_eq!(hits.first().unwrap().0.note_id, verified.note_id);
        assert_eq!(hits.get(1).unwrap().0.note_id, tentative.note_id);

        // include_deprecated=true brings in Deprecated at the bottom.
        let hits_all = store
            .kb_search_notes(Some("minecraft"), Some("铁矿冶炼"), None, true, 10)
            .unwrap();
        assert_eq!(hits_all.len(), 3);
        assert_eq!(hits_all.get(2).unwrap().0.note_id, deprecated.note_id);

        // Case-insensitive tag filter works for both list and search.
        let tagged = store
            .kb_list_notes(Some("minecraft"), Some("mining"), 10)
            .unwrap();
        assert_eq!(tagged.len(), 1);
        assert_eq!(tagged.first().unwrap().note_id, verified.note_id);

        // Short 1-char CJK query ("炉") triggers LIKE fallback when FTS bigrams don't emit unigram.
        let short_hits = store
            .kb_search_notes(Some("minecraft"), Some("炉"), None, false, 10)
            .unwrap();
        assert_eq!(short_hits.len(), 2);

        drop(store);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn rk_01_v23_to_v24_upgrade_backup_knowledge_md_and_seal_restore_rebuilds_fts() {
        let root = temp_dir("rk01");
        let live_dir = root.join("live");
        let v23_backup = root.join("v23-backup");
        let restored_dir = root.join("restored");
        let snap_dir = root.join("backup-snap");
        let tail_path = root.join("sealed.tail.json");
        let seal_path = root.join("sealed.watermark.json");
        std::fs::create_dir_all(&live_dir).unwrap();
        std::fs::create_dir_all(&v23_backup).unwrap();

        // 1. Seed a real v23 database and take a pristine v23 backup before upgrading.
        seed_v23_database(&live_dir);
        std::fs::copy(live_dir.join("silian.db"), v23_backup.join("silian.db")).unwrap();

        // 2. Open with Store::open -> additive upgrade v23 -> v24; write KB note + revision.
        let note_id = {
            let store = Store::open(&live_dir).unwrap();
            let ver: i64 = store
                .db
                .lock()
                .unwrap()
                .query_row("PRAGMA user_version", [], |r| r.get(0))
                .unwrap();
            assert_eq!(ver, 24);

            let v1 = store
                .kb_upsert_note(
                    &KbUpsertReq {
                        namespace: "minecraft".into(),
                        slug: Some("night-shelter".into()),
                        title: "夜晚避难所修建".into(),
                        summary: "日落前备好门与火把".into(),
                        body: "第一天日落前先挖简易山洞并放置火把与工作台。".into(),
                        tags: vec!["生存".into()],
                        confidence: KbConfidence::Tentative,
                        change_reason: "v1".into(),
                        pinned: Some(true),
                    },
                    "self",
                    "actor:owner_demo",
                    200,
                    20,
                    T0,
                )
                .unwrap();
            let v2 = store
                .kb_upsert_note(
                    &KbUpsertReq {
                        namespace: "minecraft".into(),
                        slug: Some("night-shelter".into()),
                        title: "夜晚避难所修建".into(),
                        summary: "补充床与木门".into(),
                        body: "第一天日落前放置火把、工作台与木门，有羊毛优先合成床跳过夜晚。"
                            .into(),
                        tags: vec!["生存".into(), "庇护所".into()],
                        confidence: KbConfidence::Verified,
                        change_reason: "v2".into(),
                        pinned: None,
                    },
                    "owner",
                    "actor:owner_demo",
                    200,
                    20,
                    T0 + 5_000,
                )
                .unwrap();
            assert_eq!(v2.version, 2);

            // 3. Place external read-only knowledge rules (.md, .tmp, .hidden.md, non-md) and verify backup.
            let kb_mc_dir = live_dir.join("knowledge").join("minecraft");
            std::fs::create_dir_all(&kb_mc_dir).unwrap();
            std::fs::write(
                kb_mc_dir.join("rules.md"),
                "# Minecraft Rules\n\n## Digest\nAlways craft torches before mining.\n",
            )
            .unwrap();
            std::fs::write(kb_mc_dir.join("rules.md.tmp"), "partial write").unwrap();
            std::fs::write(kb_mc_dir.join(".draft.md"), "hidden draft").unwrap();
            std::fs::write(kb_mc_dir.join("notes.txt"), "not markdown").unwrap();

            let manifest =
                create_backup_snapshot(&live_dir, &snap_dir, &BackupSnapshotOptions::default())
                    .unwrap();
            assert!(manifest.files.iter().any(|f| f.path
                == "silian-db/knowledge/minecraft/rules.md"
                && f.kind == "knowledge"));
            assert!(
                !manifest.files.iter().any(|f| f.path.contains(".tmp")
                    || f.path.contains(".draft.md")
                    || f.path.contains("notes.txt")),
                "backup must exclude .tmp, hidden files, and non-.md files"
            );
            assert!(verify_backup_snapshot(&snap_dir).unwrap().ok);

            v1.note_id
        };

        // 4. Seal live v24 journal tail and restore from v23 backup + sealed v24 tail!
        let seal_json = Store::seal_memory(&live_dir, Some(&tail_path)).unwrap();
        std::fs::write(&seal_path, seal_json).unwrap();
        Store::restore_memory(&restored_dir, &v23_backup, &tail_path, &seal_path).unwrap();

        // 5. Verify restored DB has user_version=24, intact kb_notes + kb_note_revisions,
        //    and automatically rebuilt kb_notes_fts hitting CJK search!
        let restored = Store::open(&restored_dir).unwrap();
        let ver: i64 = restored
            .db
            .lock()
            .unwrap()
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(ver, 24);

        let restored_note = restored.kb_get_note_by_id(&note_id).unwrap().unwrap();
        assert_eq!(restored_note.version, 2);
        assert!(restored_note.pinned);
        assert_eq!(restored_note.confidence, KbConfidence::Verified);

        let restored_revs = restored.kb_list_revisions(&note_id).unwrap();
        assert_eq!(restored_revs.len(), 2);
        assert_eq!(restored_revs.first().unwrap().version, 2);
        assert_eq!(restored_revs.get(1).unwrap().version, 1);

        // Verify FTS table actually has rows rebuilt (not relying solely on LIKE fallback).
        let fts_count: i64 = restored
            .db
            .lock()
            .unwrap()
            .query_row("SELECT COUNT(*) FROM kb_notes_fts", [], |r| r.get(0))
            .unwrap();
        assert_eq!(fts_count, 1);

        let hits = restored
            .kb_search_notes(Some("minecraft"), Some("合成床跳过夜晚"), None, false, 10)
            .unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits.first().unwrap().0.note_id, note_id);

        drop(restored);
        let _ = std::fs::remove_dir_all(&root);
    }
}
