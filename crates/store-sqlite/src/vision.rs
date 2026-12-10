//! Phase 4 (`vision-media`, v13) persistence: `vision_config`, `media_assets` (D1-scoped cache),
//! `message_media`, `vision_audits`, same-domain `memory_sources(kind='media')` binding, and
//! recall/forget cascading cleanup.

use super::*;
use serde_json::{Value, json};
use silian_kernel::{
    CachedMediaAsset, MediaResolutionRecord, MediaResolutionStatus, TurnMediaItem, TurnView,
    VisionAnalysis,
};
use silian_memory::dhash_from_hex;

fn load_vision_config_from_conn(c: &Connection) -> Result<(VisionConfig, i64, String), Error> {
    let row: Option<(String, i64, String)> = db(c
        .query_row(
            "select config_json, updated_at, updated_by from vision_config where id=1",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional())?;
    if let Some((raw, updated_at, updated_by)) = row
        && let Ok(cfg) = serde_json::from_str::<VisionConfig>(&raw)
        && cfg.validate().is_ok()
    {
        return Ok((cfg, updated_at, updated_by));
    }
    Ok((VisionConfig::default(), 0, "default".to_owned()))
}

pub(super) fn load_vision_config_in_tx(
    tx: &Transaction,
) -> Result<(VisionConfig, i64, String), Error> {
    load_vision_config_from_conn(tx)
}

fn parse_cached_asset_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<Option<CachedMediaAsset>> {
    let caption: Option<String> = r.get(10)?;
    let Some(caption) = caption.filter(|s| !s.trim().is_empty()) else {
        return Ok(None);
    };
    let ocr_text: Option<String> = r.get(11)?;
    let tags_raw: String = r.get(12)?;
    let tags: Vec<String> = serde_json::from_str(&tags_raw).unwrap_or_default();
    let mood: Option<String> = r.get(13)?;
    let dhash_raw: Option<String> = r.get(3)?;
    let dhash = dhash_raw.as_deref().and_then(dhash_from_hex);
    let byte_size_i: i64 = r.get(6)?;
    let width_i: Option<i64> = r.get(7)?;
    let height_i: Option<i64> = r.get(8)?;
    let is_sticker_i: i64 = r.get(9)?;
    Ok(Some(CachedMediaAsset {
        asset_id: r.get(0)?,
        cache_scope: r.get(1)?,
        sha256: r.get(2)?,
        dhash,
        md5: r.get(4)?,
        mime: r.get(5)?,
        byte_size: usize::try_from(byte_size_i).unwrap_or(0),
        width: width_i.and_then(|v| u32::try_from(v).ok()),
        height: height_i.and_then(|v| u32::try_from(v).ok()),
        is_sticker: is_sticker_i != 0,
        analysis: VisionAnalysis {
            caption,
            ocr_text,
            tags,
            mood,
        },
        provider_id: r.get(14)?,
        model: r.get(15)?,
        last_hit_at: r.get(16)?,
    }))
}

pub(super) const GROUP_HISTORY_MEDIA_BACKFILL_WINDOW_MS: i64 = 30 * 60 * 1000;
pub(super) const GROUP_HISTORY_MEDIA_BACKFILL_EVENTS_LIMIT: i64 = 10;

pub(super) fn resolve_message_media_label_in_tx(
    tx: &Transaction,
    message_id: &str,
    include_unresolved_placeholder: bool,
) -> Result<Option<String>, Error> {
    let mut stmt = db(tx.prepare(
        "select mm.status, ma.status, ma.caption
         from message_media mm
         left join media_assets ma on ma.asset_id = mm.asset_id
         where mm.message_id = ?1 and mm.status != 'deleted'
         order by mm.segment_index asc",
    ))?;
    let rows: Vec<(String, Option<String>, Option<String>)> =
        db(db(stmt.query_map([message_id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))))?.collect())?;
    if rows.is_empty() {
        return Ok(None);
    }
    let mut captions: Vec<String> = Vec::new();
    let mut has_failed = false;
    let mut has_pending = false;
    for (mm_status, ma_status, caption_opt) in &rows {
        if mm_status == "ready"
            && ma_status.as_deref() == Some("ready")
            && let Some(cap) = caption_opt
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
        {
            captions.push(cap.to_owned());
        } else if mm_status == "failed" || mm_status == "denied_private" {
            has_failed = true;
        } else if mm_status == "pending" {
            has_pending = true;
        }
    }
    if !captions.is_empty() {
        let mut label = format!("[图片] {}", captions.join("；"));
        if include_unresolved_placeholder {
            if has_failed {
                label.push_str(" [图片(未能查看)]");
            } else if has_pending {
                label.push_str(" [图片(未查看)]");
            }
        }
        return Ok(Some(label));
    }
    if include_unresolved_placeholder {
        return Ok(Some(if has_failed {
            "[图片(未能查看)]".to_owned()
        } else {
            "[图片(未查看)]".to_owned()
        }));
    }
    Ok(None)
}

pub(super) fn combine_body_and_media_label(body: &str, media_label: Option<&str>) -> String {
    let label_opt = media_label.map(str::trim).filter(|s| !s.is_empty());
    match (body.trim().is_empty(), label_opt) {
        (true, None) => String::new(),
        (true, Some(label)) => label.to_owned(),
        (false, None) => body.to_owned(),
        (false, Some(label)) => {
            if body.contains('\n') {
                format!("{body}\n{label}")
            } else {
                format!("{body} {label}")
            }
        }
    }
}

