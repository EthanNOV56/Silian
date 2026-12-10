//! SQLite v16 storage helpers for outbound rich segments, group member roles,
//! channel group administration config/audits, and social feed config/audits.
//! Strictly persona-neutral and cookie-free.

use super::*;
use serde_json::{Value, json};
use silian_protocol::{
    AdminChannelAdminAuditsQuery, AdminSocialFeedAuditsQuery, ChannelAdminConfig, GroupMemberInfo,
    GroupRole, OutboundSegment, SocialFeedConfig,
};

pub type ConversationRouteTuple = (String, String, String, Option<String>, Option<String>);
pub type SocialFeedDraftContextTuple = (
    Option<silian_world::PersonaContext>,
    Vec<String>,
    Vec<String>,
);

#[derive(Clone, Debug)]
pub struct ChannelAdminAuditEntry {
    pub conversation: String,
    pub group_id: String,
    pub action_kind: String,
    pub via: String,
    pub requester_id: String,
    pub target_id: String,
    pub duration_sec: Option<i64>,
    pub reason: String,
    pub status: String,
    pub created_at: i64,
}

#[derive(Clone, Debug)]
pub struct SocialFeedAuditEntry {
    pub record_id: String,
    pub tid: Option<String>,
    pub trigger_kind: String,
    pub status: String,
    pub content_preview: String,
    pub review_reason: Option<String>,
    pub created_at: i64,
    pub updated_at: i64,
}

#[allow(dead_code)]
pub(super) fn load_outbound_segments_in_tx(
    tx: &Transaction,
    action: &str,
) -> Result<Vec<OutboundSegment>, Error> {
    let raw: Option<String> = db(tx
        .query_row(
            "select segments_json from outbound_segments where action=?1",
            [action],
            |r| r.get(0),
        )
        .optional())?;
    let Some(json_str) = raw else {
        return Ok(Vec::new());
    };
    serde_json::from_str::<Vec<OutboundSegment>>(&json_str).map_err(|_| Error::Invalid)
}

pub(super) fn load_outbound_segments_conn(
    c: &Connection,
    action: &str,
) -> Result<Vec<OutboundSegment>, Error> {
    let raw: Option<String> = db(c
        .query_row(
            "select segments_json from outbound_segments where action=?1",
            [action],
            |r| r.get(0),
        )
        .optional())?;
    let Some(json_str) = raw else {
        return Ok(Vec::new());
    };
    serde_json::from_str::<Vec<OutboundSegment>>(&json_str).map_err(|_| Error::Invalid)
}

pub(super) fn summarize_outbound_segments(segments: &[OutboundSegment]) -> String {
    let mut parts: Vec<String> = Vec::new();
    for seg in segments {
        match seg {
            OutboundSegment::Text { text } => {
                if !text.is_empty() {
                    parts.push(text.clone());
                }
            }
            OutboundSegment::At { qq } => parts.push(format!("@{qq}")),
            OutboundSegment::Reply { .. } => {}
            OutboundSegment::Image { alt_text, .. } => {
                if let Some(alt) = alt_text.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                    parts.push(format!("[图片] {alt}"));
                } else {
                    parts.push("[图片]".into());
                }
            }
        }
    }
    let joined = parts.join(" ");
    if joined.trim().is_empty() {
        "[图片]".into()
    } else {
        joined
    }
}

pub(super) fn replace_group_member_roles_in_tx(
    tx: &Transaction,
    conv: &str,
    members: &[GroupMemberInfo],
    now: i64,
) -> Result<(), Error> {
    db(tx.execute(
        "delete from group_member_roles where conversation=?1",
        [conv],
    ))?;
    for m in members {
        db(tx.execute(
            "insert or replace into group_member_roles(conversation,user_id,role,nick,card,updated_at)
             values(?1,?2,?3,?4,?5,?6)",
            params![conv, m.user_id, m.role.as_str(), m.nick, m.card, now],
        ))?;
    }
    Ok(())
}

