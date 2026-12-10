//! SQLite `v20` persistence & safe local disk storage for Structured Visual Reference Assets
//! (`visual_reference_assets` + `<data_dir>/visual-assets/<asset_id>.<ext>`).

use super::*;
use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use serde_json::{Value, json};
use silian_memory::{ImageFormatKind, sha256_hex, sniff_image_format};
use silian_protocol::{
    VisualAssetCategoryDto, VisualAssetCreateReq, VisualAssetFileBlob, VisualAssetUpdateReq,
    VisualAssetView,
};
use std::path::{Path, PathBuf};

pub(super) const MAX_VISUAL_ASSET_BYTES: usize = 12 * 1024 * 1024;
pub(super) const VISUAL_ASSETS_SUBDIR: &str = "visual-assets";

/// Enabled visual reference descriptor with resolved local filesystem path for `plugin-draw`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StoreVisualReference {
    pub asset_id: String,
    pub category: String,
    pub variant: String,
    pub display_name: String,
    pub caption_template: String,
    pub tags: Vec<String>,
    pub priority: i32,
    pub mime_type: String,
    pub file_path: String,
}

pub(super) fn is_valid_asset_id(id: &str) -> bool {
    let bytes = id.as_bytes();
    (2..=64).contains(&bytes.len())
        && bytes
            .first()
            .is_some_and(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
        && bytes
            .iter()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'_' | b'-'))
}

pub(super) fn sanitize_short_text(raw: &str, max_chars: usize) -> String {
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

pub(super) fn sanitize_variant(raw: &str) -> String {
    let trimmed = raw.trim().to_ascii_lowercase();
    let cleaned: String = trimmed
        .chars()
        .filter(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '_' | '-'))
        .take(48)
        .collect();
    cleaned
}

pub(super) fn sanitize_tags(tags: &[String]) -> Vec<String> {
    let mut seen = std::collections::BTreeSet::new();
    let mut out = Vec::new();
    for raw in tags {
        let clean = sanitize_short_text(raw, 32);
        if !clean.is_empty() && seen.insert(clean.clone()) {
            out.push(clean);
            if out.len() >= 16 {
                break;
            }
        }
    }
    out
}

pub(super) fn decode_image_base64(raw: &str) -> Result<Vec<u8>, Error> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(Error::Invalid);
    }
    let payload = if let Some(rest) = trimmed.strip_prefix("data:") {
        let Some((_, b64)) = rest.split_once(";base64,") else {
            return Err(Error::Invalid);
        };
        b64.trim()
    } else {
        trimmed
    };
    if payload.is_empty() || payload.len() > (MAX_VISUAL_ASSET_BYTES * 4 / 3) + 64 {
        return Err(Error::Invalid);
    }
    let bytes = BASE64.decode(payload).map_err(|_| Error::Invalid)?;
    if bytes.is_empty() || bytes.len() > MAX_VISUAL_ASSET_BYTES {
        return Err(Error::Invalid);
    }
    Ok(bytes)
}

pub(super) fn ensure_private_dir(path: &Path) -> Result<(), Error> {
    std::fs::create_dir_all(path).map_err(|_| Error::Unavailable)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700));
    }
    Ok(())
}

pub(super) fn secure_file(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
    }
}

fn resolve_safe_asset_path(data_dir: &Path, rel_path: &str) -> Result<PathBuf, Error> {
    let trimmed = rel_path.trim();
    if trimmed.is_empty()
        || trimmed.starts_with('/')
        || trimmed.starts_with('\\')
        || trimmed.contains("..")
        || trimmed.contains('\0')
    {
        return Err(Error::Invalid);
    }
    let base_dir = data_dir.join(VISUAL_ASSETS_SUBDIR);
    let candidate = data_dir.join(trimmed);
    let canon_base = std::fs::canonicalize(&base_dir).map_err(|_| Error::Missing)?;
    let canon_file = std::fs::canonicalize(&candidate).map_err(|_| Error::Missing)?;
    if !canon_file.starts_with(&canon_base) {
        return Err(Error::Forbidden_or_Invalid());
    }
    Ok(canon_file)
}

trait ErrorExt {
    #[allow(non_snake_case)]
    fn Forbidden_or_Invalid() -> Self;
}

impl ErrorExt for Error {
    fn Forbidden_or_Invalid() -> Self {
        Error::Invalid
    }
}