fn map_turn_media_row(
    r: &rusqlite::Row<'_>,
    is_history_backfill: bool,
) -> rusqlite::Result<TurnMediaItem> {
    let sub_i: i64 = r.get(11)?;
    Ok(TurnMediaItem {
        media_id: r.get(0)?,
        input_id: r.get(1)?,
        message_id: r.get(2)?,
        sender_actor: r.get(3)?,
        instance: r.get(4)?,
        segment_index: r.get(5)?,
        file_ref: r.get(6)?,
        md5: r.get(7)?,
        media_ref: r.get(8)?,
        url: r.get(9)?,
        local_path: r.get(10)?,
        sub_type: u8::try_from(sub_i).unwrap_or(0),
        accompanying_text: r.get(12)?,
        is_history_backfill,
    })
}

pub(super) fn load_turn_pending_media_in_tx(
    tx: &Transaction,
    turn_id: &str,
    audience: &str,
    conv_kind: &str,
    now: i64,
) -> Result<Vec<TurnMediaItem>, Error> {
    let mut out = Vec::new();
    let mut seen: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();

    // 1. Current turn inputs always take top priority (`is_history_backfill = false`).
    {
        let mut stmt = db(tx.prepare(
            "select mm.media_id, mm.input_id, mm.message_id,
                    case when b.person is not null and b.person not like 'person:%' then b.person else i.actor end,
                    i.instance, mm.segment_index, mm.file_ref, mm.md5, mm.media_ref, mm.url,
                    mm.local_path, mm.sub_type, i.payload
             from turn_inputs ti
             join inbox i on i.input_id = ti.input
             join message_media mm on mm.input_id = ti.input
             left join memory_bindings b on b.actor = i.actor
             where ti.turn = ?1 and mm.status = 'pending'
             order by ti.position asc, mm.segment_index asc",
        ))?;
        let rows = db(stmt.query_map([turn_id], |r| map_turn_media_row(r, false)))?;
        for row in rows {
            let item = db(row)?;
            if seen.insert(item.media_id.clone()) {
                out.push(item);
            }
        }
    }

    let (vision_cfg, _, _) = load_vision_config_in_tx(tx)?;
    if !vision_cfg.enabled {
        return Ok(out);
    }

    // 2. Explicitly reply-quoted messages carrying pending media in the same conversation.
    {
        let mut stmt = db(tx.prepare(
            "select mm.media_id, mm.input_id, mm.message_id,
                    case when b.person is not null and b.person not like 'person:%' then b.person else i.actor end,
                    i.instance, mm.segment_index, mm.file_ref, mm.md5, mm.media_ref, mm.url,
                    mm.local_path, mm.sub_type, i.payload
             from turn_inputs ti
             join events src_e on src_e.input_id = ti.input and src_e.kind = 'user_message'
             join message_replies mr on mr.message_id = src_e.message_id
             join events tgt_e on tgt_e.message_id = mr.target_message_id and tgt_e.conversation = ?2
             join message_media mm on mm.message_id = tgt_e.message_id
             join inbox i on i.input_id = mm.input_id
             left join platform_messages pm on pm.message_id = tgt_e.message_id
             left join memory_bindings b on b.actor = i.actor
             where ti.turn = ?1
               and mm.status = 'pending'
               and pm.recalled_at is null
               and not exists(
                   select m.actor from members m
                   where m.conversation = ?2 and m.since <= ?3 and (m.until is null or m.until > ?3)
                   except select r.actor from event_readers r where r.message_id = tgt_e.message_id
               )
             order by ti.position asc, mm.segment_index asc",
        ))?;
        let rows = db(stmt.query_map(params![turn_id, audience, now], |r| {
            map_turn_media_row(r, true)
        }))?;
        for row in rows {
            let item = db(row)?;
            if seen.insert(item.media_id.clone()) {
                out.push(item);
            }
        }
    }

    // 3. Group recent-history backfill: resolve recent pending group images within the
    //    visible thread window (last 10 visible events, <= 30 min, after user_reset, unrecalled).
    if conv_kind == "group" {
        let min_occurred_at = now.saturating_sub(GROUP_HISTORY_MEDIA_BACKFILL_WINDOW_MS);
        let mut stmt = db(tx.prepare(
            "with recent_events as (
                 select e.message_id, e.seq, e.kind, e.occurred_at
                 from events e
                 left join inbox i on i.input_id = e.input_id
                 left join platform_messages pm on pm.message_id = e.message_id
                 where e.conversation = ?1
                   and e.kind in ('user_message', 'assistant_message')
                   and pm.recalled_at is null
                   and (
                       i.disposition is null
                       or i.disposition not in ('skipped', 'filtered')
                       or (
                           coalesce(i.disposition, '') != 'filtered'
                           and length(trim(e.body)) = 0
                           and exists(
                               select 1 from message_media mm2
                               where mm2.message_id = e.message_id
                                 and mm2.status != 'deleted'
                           )
                       )
                   )
                   and e.body not like '[debug] %'
                   and not exists(
                       select 1 from inbox di
                       where di.input_id = e.input_id
                         and (
                             trim(di.payload) = '/debug' or ltrim(di.payload) like '/debug %'
                             or trim(di.payload) = '/reset' or ltrim(di.payload) like '/reset %'
                             or trim(di.payload) = '/重置' or ltrim(di.payload) like '/重置 %'
                             or trim(di.payload) = '/life' or ltrim(di.payload) like '/life %'
                             or trim(di.payload) = '/生活' or ltrim(di.payload) like '/生活 %'
                         )
                   )
                   and e.seq > coalesce(
                       (
                           select max(hc.anchor_seq) from history_checkpoints hc
                           where hc.conversation = ?1 and hc.status = 'anchored'
                             and hc.reason in ('user_reset', 'provider_content_filter')
                       ),
                       0
                   )
                   and not exists(
                       select m.actor from members m
                       where m.conversation = ?1 and m.since <= ?2 and (m.until is null or m.until > ?2)
                       except select r.actor from event_readers r where r.message_id = e.message_id
                   )
                 order by e.seq desc
                 limit ?3
             )
             select mm.media_id, mm.input_id, mm.message_id,
                    case when b.person is not null and b.person not like 'person:%' then b.person else i.actor end,
                    i.instance, mm.segment_index, mm.file_ref, mm.md5, mm.media_ref, mm.url,
                    mm.local_path, mm.sub_type, i.payload
             from recent_events re
             join message_media mm on mm.message_id = re.message_id
             join inbox i on i.input_id = mm.input_id
             left join memory_bindings b on b.actor = i.actor
             where re.kind = 'user_message'
               and re.occurred_at >= ?4
               and mm.status = 'pending'
               and mm.input_id not in (select input from turn_inputs where turn = ?5)
             order by re.seq desc, mm.segment_index asc",
        ))?;
        let rows = db(stmt.query_map(
            params![
                audience,
                now,
                GROUP_HISTORY_MEDIA_BACKFILL_EVENTS_LIMIT,
                min_occurred_at,
                turn_id
            ],
            |r| map_turn_media_row(r, true),
        ))?;
        for row in rows {
            let item = db(row)?;
            if seen.insert(item.media_id.clone()) {
                out.push(item);
            }
        }
    }

    Ok(out)
}