pub(super) fn load_channel_admin_config_in_tx(
    tx: &Transaction,
) -> Result<ChannelAdminConfig, Error> {
    let raw: Option<String> = db(tx
        .query_row(
            "select config_json from qq_admin_config where id=1",
            [],
            |r| r.get(0),
        )
        .optional())?;
    match raw {
        Some(s) => Ok(serde_json::from_str(&s).unwrap_or_default()),
        None => Ok(ChannelAdminConfig::default()),
    }
}

#[allow(dead_code)]
pub(super) fn load_social_feed_config_in_tx(tx: &Transaction) -> Result<SocialFeedConfig, Error> {
    let raw: Option<String> = db(tx
        .query_row("select config_json from qzone_config where id=1", [], |r| {
            r.get(0)
        })
        .optional())?;
    match raw {
        Some(s) => Ok(serde_json::from_str(&s).unwrap_or_default()),
        None => Ok(SocialFeedConfig::default()),
    }
}

pub(super) fn extract_onebot_user_id(actor: &str) -> Option<&str> {
    actor
        .rsplit_once(":user:")
        .map(|(_, uid)| uid)
        .filter(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()))
}

pub(super) fn build_group_permission_context_in_tx(
    tx: &Transaction,
    conv: &str,
    audience_kind: &str,
    self_id: &str,
    sender_actor: &str,
) -> Result<Option<String>, Error> {
    let cfg = load_channel_admin_config_in_tx(tx)?;
    if !cfg.permission_awareness_enabled {
        return Ok(None);
    }
    if audience_kind != "group" {
        return Ok(Some(
            "私聊中不具备群管执行权限；仅在担任管理员或群主的群聊中才可执行群管操作。".into(),
        ));
    }
    let bot_role_raw: Option<String> = db(tx
        .query_row(
            "select role from group_member_roles where conversation=?1 and user_id=?2",
            params![conv, self_id],
            |r| r.get(0),
        )
        .optional())?;
    let Some(bot_role_str) = bot_role_raw else {
        return Ok(None);
    };
    let bot_role = GroupRole::parse(&bot_role_str);
    let sender_uid = extract_onebot_user_id(sender_actor).unwrap_or("");
    let sender_role = if !sender_uid.is_empty() {
        db(tx
            .query_row(
                "select role from group_member_roles where conversation=?1 and user_id=?2",
                params![conv, sender_uid],
                |r| r.get::<_, String>(0),
            )
            .optional())?
        .map(|s| GroupRole::parse(&s))
    } else {
        None
    };

    let moderation_enabled: bool = db(tx.query_row(
        "select coalesce((select enabled from feature_gates where scope=?1 and feature='qqadmin'), 0) != 0",
        [conv],
        |r| r.get(0),
    ))?;

    let sender_desc = sender_role.map(|r| r.zh_label()).unwrap_or("未知身份");
    let text = if bot_role.can_moderate() {
        if moderation_enabled && cfg.proactive_moderation_enabled {
            format!(
                "本群真实身份：你是{}，当前发言人是{}。本群已开启群管，你可以对违规普通成员执行禁言或按管理员要求处理，但严禁对群主、管理员或自己操作。",
                bot_role.zh_label(),
                sender_desc
            )
        } else {
            format!(
                "本群真实身份：你是{}，当前发言人是{}。本群尚未开启自动群管工具，仅可正常对话，不要声称已执行禁言或踢人。",
                bot_role.zh_label(),
                sender_desc
            )
        }
    } else {
        format!(
            "本群真实身份：你是普通成员，没有管理员权限（当前发言人是{}）。不得声称自己能够禁言、踢人或执行群管理操作。",
            sender_desc
        )
    };
    Ok(Some(text))
}