fn parse_asset_view_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<VisualAssetView> {
    let cat_raw: String = r.get(1)?;
    let tags_raw: String = r.get(5)?;
    let category =
        VisualAssetCategoryDto::parse(&cat_raw).unwrap_or(VisualAssetCategoryDto::Body3view);
    let tags: Vec<String> = serde_json::from_str(&tags_raw).unwrap_or_default();
    Ok(VisualAssetView {
        asset_id: r.get(0)?,
        category,
        variant: r.get(2)?,
        display_name: r.get(3)?,
        caption_template: r.get(4)?,
        tags,
        priority: r.get(6)?,
        enabled: r.get::<_, i64>(7)? != 0,
        sha256: r.get(8)?,
        mime_type: r.get(9)?,
        byte_size: r.get(10)?,
        file_rel_path: r.get(11)?,
        created_at_ms: r.get(12)?,
        updated_at_ms: r.get(13)?,
    })
}

impl Store {
    /// List all visual reference assets ordered by category and priority.
    pub fn list_visual_assets(&self) -> Result<Vec<VisualAssetView>, Error> {
        let c = self.db.lock().map_err(|_| Error::Unavailable)?;
        let mut stmt = db(c.prepare(
            "select asset_id, category, variant, display_name, caption_template, tags_json,
                    priority, enabled, sha256, mime_type, byte_size, file_rel_path,
                    created_at_ms, updated_at_ms
             from visual_reference_assets
             order by category asc, enabled desc, priority desc, asset_id asc",
        ))?;
        let rows: Vec<VisualAssetView> =
            db(db(stmt.query_map([], parse_asset_view_row))?.collect())?;
        Ok(rows)
    }

    /// List enabled visual reference assets with validated local paths for `plugin-draw`.
    pub fn list_enabled_visual_references(&self) -> Result<Vec<StoreVisualReference>, Error> {
        let views = self.list_visual_assets()?;
        let mut out = Vec::new();
        for v in views {
            if !v.enabled {
                continue;
            }
            if let Ok(full_path) = resolve_safe_asset_path(&self.data_dir, &v.file_rel_path) {
                out.push(StoreVisualReference {
                    asset_id: v.asset_id,
                    category: v.category.as_str().to_owned(),
                    variant: v.variant,
                    display_name: v.display_name,
                    caption_template: v.caption_template,
                    tags: v.tags,
                    priority: v.priority,
                    mime_type: v.mime_type,
                    file_path: full_path.to_string_lossy().into_owned(),
                });
            }
        }
        Ok(out)
    }

    /// Read raw verified image bytes for an asset preview (`GET /api/admin/visual-assets/{id}/file`).
    pub fn get_visual_asset_file(&self, asset_id: &str) -> Result<VisualAssetFileBlob, Error> {
        let aid = asset_id.trim();
        if !is_valid_asset_id(aid) {
            return Err(Error::Invalid);
        }
        let row: Option<(String, String)> = {
            let c = self.db.lock().map_err(|_| Error::Unavailable)?;
            db(c.query_row(
                "select mime_type, file_rel_path from visual_reference_assets where asset_id=?1",
                [aid],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional())?
        };
        let Some((mime_type, rel_path)) = row else {
            return Err(Error::Missing);
        };
        let full_path = resolve_safe_asset_path(&self.data_dir, &rel_path)?;
        let bytes = std::fs::read(&full_path).map_err(|_| Error::Missing)?;
        if bytes.is_empty() || bytes.len() > MAX_VISUAL_ASSET_BYTES {
            return Err(Error::Unavailable);
        }
        Ok(VisualAssetFileBlob { mime_type, bytes })
    }

    /// Create a new structured visual reference asset with magic-byte verification (PNG/JPEG/WebP),
    /// 12 MiB cap, SHA-256 checksum, and `0700`/`0600` local file storage.
    pub fn create_visual_asset(
        &self,
        req: &VisualAssetCreateReq,
        now_ms: i64,
    ) -> Result<VisualAssetView, Error> {
        let display_name = sanitize_short_text(&req.display_name, 80);
        if display_name.is_empty() {
            return Err(Error::Invalid);
        }
        let asset_id = match req
            .asset_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(explicit) => {
                if !is_valid_asset_id(explicit) {
                    return Err(Error::Invalid);
                }
                explicit.to_owned()
            }
            None => {
                let raw_uuid = Uuid::new_v4().simple().to_string();
                let short = raw_uuid.get(..12).unwrap_or(&raw_uuid);
                format!("va_{short}")
            }
        };
        let variant = sanitize_variant(&req.variant);
        let caption_template = sanitize_short_text(&req.caption_template, 200);
        let tags = sanitize_tags(&req.tags);
        let priority = req.priority.clamp(-1000, 10_000);

        let bytes = decode_image_base64(&req.image_base64)?;
        let Some(fmt) = sniff_image_format(&bytes) else {
            return Err(Error::Invalid);
        };
        if !matches!(
            fmt,
            ImageFormatKind::Png | ImageFormatKind::Jpeg | ImageFormatKind::Webp
        ) {
            return Err(Error::Invalid);
        }

        let sha256 = sha256_hex(&bytes);
        let mime_type = fmt.mime().to_owned();
        let byte_size = i64::try_from(bytes.len()).map_err(|_| Error::Invalid)?;
        let rel_path = format!("{VISUAL_ASSETS_SUBDIR}/{asset_id}.{}", fmt.ext());

        let assets_dir = self.data_dir.join(VISUAL_ASSETS_SUBDIR);
        ensure_private_dir(&assets_dir)?;
        let abs_path = self.data_dir.join(&rel_path);

        // Verify no duplicate asset_id before writing file to disk.
        {
            let c = self.db.lock().map_err(|_| Error::Unavailable)?;
            let exists: bool = db(c.query_row(
                "select exists(select 1 from visual_reference_assets where asset_id=?1)",
                [&asset_id],
                |r| r.get(0),
            ))?;
            if exists {
                return Err(Error::Conflict);
            }
        }

        std::fs::write(&abs_path, &bytes).map_err(|_| Error::Unavailable)?;
        secure_file(&abs_path);

        let tags_json = serde_json::to_string(&tags).map_err(|_| Error::Invalid)?;
        let write_res = self.write(|tx| {
            db(tx.execute(
                "insert into visual_reference_assets(
                    asset_id, category, variant, display_name, caption_template, tags_json,
                    priority, enabled, sha256, mime_type, byte_size, file_rel_path,
                    created_at_ms, updated_at_ms
                 ) values(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?13)",
                params![
                    asset_id,
                    req.category.as_str(),
                    variant,
                    display_name,
                    caption_template,
                    tags_json,
                    priority,
                    i64::from(req.enabled),
                    sha256,
                    mime_type,
                    byte_size,
                    rel_path,
                    now_ms,
                ],
            ))?;
            decision::append(
                tx,
                json!({
                    "visual_asset_created": {
                        "asset_id": asset_id,
                        "category": req.category.as_str(),
                        "variant": variant,
                        "mime_type": mime_type,
                        "byte_size": byte_size,
                        "at": now_ms,
                    }
                }),
            )?;
            Ok(())
        });