pub(super) fn record_media_resolution_in_tx(
    tx: &Transaction,
    writer_term: i64,
    v: &TurnView,
    rec: &MediaResolutionRecord,
) -> Result<(), Error> {
    if writer_term != v.term {
        return Err(Error::Conflict);
    }
    // Re-check turn open + writer_term + input not recalled before persisting any memory or cache.
    let valid_turn: bool = db(tx.query_row(
        "select exists(
            select 1 from turns t
            where t.id=?1 and t.attempt=?2 and t.state='open'
              and (select writer_term from metadata)=?3
         )",
        params![v.turn, v.attempt, v.term],
        |r| r.get(0),
    ))?;
    if !valid_turn {
        return Err(Error::Conflict);
    }
    let recalled: bool = db(tx.query_row(
        "select exists(select 1 from platform_messages where input_id=?1 and recalled_at is not null)",
        [&rec.input_id],
        |r| r.get(0),
    ))?;
    if recalled {
        return Err(Error::Conflict);
    }

    let mut final_asset_id: Option<String> = rec.existing_asset_id.clone();

    if let Some(ref existing_id) = rec.existing_asset_id {
        db(tx.execute(
            "update media_assets set hit_count=hit_count+1, last_hit_at=?1, md5=coalesce(md5,?2)
             where asset_id=?3",
            params![rec.now_ms, rec.md5, existing_id],
        ))?;
    } else if matches!(rec.status, MediaResolutionStatus::Ok)
        && let (Some(sha256), Some(analysis)) = (&rec.sha256, &rec.analysis)
    {
        let existing_same: Option<String> = db(tx
            .query_row(
                "select asset_id from media_assets where cache_scope=?1 and sha256=?2",
                params![rec.cache_scope, sha256],
                |r| r.get(0),
            )
            .optional())?;
        let tags_json = serde_json::to_string(&analysis.tags).unwrap_or_else(|_| "[]".to_owned());
        let mime = rec.mime.as_deref().unwrap_or("application/octet-stream");
        let byte_size = i64::try_from(rec.byte_size).unwrap_or(0);
        let width = rec.width.map(i64::from);
        let height = rec.height.map(i64::from);
        let is_sticker = i64::from(rec.is_sticker);
        if let Some(aid) = existing_same {
            db(tx.execute(
                "update media_assets
                 set dhash=coalesce(?1,dhash), md5=coalesce(?2,md5), mime=?3, byte_size=?4,
                     width=coalesce(?5,width), height=coalesce(?6,height), is_sticker=?7,
                     status='ready', caption=?8, ocr_text=?9, tags_json=?10, mood=?11,
                     provider_id=?12, model=?13, hit_count=hit_count+1, last_hit_at=?14
                 where asset_id=?15",
                params![
                    rec.dhash_hex,
                    rec.md5,
                    mime,
                    byte_size,
                    width,
                    height,
                    is_sticker,
                    analysis.caption,
                    analysis.ocr_text,
                    tags_json,
                    analysis.mood,
                    rec.provider_id,
                    rec.model,
                    rec.now_ms,
                    aid
                ],
            ))?;
            final_asset_id = Some(aid);
        } else {
            let aid = format!("ma:{}", uid());
            db(tx.execute(
                "insert into media_assets(
                    asset_id,cache_scope,sha256,dhash,md5,mime,byte_size,width,height,
                    is_sticker,status,caption,ocr_text,tags_json,mood,provider_id,model,
                    hit_count,created_at,last_hit_at
                 ) values(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,'ready',?11,?12,?13,?14,?15,?16,0,?17,?17)",
                params![
                    aid,
                    rec.cache_scope,
                    sha256,
                    rec.dhash_hex,
                    rec.md5,
                    mime,
                    byte_size,
                    width,
                    height,
                    is_sticker,
                    analysis.caption,
                    analysis.ocr_text,
                    tags_json,
                    analysis.mood,
                    rec.provider_id,
                    rec.model,
                    rec.now_ms
                ],
            ))?;
            final_asset_id = Some(aid);
        }
    }

    let mm_status = match rec.status {
        MediaResolutionStatus::Ok | MediaResolutionStatus::CacheHit => "ready",
        MediaResolutionStatus::DeniedPrivate => "denied_private",
        _ => "failed",
    };

    let mut memory_source_id: Option<String> = None;
    if matches!(
        rec.status,
        MediaResolutionStatus::Ok | MediaResolutionStatus::CacheHit
    ) && rec.persist_memory
        && let Some(ref mem_text) = rec.memory_text
        && !mem_text.trim().is_empty()
    {
        let scope = if v.kind == "private" {
            "private"
        } else {
            "group"
        };
        let person_opt: Option<&str> = if v.kind == "private" {
            v.bound_person.as_deref()
        } else {
            None
        };
        let speaker_actor: String = db(tx
            .query_row(
                "select actor from inbox where input_id=?1",
                [&rec.input_id],
                |r| r.get(0),
            )
            .optional())?
        .unwrap_or_else(|| rec.sender_actor.clone());

        db(tx.execute(
            "insert or replace into memory_sources(
                instance,kind,id,rev,scope,room,speaker,person,known_at,state,text
             ) values(?1,'media',?2,1,?3,?4,?5,?6,?7,'active',?8)",
            params![
                rec.instance,
                rec.media_id,
                scope,
                v.audience,
                speaker_actor,
                person_opt,
                rec.now_ms,
                mem_text
            ],
        ))?;
        db(tx.execute(
            "insert or replace into memory_revisions(
                instance,kind,id,rev,text,basis_input,occurred_at
             ) values(?1,'media',?2,1,?3,?4,?5)",
            params![
                rec.instance,
                rec.media_id,
                mem_text,
                rec.input_id,
                rec.now_ms
            ],
        ))?;
        // v9.sql CHECK constraint requires atom_type in
        // ('episodic','factual','relational','preference','planned','summary','unknown').
        db(tx.execute(
            "insert or replace into memory_meta(
                instance,kind,id,atom_type,importance_bp,status,pinned,
                last_accessed_at,reinforcement_count
             ) values(?1,'media',?2,'episodic',5500,'active',0,?3,0)",
            params![rec.instance, rec.media_id, rec.now_ms],
        ))?;
        let parent_rev: Option<i64> = db(tx
            .query_row(
                "select rev from memory_sources
                 where instance=?1 and kind='message' and id=?2 and state='active'",
                params![rec.instance, rec.message_id],
                |r| r.get(0),
            )
            .optional())?;
        if let Some(leaf_rev) = parent_rev {
            db(tx.execute(
                "insert or ignore into memory_supports(
                    instance,kind,id,rev,leaf_instance,leaf_kind,leaf_id,leaf_rev
                 ) values(?1,'media',?2,1,?1,'message',?3,?4)",
                params![rec.instance, rec.media_id, rec.message_id, leaf_rev],
            ))?;
        }
        if scope == "private" {
            let disc_person = person_opt.filter(|s| !s.trim().is_empty()).unwrap_or(
                if !v.primary_person.is_empty() {
                    v.primary_person.as_str()
                } else {
                    speaker_actor.as_str()
                },
            );
            db(tx.execute(
                "insert or replace into memory_disclosure(
                    instance,kind,id,person_id,disclosure_level,category,classified_by,updated_at
                 ) values(?1,'media',?2,?3,'private_strict','general','system',?4)",
                params![rec.instance, rec.media_id, disc_person, rec.now_ms],
            ))?;
        }
        super::memory_infra::sync_memory_fts_in_tx(
            tx,
            &rec.instance,
            "media",
            &rec.media_id,
            mem_text,
        )?;
        memory_source_id = Some(rec.media_id.clone());
    }

    db(tx.execute(
        "update message_media
         set asset_id=coalesce(?1,asset_id),
             cache_hit=?2,
             dhash_distance=?3,
             status=?4,
             error_detail=?5,
             memory_source_id=coalesce(?6,memory_source_id),
             updated_at=?7
         where media_id=?8",
        params![
            final_asset_id,
            rec.cache_hit.as_str(),
            rec.dhash_distance.map(i64::from),
            mm_status,
            rec.reason,
            memory_source_id,
            rec.now_ms,
            rec.media_id
        ],
    ))?;

    let person_id = if !v.primary_person.is_empty() {
        v.primary_person.as_str()
    } else if let Some(bp) = &v.bound_person {
        bp.as_str()
    } else {
        "unknown"
    };
    let audit_id = format!("va:{}", uid());
    db(tx.execute(
        "insert into vision_audits(
            audit_id,turn,attempt,conversation,audience_kind,person_id,media_id,asset_id,
            cache_hit,dhash_distance,status,provider_id,model,http_status,byte_size,
            elapsed_ms,reason,created_at
         ) values(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18)",
        params![
            audit_id,
            v.turn,
            v.attempt,
            v.audience,
            v.kind,
            person_id,
            rec.media_id,
            final_asset_id,
            rec.cache_hit.as_str(),
            rec.dhash_distance.map(i64::from),
            rec.status.as_str(),
            rec.provider_id,
            rec.model,
            rec.http_status.map(i64::from),
            i64::try_from(rec.byte_size).unwrap_or(0),
            rec.elapsed_ms,
            rec.reason,
            rec.now_ms
        ],
    ))?;

    Ok(())
}