impl Store {
    /// Atomically commit a rich outbound message (text/at/reply/image segments) to `events`,
    /// `event_readers`, `delivery`, `delivery_routes`, and `outbound_segments`.
    pub fn enqueue_rich_outbound(
        &self,
        conv: &str,
        input_id: Option<&str>,
        segments: &[OutboundSegment],
        now: i64,
    ) -> Result<(String, String), Error> {
        if segments.is_empty() {
            return Err(Error::Invalid);
        }
        let summary = summarize_outbound_segments(segments);
        let seg_json = serde_json::to_string(segments).map_err(|_| Error::Invalid)?;
        self.write(|tx| {
            let mid = uid();
            let aid = uid();
            db(tx.execute(
                "update conversations set head=head+1 where id=?1",
                [conv],
            ))?;
            db(tx.execute(
                "insert into events(message_id,conversation,seq,input_id,kind,body,occurred_at,audience_version)
                 select ?1,id,head,?2,'assistant_message',?3,?4,audience_version
                 from conversations where id=?5",
                params![mid, input_id, summary, now, conv],
            ))?;
            super::decision::record_event_origin_in_tx(
                tx,
                &mid,
                input_id,
                ReplyOrigin::Command,
                now,
            )?;
            db(tx.execute(
                "insert into event_readers
                 select distinct ?1,actor from members
                 where conversation=?2 and since<=?3 and (until is null or until>?3)",
                params![mid, conv, now],
            ))?;
            db(tx.execute(
                "insert into delivery(action,message,state) values(?1,?2,'pending')",
                params![aid, mid],
            ))?;
            super::onebot::record_delivery_route(tx, &aid, conv)?;
            db(tx.execute(
                "insert into memory_action_policy values(?1,coalesce((select rev from memory_policy_epoch),0),null)",
                [&aid],
            ))?;
            db(tx.execute(
                "insert into outbound_segments(action,segments_json,created_at) values(?1,?2,?3)",
                params![aid, seg_json, now],
            ))?;
            Ok((mid, aid))
        })
    }

    pub fn sync_group_member_roles(
        &self,
        conv: &str,
        members: &[GroupMemberInfo],
        now: i64,
    ) -> Result<(), Error> {
        self.write(|tx| replace_group_member_roles_in_tx(tx, conv, members, now))
    }

    pub fn update_group_member_card(
        &self,
        conv: &str,
        user_id: &str,
        card: &str,
        now: i64,
    ) -> Result<(), Error> {
        self.write(|tx| {
            db(tx.execute(
                "insert into group_member_roles(conversation,user_id,role,nick,card,updated_at)
                 values(?1,?2,'member','',?3,?4)
                 on conflict(conversation,user_id) do update set
                   card=excluded.card,
                   updated_at=excluded.updated_at",
                params![conv, user_id, card, now],
            ))?;
            Ok(())
        })
    }

    pub fn get_group_member_role(
        &self,
        conv: &str,
        user_id: &str,
    ) -> Result<Option<GroupMemberInfo>, Error> {
        let c = self.db.lock().map_err(|_| Error::Unavailable)?;
        db(c.query_row(
            "select user_id,role,nick,card from group_member_roles where conversation=?1 and user_id=?2",
            params![conv, user_id],
            |r| {
                let role_str: String = r.get(1)?;
                Ok(GroupMemberInfo {
                    user_id: r.get(0)?,
                    role: GroupRole::parse(&role_str),
                    nick: r.get(2)?,
                    card: r.get(3)?,
                })
            },
        )
        .optional())
    }

    pub fn seed_channel_admin_config(
        &self,
        cfg: &ChannelAdminConfig,
        now: i64,
    ) -> Result<(), Error> {
        cfg.validate().map_err(|_| Error::Invalid)?;
        let json_str = serde_json::to_string(cfg).map_err(|_| Error::Invalid)?;
        self.write(|tx| {
            let updated_by: Option<String> = db(tx
                .query_row(
                    "select updated_by from qq_admin_config where id=1",
                    [],
                    |r| r.get(0),
                )
                .optional())?;
            if updated_by.as_deref() == Some("admin") {
                return Ok(());
            }
            db(tx.execute(
                "insert or replace into qq_admin_config(id,config_json,updated_at,updated_by)
                 values(1,?1,?2,'config')",
                params![json_str, now],
            ))?;
            Ok(())
        })
    }