        if let Err(err) = write_res {
            let _ = std::fs::remove_file(&abs_path);
            return Err(err);
        }

        Ok(VisualAssetView {
            asset_id,
            category: req.category,
            variant,
            display_name,
            caption_template,
            tags,
            priority,
            enabled: req.enabled,
            sha256,
            mime_type,
            byte_size,
            file_rel_path: rel_path,
            created_at_ms: now_ms,
            updated_at_ms: now_ms,
        })
    }

    /// Update metadata of an existing visual reference asset.
    pub fn update_visual_asset(
        &self,
        asset_id: &str,
        req: &VisualAssetUpdateReq,
        now_ms: i64,
    ) -> Result<VisualAssetView, Error> {
        let aid = asset_id.trim();
        if !is_valid_asset_id(aid) {
            return Err(Error::Invalid);
        }

        self.write(|tx| {
            let existing: Option<VisualAssetView> = db(tx
                .query_row(
                    "select asset_id, category, variant, display_name, caption_template, tags_json,
                            priority, enabled, sha256, mime_type, byte_size, file_rel_path,
                            created_at_ms, updated_at_ms
                     from visual_reference_assets where asset_id=?1",
                    [aid],
                    parse_asset_view_row,
                )
                .optional())?;
            let Some(mut view) = existing else {
                return Err(Error::Missing);
            };

            if let Some(cat) = req.category {
                view.category = cat;
            }
            if let Some(ref v) = req.variant {
                view.variant = sanitize_variant(v);
            }
            if let Some(ref dn) = req.display_name {
                let clean = sanitize_short_text(dn, 80);
                if clean.is_empty() {
                    return Err(Error::Invalid);
                }
                view.display_name = clean;
            }
            if let Some(ref ct) = req.caption_template {
                view.caption_template = sanitize_short_text(ct, 200);
            }
            if let Some(ref t) = req.tags {
                view.tags = sanitize_tags(t);
            }
            if let Some(p) = req.priority {
                view.priority = p.clamp(-1000, 10_000);
            }
            if let Some(en) = req.enabled {
                view.enabled = en;
            }
            view.updated_at_ms = now_ms;

            let tags_json = serde_json::to_string(&view.tags).map_err(|_| Error::Invalid)?;
            db(tx.execute(
                "update visual_reference_assets
                 set category=?2, variant=?3, display_name=?4, caption_template=?5,
                     tags_json=?6, priority=?7, enabled=?8, updated_at_ms=?9
                 where asset_id=?1",
                params![
                    aid,
                    view.category.as_str(),
                    view.variant,
                    view.display_name,
                    view.caption_template,
                    tags_json,
                    view.priority,
                    i64::from(view.enabled),
                    now_ms,
                ],
            ))?;
            decision::append(
                tx,
                json!({
                    "visual_asset_updated": {
                        "asset_id": aid,
                        "category": view.category.as_str(),
                        "enabled": view.enabled,
                        "priority": view.priority,
                        "at": now_ms,
                    }
                }),
            )?;
            Ok(view)
        })
    }

    /// Delete a visual reference asset record and clean up its local file on disk.
    pub fn delete_visual_asset(&self, asset_id: &str, now_ms: i64) -> Result<Value, Error> {
        let aid = asset_id.trim();
        if !is_valid_asset_id(aid) {
            return Err(Error::Invalid);
        }

        let rel_path: String = self.write(|tx| {
            let existing: Option<String> = db(tx
                .query_row(
                    "select file_rel_path from visual_reference_assets where asset_id=?1",
                    [aid],
                    |r| r.get(0),
                )
                .optional())?;
            let Some(rp) = existing else {
                return Err(Error::Missing);
            };
            db(tx.execute(
                "delete from visual_reference_assets where asset_id=?1",
                [aid],
            ))?;
            decision::append(
                tx,
                json!({
                    "visual_asset_deleted": {
                        "asset_id": aid,
                        "at": now_ms,
                    }
                }),
            )?;
            Ok(rp)
        })?;

        if let Ok(safe_path) = resolve_safe_asset_path(&self.data_dir, &rel_path) {
            let _ = std::fs::remove_file(safe_path);
        }

        Ok(json!({ "ok": true, "asset_id": aid }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TINY_PNG: &[u8] = &[
        0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, b'I', b'H', b'D',
        b'R', 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1F,
        0x15, 0xC4, 0x89, 0x00, 0x00, 0x00, 0x0A, b'I', b'D', b'A', b'T', 0x78, 0x9C, 0x63, 0x00,
        0x01, 0x00, 0x00, 0x05, 0x00, 0x01, 0x0D, 0x0A, 0x2D, 0xB4, 0x00, 0x00, 0x00, 0x00, b'I',
        b'E', b'N', b'D', 0xAE, 0x42, 0x60, 0x82,
    ];

    fn temp_dir(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("silian-m2p2-va-{tag}-{}", uid()));
        let _ = std::fs::create_dir_all(&dir);
        dir
    }

    #[test]
    fn visual_assets_crud_magic_check_and_disk_cleanup() {
        let dir = temp_dir("crud");
        let store = Store::open(&dir).unwrap();

        // Reject invalid non-image payload.
        let bad = store.create_visual_asset(
            &VisualAssetCreateReq {
                asset_id: Some("bad_text".into()),
                category: VisualAssetCategoryDto::Body3view,
                variant: "default".into(),
                display_name: "伪造文件".into(),
                caption_template: String::new(),
                tags: vec![],
                priority: 100,
                enabled: true,
                image_base64: BASE64.encode(b"not a real image file"),
            },
            1_795_000_000_000,
        );
        assert_eq!(bad, Err(Error::Invalid));

        // Create valid PNG asset.
        let created = store
            .create_visual_asset(
                &VisualAssetCreateReq {
                    asset_id: Some("body_ref_1".into()),
                    category: VisualAssetCategoryDto::Body3view,
                    variant: "default".into(),
                    display_name: "全身三视图".into(),
                    caption_template: "全身三视图（体型与基础设定）".into(),
                    tags: vec!["全身".into(), "默认".into()],
                    priority: 120,
                    enabled: true,
                    image_base64: format!("data:image/png;base64,{}", BASE64.encode(TINY_PNG)),
                },
                1_795_000_000_000,
            )
            .unwrap();
        assert_eq!(created.mime_type, "image/png");
        assert_eq!(created.byte_size, TINY_PNG.len() as i64);

        let blob = store.get_visual_asset_file("body_ref_1").unwrap();
        assert_eq!(blob.mime_type, "image/png");
        assert_eq!(blob.bytes, TINY_PNG);

        let enabled_refs = store.list_enabled_visual_references().unwrap();
        assert_eq!(enabled_refs.len(), 1);
        let disk_path = PathBuf::from(&enabled_refs[0].file_path);
        assert!(disk_path.is_file());

        // Update metadata & disable.
        let updated = store
            .update_visual_asset(
                "body_ref_1",
                &VisualAssetUpdateReq {
                    priority: Some(200),
                    enabled: Some(false),
                    ..Default::default()
                },
                1_795_000_005_000,
            )
            .unwrap();
        assert_eq!(updated.priority, 200);
        assert!(!updated.enabled);
        assert!(store.list_enabled_visual_references().unwrap().is_empty());

        // Delete cleans up both DB row and disk file.
        store
            .delete_visual_asset("body_ref_1", 1_795_000_010_000)
            .unwrap();
        assert!(!disk_path.exists());
        assert_eq!(
            store.get_visual_asset_file("body_ref_1"),
            Err(Error::Missing)
        );

        let _ = std::fs::remove_dir_all(dir);
    }
}