/// Cascade-delete media links, same-domain `memory_sources(kind='media')`, and orphaned private
/// `media_assets` captions when a message is recalled or forgotten.
pub(super) fn cascade_delete_media_for_message_in_tx(
    tx: &Transaction,
    instance: &str,
    message_id: &str,
    now: i64,
) -> Result<(), Error> {
    let mut stmt = db(tx.prepare(
        "select media_id, asset_id, conversation from message_media where message_id=?1",
    ))?;
    let rows: Vec<(String, Option<String>, String)> =
        db(db(stmt.query_map([message_id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))))?.collect())?;
    drop(stmt);

    for (media_id, asset_id_opt, conv) in rows {
        db(tx.execute(
            "update message_media set status='deleted', updated_at=?1 where media_id=?2",
            params![now, media_id],
        ))?;
        let updated = db(tx.execute(
            "update memory_sources set rev=rev+1, state='deleted', text=null
             where instance=?1 and kind='media' and id=?2 and state='active'",
            params![instance, media_id],
        ))?;
        if updated > 0 {
            db(tx.execute(
                "update memory_revisions set text=null where instance=?1 and kind='media' and id=?2",
                params![instance, media_id],
            ))?;
            super::memory_infra::cleanup_forgotten_source_derived_in_tx(
                tx, instance, "media", &media_id,
            )?;
            db(tx.execute(
                "insert into memory_delete_watermarks values(?1,1)
                 on conflict(domain) do update set watermark=watermark+1",
                [format!("room:{conv}")],
            ))?;
        }
        if let Some(asset_id) = asset_id_opt {
            scrub_orphaned_private_asset_in_tx(tx, &asset_id)?;
        }
    }
    Ok(())
}