    pub fn load_channel_admin_config(&self) -> Result<(ChannelAdminConfig, i64, String), Error> {
        let c = self.db.lock().map_err(|_| Error::Unavailable)?;
        let row: Option<(String, i64, String)> = db(c
            .query_row(
                "select config_json,updated_at,updated_by from qq_admin_config where id=1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional())?;
        match row {
            Some((raw, at, by)) => Ok((serde_json::from_str(&raw).unwrap_or_default(), at, by)),
            None => Ok((ChannelAdminConfig::default(), 0, "default".into())),
        }
    }

    pub fn update_channel_admin_config_admin(
        &self,
        cfg: &ChannelAdminConfig,
        now: i64,
    ) -> Result<Value, Error> {
        cfg.validate().map_err(|_| Error::Invalid)?;
        let json_str = serde_json::to_string(cfg).map_err(|_| Error::Invalid)?;
        self.write(|tx| {
            db(tx.execute(
                "insert or replace into qq_admin_config(id,config_json,updated_at,updated_by)
                 values(1,?1,?2,'admin')",
                params![json_str, now],
            ))?;
            Ok(())
        })?;
        Ok(json!({
            "config": cfg,
            "updated_at": now,
            "updated_by": "admin",
        }))
    }

    pub fn record_channel_admin_audit(
        &self,
        entry: &ChannelAdminAuditEntry,
    ) -> Result<String, Error> {
        let audit_id = uid();
        self.write(|tx| {
            db(tx.execute(
                "insert into qq_admin_audits(
                    audit_id,conversation,group_id,action_kind,via,requester_id,target_id,duration_sec,reason,status,created_at
                 ) values(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11)",
                params![
                    audit_id,
                    entry.conversation,
                    entry.group_id,
                    entry.action_kind,
                    entry.via,
                    entry.requester_id,
                    entry.target_id,
                    entry.duration_sec,
                    entry.reason,
                    entry.status,
                    entry.created_at,
                ],
            ))?;
            Ok(())
        })?;
        Ok(audit_id)
    }

    pub fn count_recent_proactive_mutes(
        &self,
        group_id: &str,
        since_ms: i64,
    ) -> Result<u32, Error> {
        let c = self.db.lock().map_err(|_| Error::Unavailable)?;
        let n: i64 = db(c.query_row(
            "select count(*) from qq_admin_audits
             where group_id=?1 and action_kind='mute' and via='ai_proactive'
               and status='ok' and created_at>=?2",
            params![group_id, since_ms],
            |r| r.get(0),
        ))?;
        Ok(u32::try_from(n.max(0)).unwrap_or(u32::MAX))
    }

    pub fn query_channel_admin_audits(
        &self,
        q: &AdminChannelAdminAuditsQuery,
    ) -> Result<Value, Error> {
        let limit = q.limit.unwrap_or(50).clamp(1, 200) as i64;
        let c = self.db.lock().map_err(|_| Error::Unavailable)?;
        let mut stmt = db(c.prepare(
            "select audit_id,conversation,group_id,action_kind,via,requester_id,target_id,duration_sec,reason,status,created_at
             from qq_admin_audits
             where (?1 is null or group_id=?1)
               and (?2 is null or action_kind=?2)
             order by created_at desc
             limit ?3",
        ))?;
        let rows: Vec<Value> = db(db(stmt.query_map(
            params![q.group_id.as_deref(), q.action_kind.as_deref(), limit],
            |r| {
                Ok(json!({
                    "audit_id": r.get::<_, String>(0)?,
                    "conversation": r.get::<_, String>(1)?,
                    "group_id": r.get::<_, String>(2)?,
                    "action_kind": r.get::<_, String>(3)?,
                    "via": r.get::<_, String>(4)?,
                    "requester_id": r.get::<_, String>(5)?,
                    "target_id": r.get::<_, String>(6)?,
                    "duration_sec": r.get::<_, Option<i64>>(7)?,
                    "reason": r.get::<_, String>(8)?,
                    "status": r.get::<_, String>(9)?,
                    "created_at": r.get::<_, i64>(10)?,
                }))
            },
        ))?
        .collect())?;
        Ok(json!({ "audits": rows }))
    }

    pub fn is_feature_enabled_for_conv(&self, conv: &str, feature: &str) -> Result<bool, Error> {
        let c = self.db.lock().map_err(|_| Error::Unavailable)?;
        db(c.query_row(
            "select coalesce((select enabled from feature_gates where scope=?1 and feature=?2), 0) != 0",
            params![conv, feature],
            |r| r.get(0),
        ))
    }

    pub fn set_feature_gate_for_conv(
        &self,
        conv: &str,
        feature: &str,
        enabled: bool,
        now: i64,
    ) -> Result<(), Error> {
        self.write(|tx| {
            db(tx.execute(
                "insert into feature_gates(scope,feature,enabled,updated_by,updated_at)
                 values(?1,?2,?3,'admin',?4)
                 on conflict(scope,feature) do update set enabled=excluded.enabled,updated_by=excluded.updated_by,updated_at=excluded.updated_at",
                params![conv, feature, i64::from(enabled), now],
            ))?;
            Ok(())
        })
    }

    pub fn lookup_conversation_route_public(
        &self,
        conv: &str,
    ) -> Result<ConversationRouteTuple, Error> {
        let c = self.db.lock().map_err(|_| Error::Unavailable)?;
        let row: Option<ConversationRouteTuple> = db(c
            .query_row(
                "select channel_kind,route_instance,self_id,peer_kind,peer_id from conversation_routes where conversation=?1",
                [conv],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
            )
            .optional())?;
        Ok(row.unwrap_or_else(|| ("local".into(), String::new(), String::new(), None, None)))
    }

    pub fn find_owner_private_conversation(&self) -> Result<Option<String>, Error> {
        let c = self.db.lock().map_err(|_| Error::Unavailable)?;
        db(c.query_row(
            "select cr.conversation
             from conversation_routes cr
             join owner_actors oa on oa.actor='onebot:'||cr.route_instance||':user:'||cr.peer_id
             where cr.channel_kind='onebot' and cr.peer_kind='private'
             order by cr.conversation
             limit 1",
            [],
            |r| r.get(0),
        )
        .optional())
    }

    pub fn load_social_feed_draft_context(
        &self,
        now: i64,
    ) -> Result<SocialFeedDraftContextTuple, Error> {
        self.write(|tx| {
            let social = silian_world::SocialState {
                familiarity: 5_000,
                trust: 5_000,
                warmth: 5_000,
                tension: 0,
                caution_habit: false,
            };
            let (mut persona, guards) =
                match super::admin_store::build_unified_persona_context_in_tx(
                    tx,
                    Some("social-feed-draft"),
                    None,
                    &social,
                    "group",
                    &[],
                    false,
                    now,
                )? {
                    Some((p, g, _)) => (Some(p), g),
                    None => (None, Vec::new()),
                };
            let mut facts: Vec<String> = Vec::new();
            if let Some(ref mut p_ctx) = persona {
                if let Some(t) = &p_ctx.local_time_label {
                    facts.push(format!("当前时间：{t}"));
                }
                if let Some(loc) = &p_ctx.current_location {
                    facts.push(format!("当前地点：{loc}"));
                }
                if let Some(act) = &p_ctx.current_activity {
                    facts.push(format!("当前活动：{act}"));
                }
                if let Some(w) = &p_ctx.weather_label {
                    facts.push(format!("当前天气：{w}"));
                }
            }
            // Pull up to 3 recent non-private world_life events as factual inspiration.
            let mut stmt = db(tx.prepare(
                "select kind, result_json from world_life_events
                 where scope<>'private'
                 order by occurred_at desc
                 limit 3",
            ))?;
            let rows: Vec<(String, String)> = db(db(
                stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
            )?
            .collect())?;
            for (kind, res_json) in rows {
                let summary = serde_json::from_str::<Value>(&res_json)
                    .ok()
                    .and_then(|v| {
                        v.get("summary")
                            .or_else(|| v.get("detail"))
                            .and_then(Value::as_str)
                            .map(str::to_owned)
                    })
                    .unwrap_or(res_json);
                if !summary.trim().is_empty() {
                    facts.push(format!("近期日常({kind})：{}", summary.trim()));
                }
            }
            // Also include recent ledger diary highlights as factual inspiration.
            if let Ok(diary_highlights) =
                super::life_parity::load_recent_diary_highlights_in_tx(tx, 3)
            {
                facts.extend(diary_highlights);
            }
            Ok((persona, guards, facts))
        })
    }

    pub fn list_group_permission_snapshots(&self) -> Result<Vec<Value>, Error> {
        let c = self.db.lock().map_err(|_| Error::Unavailable)?;
        let mut stmt = db(c.prepare(
            "select cr.conversation, cr.peer_id, cr.self_id,
                    coalesce(gmr.role, 'unknown') as bot_role,
                    coalesce(fg.enabled, 0) as moderation_enabled,
                    (select count(*) from group_member_roles m where m.conversation=cr.conversation) as member_count
             from conversation_routes cr
             left join group_member_roles gmr
               on gmr.conversation=cr.conversation and gmr.user_id=cr.self_id
             left join feature_gates fg
               on fg.scope=cr.conversation and fg.feature='qqadmin'
             where cr.channel_kind='onebot' and cr.peer_kind='group'
             order by cr.peer_id",
        ))?;
        let rows: Vec<Value> = db(db(stmt.query_map([], |r| {
            let enabled = r.get::<_, i64>(4)? != 0;
            Ok(json!({
                "conversation": r.get::<_, String>(0)?,
                "group_id": r.get::<_, Option<String>>(1)?,
                "self_id": r.get::<_, String>(2)?,
                "bot_role": r.get::<_, String>(3)?,
                "moderation_enabled": enabled,
                "member_count": r.get::<_, i64>(5)?,
            }))
        }))?
        .collect())?;
        Ok(rows)
    }

    pub fn is_owner_actor_public(&self, actor: &str) -> Result<bool, Error> {
        let c = self.db.lock().map_err(|_| Error::Unavailable)?;
        db(c.query_row(
            "select exists(select 1 from owner_actors where actor=?1)",
            [actor],
            |r| r.get(0),
        ))
    }

    pub fn seed_social_feed_config(&self, cfg: &SocialFeedConfig, now: i64) -> Result<(), Error> {
        cfg.validate().map_err(|_| Error::Invalid)?;
        let json_str = serde_json::to_string(cfg).map_err(|_| Error::Invalid)?;
        self.write(|tx| {
            let updated_by: Option<String> = db(tx
                .query_row("select updated_by from qzone_config where id=1", [], |r| {
                    r.get(0)
                })
                .optional())?;
            if updated_by.as_deref() == Some("admin") {
                return Ok(());
            }
            db(tx.execute(
                "insert or replace into qzone_config(id,config_json,updated_at,updated_by)
                 values(1,?1,?2,'config')",
                params![json_str, now],
            ))?;
            Ok(())
        })
    }

    pub fn load_social_feed_config(&self) -> Result<(SocialFeedConfig, i64, String), Error> {
        let c = self.db.lock().map_err(|_| Error::Unavailable)?;
        let row: Option<(String, i64, String)> = db(c
            .query_row(
                "select config_json,updated_at,updated_by from qzone_config where id=1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional())?;
        match row {
            Some((raw, at, by)) => Ok((serde_json::from_str(&raw).unwrap_or_default(), at, by)),
            None => Ok((SocialFeedConfig::default(), 0, "default".into())),
        }
    }

    pub fn update_social_feed_config_admin(
        &self,
        cfg: &SocialFeedConfig,
        now: i64,
    ) -> Result<Value, Error> {
        cfg.validate().map_err(|_| Error::Invalid)?;
        let json_str = serde_json::to_string(cfg).map_err(|_| Error::Invalid)?;
        self.write(|tx| {
            db(tx.execute(
                "insert or replace into qzone_config(id,config_json,updated_at,updated_by)
                 values(1,?1,?2,'admin')",
                params![json_str, now],
            ))?;
            Ok(())
        })?;
        Ok(json!({
            "config": cfg,
            "updated_at": now,
            "updated_by": "admin",
        }))
    }

    pub fn record_social_feed_audit(&self, entry: &SocialFeedAuditEntry) -> Result<(), Error> {
        self.write(|tx| {
            db(tx.execute(
                "insert or replace into qzone_posts_audit(
                    record_id,tid,trigger_kind,status,content_preview,review_reason,created_at,updated_at
                 ) values(?1,?2,?3,?4,?5,?6,?7,?8)",
                params![
                    entry.record_id,
                    entry.tid,
                    entry.trigger_kind,
                    entry.status,
                    entry.content_preview,
                    entry.review_reason,
                    entry.created_at,
                    entry.updated_at,
                ],
            ))?;
            Ok(())
        })
    }

    pub fn query_social_feed_audits(&self, q: &AdminSocialFeedAuditsQuery) -> Result<Value, Error> {
        let limit = q.limit.unwrap_or(50).clamp(1, 200) as i64;
        let c = self.db.lock().map_err(|_| Error::Unavailable)?;
        let mut stmt = db(c.prepare(
            "select record_id,tid,trigger_kind,status,content_preview,review_reason,created_at,updated_at
             from qzone_posts_audit
             where (?1 is null or status=?1)
             order by created_at desc
             limit ?2",
        ))?;
        let rows: Vec<Value> = db(db(stmt.query_map(params![q.status.as_deref(), limit], |r| {
            Ok(json!({
                "record_id": r.get::<_, String>(0)?,
                "tid": r.get::<_, Option<String>>(1)?,
                "trigger_kind": r.get::<_, String>(2)?,
                "status": r.get::<_, String>(3)?,
                "content_preview": r.get::<_, String>(4)?,
                "review_reason": r.get::<_, Option<String>>(5)?,
                "created_at": r.get::<_, i64>(6)?,
                "updated_at": r.get::<_, i64>(7)?,
            }))
        }))?
        .collect())?;
        Ok(json!({ "audits": rows }))
    }

    pub fn count_social_feed_published_since(
        &self,
        since_ms: i64,
    ) -> Result<(u32, Option<i64>), Error> {
        let c = self.db.lock().map_err(|_| Error::Unavailable)?;
        let (cnt, last): (i64, Option<i64>) = db(c.query_row(
            "select count(*), max(created_at) from qzone_posts_audit
             where status='published' and trigger_kind in ('auto','command_direct','command_draft')
               and created_at>=?1",
            [since_ms],
            |r| Ok((r.get(0)?, r.get(1)?)),
        ))?;
        Ok((u32::try_from(cnt.max(0)).unwrap_or(u32::MAX), last))
    }

    /// Append an objective external life event (e.g. `social_feed_post`) to `world_life_events`.
    pub fn record_external_life_event(
        &self,
        kind: &str,
        summary: &str,
        now: i64,
    ) -> Result<(), Error> {
        let eid = uid();
        let cause_key = format!("ext:{kind}:{eid}");
        let result_json = json!({ "summary": summary }).to_string();
        self.write(|tx| {
            let prev_id: Option<String> = db(tx
                .query_row(
                    "select id from world_life_events order by occurred_at desc, rowid desc limit 1",
                    [],
                    |r| r.get(0),
                )
                .optional())?;
            db(tx.execute(
                "insert into world_life_events(id,cause_key,prev_id,kind,occurred_at,known_at,scope,result_json)
                 values(?1,?2,?3,?4,?5,?5,'public',?6)",
                params![eid, cause_key, prev_id, kind, now, result_json],
            ))?;
            Ok(())
        })
    }
}