/// Cascade-clean `message_media` and orphaned private `media_assets` when a `kind='media'`
/// or `kind='message'` source is forgotten via `/记忆 遗忘`, `/lmem forget-scope`, or Admin API.
pub(super) fn cascade_delete_media_for_source_in_tx(
    tx: &Transaction,
    instance: &str,
    kind: &str,
    id: &str,
    now: i64,
) -> Result<(), Error> {
    if kind == "message" {
        return cascade_delete_media_for_message_in_tx(tx, instance, id, now);
    }
    if kind != "media" {
        return Ok(());
    }
    let asset_id_opt: Option<String> = db(tx
        .query_row(
            "select asset_id from message_media where media_id=?1",
            [id],
            |r| r.get(0),
        )
        .optional())?
    .flatten();
    db(tx.execute(
        "update message_media set status='deleted', updated_at=?1 where media_id=?2",
        params![now, id],
    ))?;
    if let Some(asset_id) = asset_id_opt {
        scrub_orphaned_private_asset_in_tx(tx, &asset_id)?;
    }
    Ok(())
}

fn scrub_orphaned_private_asset_in_tx(tx: &Transaction, asset_id: &str) -> Result<(), Error> {
    let is_private: bool = db(tx
        .query_row(
            "select cache_scope like 'private:%' from media_assets where asset_id=?1",
            [asset_id],
            |r| r.get(0),
        )
        .optional())?
    .unwrap_or(false);
    if !is_private {
        return Ok(());
    }
    let still_referenced: bool = db(tx.query_row(
        "select exists(select 1 from message_media where asset_id=?1 and status<>'deleted')",
        [asset_id],
        |r| r.get(0),
    ))?;
    if !still_referenced {
        db(tx.execute(
            "update media_assets
             set status='deleted', caption=null, ocr_text=null, tags_json='[]', mood=null
             where asset_id=?1",
            [asset_id],
        ))?;
    }
    Ok(())
}

impl Store {
    pub fn sync_vision_from_config(&self, cfg: &VisionConfig, now: i64) -> Result<(), Error> {
        cfg.validate().map_err(|_| Error::Invalid)?;
        self.write(|tx| {
            let existing: Option<(String, String)> = db(tx
                .query_row(
                    "select config_json, updated_by from vision_config where id=1",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional())?;
            if let Some((raw, updated_by)) = existing
                && updated_by == "admin"
                && let Ok(mut saved) = serde_json::from_str::<VisionConfig>(&raw)
            {
                // Preserve admin hot-tuned values while enforcing startup-only security roots/flags.
                saved.allowed_local_roots = cfg.allowed_local_roots.clone();
                saved.allow_remote_url_fetch = cfg.allow_remote_url_fetch;
                let merged_json = serde_json::to_string(&saved).map_err(|_| Error::Invalid)?;
                db(tx.execute(
                    "update vision_config set config_json=?1 where id=1",
                    [merged_json],
                ))?;
                return Ok(());
            }
            let raw = serde_json::to_string(cfg).map_err(|_| Error::Invalid)?;
            db(tx.execute(
                "insert into vision_config(id,config_json,updated_at,updated_by)
                 values(1,?1,?2,'config')
                 on conflict(id) do update set config_json=excluded.config_json, updated_at=excluded.updated_at, updated_by='config'",
                params![raw, now],
            ))?;
            Ok(())
        })
    }

    pub fn load_vision_config_value(&self) -> Result<VisionConfig, Error> {
        let c = self.db.lock().map_err(|_| Error::Unavailable)?;
        Ok(load_vision_config_from_conn(&c)?.0)
    }

    pub fn lookup_media_cache_by_md5_impl(
        &self,
        scopes: &[&str],
        md5: &str,
    ) -> Result<Option<CachedMediaAsset>, Error> {
        let c = self.db.lock().map_err(|_| Error::Unavailable)?;
        for scope in scopes {
            let row = db(c
                .query_row(
                    "select asset_id,cache_scope,sha256,dhash,md5,mime,byte_size,width,height,
                            is_sticker,caption,ocr_text,tags_json,mood,provider_id,model,last_hit_at
                     from media_assets
                     where cache_scope=?1 and md5=?2 and status='ready'
                     order by last_hit_at desc
                     limit 1",
                    params![scope, md5],
                    parse_cached_asset_row,
                )
                .optional())?
            .flatten();
            if row.is_some() {
                return Ok(row);
            }
        }
        Ok(None)
    }

    pub fn lookup_media_cache_by_sha256_impl(
        &self,
        scopes: &[&str],
        sha256: &str,
    ) -> Result<Option<CachedMediaAsset>, Error> {
        let c = self.db.lock().map_err(|_| Error::Unavailable)?;
        for scope in scopes {
            let row = db(c
                .query_row(
                    "select asset_id,cache_scope,sha256,dhash,md5,mime,byte_size,width,height,
                            is_sticker,caption,ocr_text,tags_json,mood,provider_id,model,last_hit_at
                     from media_assets
                     where cache_scope=?1 and sha256=?2 and status='ready'
                     limit 1",
                    params![scope, sha256],
                    parse_cached_asset_row,
                )
                .optional())?
            .flatten();
            if row.is_some() {
                return Ok(row);
            }
        }
        Ok(None)
    }

    pub fn lookup_media_cache_dhash_candidates_impl(
        &self,
        scopes: &[&str],
        limit: usize,
    ) -> Result<Vec<CachedMediaAsset>, Error> {
        let c = self.db.lock().map_err(|_| Error::Unavailable)?;
        let cap = i64::try_from(limit.clamp(1, 10_000)).unwrap_or(2_000);
        let mut out = Vec::new();
        for scope in scopes {
            let mut stmt = db(c.prepare(
                "select asset_id,cache_scope,sha256,dhash,md5,mime,byte_size,width,height,
                        is_sticker,caption,ocr_text,tags_json,mood,provider_id,model,last_hit_at
                 from media_assets
                 where cache_scope=?1 and status='ready' and dhash is not null
                 order by last_hit_at desc
                 limit ?2",
            ))?;
            let rows = db(stmt.query_map(params![scope, cap], parse_cached_asset_row))?;
            for row in rows {
                if let Some(asset) = db(row)? {
                    out.push(asset);
                }
            }
        }
        Ok(out)
    }

    pub fn admin_get_vision_overview(&self, runtime_meta: Value) -> Result<Value, Error> {
        let c = self.db.lock().map_err(|_| Error::Unavailable)?;
        let (cfg, updated_at, updated_by) = load_vision_config_from_conn(&c)?;
        let total_assets: i64 = db(c.query_row(
            "select count(*) from media_assets where status='ready'",
            [],
            |r| r.get(0),
        ))?;
        let public_assets: i64 = db(c.query_row(
            "select count(*) from media_assets where status='ready' and cache_scope='public'",
            [],
            |r| r.get(0),
        ))?;
        let private_assets: i64 = db(c.query_row(
            "select count(*) from media_assets where status='ready' and cache_scope like 'private:%'",
            [],
            |r| r.get(0),
        ))?;
        let total_hits: i64 = db(c.query_row(
            "select coalesce(sum(hit_count), 0) from media_assets",
            [],
            |r| r.get(0),
        ))?;
        let exact_hits: i64 = db(c.query_row(
            "select count(*) from vision_audits where cache_hit in ('exact_md5','exact_sha256')",
            [],
            |r| r.get(0),
        ))?;
        let dhash_hits: i64 = db(c.query_row(
            "select count(*) from vision_audits where cache_hit='dhash_similar'",
            [],
            |r| r.get(0),
        ))?;
        Ok(json!({
            "config": cfg,
            "updated_at": updated_at,
            "updated_by": updated_by,
            "runtime": runtime_meta,
            "stats": {
                "total_assets": total_assets,
                "public_assets": public_assets,
                "private_assets": private_assets,
                "total_hits": total_hits,
                "exact_hits": exact_hits,
                "dhash_hits": dhash_hits,
            }
        }))
    }

    pub fn admin_update_vision_config(
        &self,
        req: &VisionConfig,
        locked_local_roots: &[String],
        locked_allow_remote: bool,
        runtime_meta: Value,
        now: i64,
    ) -> Result<Value, Error> {
        req.validate().map_err(|_| Error::Invalid)?;
        // Anti-LFI / anti-SSRF hard lock: startup-only local roots & remote URL fetch cannot be changed via WebUI.
        if req.allowed_local_roots != locked_local_roots
            || req.allow_remote_url_fetch != locked_allow_remote
        {
            return Err(Error::Invalid);
        }
        let raw = serde_json::to_string(req).map_err(|_| Error::Invalid)?;
        self.write(|tx| {
            db(tx.execute(
                "insert into vision_config(id,config_json,updated_at,updated_by)
                 values(1,?1,?2,'admin')
                 on conflict(id) do update set config_json=excluded.config_json, updated_at=excluded.updated_at, updated_by='admin'",
                params![raw, now],
            ))?;
            super::decision::append(
                tx,
                json!({
                    "admin_vision_config_updated": {
                        "enabled": req.enabled,
                        "dhash_enabled": req.dhash_enabled,
                        "dhash_max_distance": req.dhash_max_distance,
                        "global_hourly_limit": req.global_hourly_limit,
                        "at": now,
                    }
                }),
            )?;
            Ok(())
        })?;
        self.admin_get_vision_overview(runtime_meta)
    }

    pub fn admin_vision_assets(&self, query: &AdminVisionAssetsQuery) -> Result<Value, Error> {
        let limit = query.limit.unwrap_or(50).clamp(1, 200) as i64;
        let scope_filter = query
            .cache_scope
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let status_filter = query
            .status
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let c = self.db.lock().map_err(|_| Error::Unavailable)?;
        let mut stmt = db(c.prepare(
            "select asset_id,cache_scope,substr(sha256,1,16),dhash,mime,byte_size,width,height,
                    is_sticker,status,caption,tags_json,mood,provider_id,model,hit_count,
                    created_at,last_hit_at
             from media_assets
             where (?1 is null
                    or (?1='private' and cache_scope like 'private:%')
                    or cache_scope=?1)
               and (?2 is null or status=?2)
             order by last_hit_at desc, rowid desc
             limit ?3",
        ))?;
        let rows = db(
            stmt.query_map(params![scope_filter, status_filter, limit], |r| {
                let tags_raw: String = r.get(11)?;
                let tags: Value = serde_json::from_str(&tags_raw).unwrap_or_else(|_| json!([]));
                Ok(json!({
                    "asset_id": r.get::<_, String>(0)?,
                    "cache_scope": r.get::<_, String>(1)?,
                    "sha256_prefix": r.get::<_, String>(2)?,
                    "dhash": r.get::<_, Option<String>>(3)?,
                    "mime": r.get::<_, String>(4)?,
                    "byte_size": r.get::<_, i64>(5)?,
                    "width": r.get::<_, Option<i64>>(6)?,
                    "height": r.get::<_, Option<i64>>(7)?,
                    "is_sticker": r.get::<_, i64>(8)? != 0,
                    "status": r.get::<_, String>(9)?,
                    "caption": r.get::<_, Option<String>>(10)?,
                    "tags": tags,
                    "mood": r.get::<_, Option<String>>(12)?,
                    "provider_id": r.get::<_, Option<String>>(13)?,
                    "model": r.get::<_, Option<String>>(14)?,
                    "hit_count": r.get::<_, i64>(15)?,
                    "created_at": r.get::<_, i64>(16)?,
                    "last_hit_at": r.get::<_, i64>(17)?,
                }))
            }),
        )?;
        let mut items = Vec::new();
        for row in rows {
            items.push(db(row)?);
        }
        Ok(json!({ "assets": items }))
    }

    pub fn admin_delete_vision_asset(&self, asset_id: &str, now: i64) -> Result<Value, Error> {
        let aid = asset_id.trim();
        if aid.is_empty() {
            return Err(Error::Invalid);
        }
        let deleted_memories = self.write(|tx| {
            let exists: bool = db(tx.query_row(
                "select exists(select 1 from media_assets where asset_id=?1)",
                [aid],
                |r| r.get(0),
            ))?;
            if !exists {
                return Err(Error::Missing);
            }
            db(tx.execute(
                "update media_assets
                 set status='deleted', caption=null, ocr_text=null, tags_json='[]', mood=null
                 where asset_id=?1",
                [aid],
            ))?;
            let mut stmt = db(tx.prepare(
                "select mm.media_id, i.instance, mm.conversation
                 from message_media mm
                 join inbox i on i.input_id = mm.input_id
                 where mm.asset_id=?1",
            ))?;
            let links: Vec<(String, String, String)> = db(db(
                stmt.query_map([aid], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            )?
            .collect())?;
            drop(stmt);

            let mut mem_deleted = 0usize;
            for (media_id, inst, conv) in links {
                db(tx.execute(
                    "update message_media set status='deleted', updated_at=?1 where media_id=?2",
                    params![now, media_id],
                ))?;
                let u = db(tx.execute(
                    "update memory_sources set rev=rev+1, state='deleted', text=null
                     where instance=?1 and kind='media' and id=?2 and state='active'",
                    params![inst, media_id],
                ))?;
                if u > 0 {
                    mem_deleted += 1;
                    db(tx.execute(
                        "update memory_revisions set text=null
                         where instance=?1 and kind='media' and id=?2",
                        params![inst, media_id],
                    ))?;
                    super::memory_infra::cleanup_forgotten_source_derived_in_tx(
                        tx, &inst, "media", &media_id,
                    )?;
                    db(tx.execute(
                        "insert into memory_delete_watermarks values(?1,1)
                         on conflict(domain) do update set watermark=watermark+1",
                        [format!("room:{conv}")],
                    ))?;
                }
            }
            Ok(mem_deleted)
        })?;
        self.invalidate_cache();
        Ok(json!({
            "deleted": true,
            "asset_id": aid,
            "deleted_media_memories": deleted_memories,
        }))
    }

    pub fn admin_vision_audits(&self, query: &AdminVisionAuditsQuery) -> Result<Value, Error> {
        let limit = query.limit.unwrap_or(50).clamp(1, 200) as i64;
        let status = query
            .status
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let cache_hit = query
            .cache_hit
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let c = self.db.lock().map_err(|_| Error::Unavailable)?;
        let mut stmt = db(c.prepare(
            "select audit_id,turn,attempt,conversation,audience_kind,person_id,
                    media_id,asset_id,cache_hit,dhash_distance,status,provider_id,
                    model,http_status,byte_size,elapsed_ms,reason,created_at
             from vision_audits
             where (?1 is null or status=?1)
               and (?2 is null or cache_hit=?2)
             order by created_at desc, rowid desc
             limit ?3",
        ))?;
        let rows = db(stmt.query_map(params![status, cache_hit, limit], |r| {
            Ok(json!({
                "audit_id": r.get::<_, String>(0)?,
                "turn": r.get::<_, String>(1)?,
                "attempt": r.get::<_, i64>(2)?,
                "conversation": r.get::<_, String>(3)?,
                "audience_kind": r.get::<_, String>(4)?,
                "person_id": r.get::<_, String>(5)?,
                "media_id": r.get::<_, String>(6)?,
                "asset_id": r.get::<_, Option<String>>(7)?,
                "cache_hit": r.get::<_, String>(8)?,
                "dhash_distance": r.get::<_, Option<i64>>(9)?,
                "status": r.get::<_, String>(10)?,
                "provider_id": r.get::<_, Option<String>>(11)?,
                "model": r.get::<_, Option<String>>(12)?,
                "http_status": r.get::<_, Option<i64>>(13)?,
                "byte_size": r.get::<_, i64>(14)?,
                "elapsed_ms": r.get::<_, i64>(15)?,
                "reason": r.get::<_, Option<String>>(16)?,
                "created_at": r.get::<_, i64>(17)?,
            }))
        }))?;
        let mut items = Vec::new();
        for row in rows {
            items.push(db(row)?);
        }
        Ok(json!({ "audits": items }))
    }

    /// Read-only lookup of recent non-deleted inbound media within a SINGLE conversation,
    /// joining `v13` `media_assets` Vision metadata when available.
    pub fn recent_conversation_media_for_plugin(
        &self,
        conversation: &str,
        limit: usize,
    ) -> Result<Vec<RecentConversationMediaRow>, Error> {
        let conv = conversation.trim();
        if conv.is_empty() {
            return Err(Error::Invalid);
        }
        let cap = i64::try_from(limit.clamp(1, 20)).unwrap_or(5);
        let c = self.db.lock().map_err(|_| Error::Unavailable)?;
        let mut stmt = db(c.prepare(
            "select mm.media_id, mm.message_id, mm.conversation,
                    coalesce(conv.kind, 'private'),
                    mm.local_path, ma.sha256, ma.dhash, ma.mime,
                    case when coalesce(ma.is_sticker, 0) <> 0 or mm.sub_type <> 0 then 1 else 0 end,
                    ma.caption, ma.ocr_text, coalesce(ma.tags_json, '[]'), ma.mood, mm.created_at
             from message_media mm
             left join media_assets ma on ma.asset_id = mm.asset_id and ma.status = 'ready'
             left join conversations conv on conv.id = mm.conversation
             where mm.conversation = ?1
               and mm.status <> 'deleted'
             order by mm.created_at desc, mm.rowid desc
             limit ?2",
        ))?;
        let rows = db(stmt.query_map(params![conv, cap], |r| {
            let tags_raw: String = r.get(11)?;
            let tags: Vec<String> = serde_json::from_str(&tags_raw).unwrap_or_default();
            Ok(RecentConversationMediaRow {
                media_id: r.get(0)?,
                message_id: r.get(1)?,
                conversation: r.get(2)?,
                audience_kind: r.get(3)?,
                local_path: r.get(4)?,
                sha256: r.get(5)?,
                dhash: r.get(6)?,
                mime: r.get(7)?,
                is_sticker: r.get::<_, i64>(8)? != 0,
                caption: r.get(9)?,
                ocr_text: r.get(10)?,
                tags,
                mood: r.get(12)?,
                created_at: r.get(13)?,
            })
        }))?;
        let mut out = Vec::new();
        for row in rows {
            out.push(db(row)?);
        }
        Ok(out)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RecentConversationMediaRow {
    pub media_id: String,
    pub message_id: String,
    pub conversation: String,
    pub audience_kind: String,
    pub local_path: Option<String>,
    pub sha256: Option<String>,
    pub dhash: Option<String>,
    pub mime: Option<String>,
    pub is_sticker: bool,
    pub caption: Option<String>,
    pub ocr_text: Option<String>,
    pub tags: Vec<String>,
    pub mood: Option<String>,
    pub created_at: i64,
}
