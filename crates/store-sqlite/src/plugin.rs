//! SQLite `v17` persistence for Silian hybrid plugin runtime (`plugin_configs`, `plugin_state`, `plugin_audits`).
//! 100% persona-neutral; never stores secrets, env values, or chat message bodies.

use super::*;
use serde_json::{Value, json};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PluginConfigRow {
    pub plugin_id: String,
    pub enabled: bool,
    pub requires_feature: Option<String>,
    pub timeout_ms: u64,
    pub context_hook_enabled: bool,
    pub context_timeout_ms: u64,
    pub tick_interval_ms: u64,
    pub settings: Value,
    pub updated_at: i64,
    pub updated_by: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PluginStateRow {
    pub plugin_id: String,
    pub kind: String,
    pub transport: String,
    pub status: String,
    pub pid: Option<u32>,
    pub restart_count: u32,
    pub last_health_ms: i64,
    pub last_error: Option<String>,
    pub updated_at: i64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PluginAuditEntry {
    pub audit_id: String,
    pub plugin_id: String,
    pub event: String,
    pub status: String,
    pub detail: String,
    pub elapsed_ms: i64,
    pub created_at: i64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PluginCommandMentionRow {
    pub qq: Option<String>,
    pub person_id: Option<String>,
    pub name: Option<String>,
    pub at_all: bool,
    pub unresolved: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PluginCommandContext {
    pub sender_display_name: Option<String>,
    pub mentions: Vec<PluginCommandMentionRow>,
    pub group_roster: Vec<(String, String)>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StorePresenceSnapshot {
    pub presence: String,
    pub current_activity: Option<String>,
    pub current_location: Option<String>,
    pub active_external_lock: Option<String>,
    pub now_ms: i64,
    pub tz_offset_ms: i64,
    pub location_display_name: Option<String>,
    pub location_indoor: Option<bool>,
    pub weather_label: Option<String>,
    pub lighting_band: Option<String>,
    pub local_hour: Option<u8>,
    pub sleep_phase: Option<String>,
    pub activity_summary: Option<String>,
}

fn sanitize_short_detail(raw: &str, max_chars: usize) -> String {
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
    cleaned.trim().chars().take(max_chars).collect()
}

impl Store {
    /// Seed default `plugin_configs` from startup `silian.toml` only when no row exists
    /// or the existing row was written by `"config"` (preserving `"admin"` hot overrides).
    pub fn seed_plugin_config_from_startup(
        &self,
        entry: &PluginEntryConfig,
        now: i64,
    ) -> Result<PluginConfigRow, Error> {
        let settings_json = serde_json::to_string(&entry.settings).map_err(|_| Error::Invalid)?;
        self.write(|tx| {
            type RawPluginConfigRow = (i64, Option<String>, i64, i64, i64, i64, String, i64, String);
            let existing: Option<RawPluginConfigRow> =
                db(tx
                    .query_row(
                        "select enabled, requires_feature, timeout_ms, context_hook_enabled,
                                context_timeout_ms, tick_interval_ms, settings_json, updated_at, updated_by
                         from plugin_configs where plugin_id=?1",
                        [&entry.id],
                        |r| {
                            Ok((
                                r.get(0)?,
                                r.get(1)?,
                                r.get(2)?,
                                r.get(3)?,
                                r.get(4)?,
                                r.get(5)?,
                                r.get(6)?,
                                r.get(7)?,
                                r.get(8)?,
                            ))
                        },
                    )
                    .optional())?;
            if let Some((en, feat, to, ch_en, ch_to, tick, sj, uat, uby)) = existing
                && uby == "admin"
            {
                return Ok(PluginConfigRow {
                    plugin_id: entry.id.clone(),
                    enabled: en != 0,
                    requires_feature: feat,
                    timeout_ms: to.max(500) as u64,
                    context_hook_enabled: ch_en != 0,
                    context_timeout_ms: ch_to.max(100) as u64,
                    tick_interval_ms: tick.max(0) as u64,
                    settings: serde_json::from_str(&sj).unwrap_or_else(|_| json!({})),
                    updated_at: uat,
                    updated_by: uby,
                });
            }
            db(tx.execute(
                "insert into plugin_configs(
                   plugin_id, enabled, requires_feature, timeout_ms, context_hook_enabled,
                   context_timeout_ms, tick_interval_ms, settings_json, updated_at, updated_by
                 ) values(?1,?2,?3,?4,?5,?6,?7,?8,?9,'config')
                 on conflict(plugin_id) do update set
                   enabled=excluded.enabled,
                   requires_feature=excluded.requires_feature,
                   timeout_ms=excluded.timeout_ms,
                   context_hook_enabled=excluded.context_hook_enabled,
                   context_timeout_ms=excluded.context_timeout_ms,
                   tick_interval_ms=excluded.tick_interval_ms,
                   settings_json=excluded.settings_json,
                   updated_at=excluded.updated_at,
                   updated_by=excluded.updated_by",
                params![
                    entry.id,
                    i64::from(entry.enabled),
                    entry.requires_feature,
                    entry.timeout_ms as i64,
                    i64::from(entry.context_hook_enabled),
                    entry.context_timeout_ms as i64,
                    entry.tick_interval_ms as i64,
                    settings_json,
                    now
                ],
            ))?;
            Ok(PluginConfigRow {
                plugin_id: entry.id.clone(),
                enabled: entry.enabled,
                requires_feature: entry.requires_feature.clone(),
                timeout_ms: entry.timeout_ms,
                context_hook_enabled: entry.context_hook_enabled,
                context_timeout_ms: entry.context_timeout_ms,
                tick_interval_ms: entry.tick_interval_ms,
                settings: entry.settings.clone(),
                updated_at: now,
                updated_by: "config".into(),
            })
        })
    }

    pub fn load_plugin_config(&self, plugin_id: &str) -> Result<Option<PluginConfigRow>, Error> {
        let c = self.db.lock().map_err(|_| Error::Unavailable)?;
        db(c.query_row(
            "select plugin_id, enabled, requires_feature, timeout_ms, context_hook_enabled,
                    context_timeout_ms, tick_interval_ms, settings_json, updated_at, updated_by
             from plugin_configs where plugin_id=?1",
            [plugin_id],
            |r| {
                let raw_settings: String = r.get(7)?;
                Ok(PluginConfigRow {
                    plugin_id: r.get(0)?,
                    enabled: r.get::<_, i64>(1)? != 0,
                    requires_feature: r.get(2)?,
                    timeout_ms: r.get::<_, i64>(3)?.max(500) as u64,
                    context_hook_enabled: r.get::<_, i64>(4)? != 0,
                    context_timeout_ms: r.get::<_, i64>(5)?.max(100) as u64,
                    tick_interval_ms: r.get::<_, i64>(6)?.max(0) as u64,
                    settings: serde_json::from_str(&raw_settings).unwrap_or_else(|_| json!({})),
                    updated_at: r.get(8)?,
                    updated_by: r.get(9)?,
                })
            },
        )
        .optional())
    }

    pub fn save_plugin_hot_config(
        &self,
        plugin_id: &str,
        req: &PluginHotConfigUpdate,
        updated_by: &str,
        now: i64,
    ) -> Result<PluginConfigRow, Error> {
        req.validate().map_err(|_| Error::Invalid)?;
        let feat = req
            .requires_feature
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let settings_json = serde_json::to_string(&req.settings).map_err(|_| Error::Invalid)?;
        self.write(|tx| {
            db(tx.execute(
                "insert into plugin_configs(
                   plugin_id, enabled, requires_feature, timeout_ms, context_hook_enabled,
                   context_timeout_ms, tick_interval_ms, settings_json, updated_at, updated_by
                 ) values(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10)
                 on conflict(plugin_id) do update set
                   enabled=excluded.enabled,
                   requires_feature=excluded.requires_feature,
                   timeout_ms=excluded.timeout_ms,
                   context_hook_enabled=excluded.context_hook_enabled,
                   context_timeout_ms=excluded.context_timeout_ms,
                   tick_interval_ms=excluded.tick_interval_ms,
                   settings_json=excluded.settings_json,
                   updated_at=excluded.updated_at,
                   updated_by=excluded.updated_by",
                params![
                    plugin_id,
                    i64::from(req.enabled),
                    feat,
                    req.timeout_ms as i64,
                    i64::from(req.context_hook_enabled),
                    req.context_timeout_ms as i64,
                    req.tick_interval_ms as i64,
                    settings_json,
                    now,
                    updated_by
                ],
            ))?;
            Ok(PluginConfigRow {
                plugin_id: plugin_id.to_owned(),
                enabled: req.enabled,
                requires_feature: feat,
                timeout_ms: req.timeout_ms,
                context_hook_enabled: req.context_hook_enabled,
                context_timeout_ms: req.context_timeout_ms,
                tick_interval_ms: req.tick_interval_ms,
                settings: req.settings.clone(),
                updated_at: now,
                updated_by: updated_by.to_owned(),
            })
        })
    }

    pub fn upsert_plugin_state(&self, st: &PluginStateRow) -> Result<(), Error> {
        let last_err = st
            .last_error
            .as_deref()
            .map(|s| sanitize_short_detail(s, 240));
        self.write(|tx| {
            db(tx.execute(
                "insert into plugin_state(
                   plugin_id, kind, transport, status, pid, restart_count, last_health_ms, last_error, updated_at
                 ) values(?1,?2,?3,?4,?5,?6,?7,?8,?9)
                 on conflict(plugin_id) do update set
                   kind=excluded.kind,
                   transport=excluded.transport,
                   status=excluded.status,
                   pid=excluded.pid,
                   restart_count=excluded.restart_count,
                   last_health_ms=excluded.last_health_ms,
                   last_error=excluded.last_error,
                   updated_at=excluded.updated_at",
                params![
                    st.plugin_id,
                    st.kind,
                    st.transport,
                    st.status,
                    st.pid.map(i64::from),
                    i64::from(st.restart_count),
                    st.last_health_ms,
                    last_err,
                    st.updated_at
                ],
            ))?;
            Ok(())
        })
    }

    pub fn list_plugin_states(&self) -> Result<Vec<PluginStateRow>, Error> {
        let c = self.db.lock().map_err(|_| Error::Unavailable)?;
        let mut stmt = db(c.prepare(
            "select plugin_id, kind, transport, status, pid, restart_count, last_health_ms, last_error, updated_at
             from plugin_state order by plugin_id",
        ))?;
        let rows = db(stmt.query_map([], |r| {
            Ok(PluginStateRow {
                plugin_id: r.get(0)?,
                kind: r.get(1)?,
                transport: r.get(2)?,
                status: r.get(3)?,
                pid: r
                    .get::<_, Option<i64>>(4)?
                    .and_then(|v| u32::try_from(v).ok()),
                restart_count: r.get::<_, i64>(5)?.max(0) as u32,
                last_health_ms: r.get(6)?,
                last_error: r.get(7)?,
                updated_at: r.get(8)?,
            })
        }))?;
        db(rows.collect())
    }

    pub fn record_plugin_audit(&self, entry: &PluginAuditEntry) -> Result<(), Error> {
        let detail = sanitize_short_detail(&entry.detail, 240);
        let status = sanitize_short_detail(&entry.status, 64);
        self.write(|tx| {
            db(tx.execute(
                "insert into plugin_audits(audit_id, plugin_id, event, status, detail, elapsed_ms, created_at)
                 values(?1,?2,?3,?4,?5,?6,?7)",
                params![
                    entry.audit_id,
                    entry.plugin_id,
                    entry.event,
                    status,
                    detail,
                    entry.elapsed_ms,
                    entry.created_at
                ],
            ))?;
            Ok(())
        })
    }

    pub fn query_plugin_audits(&self, query: &AdminPluginAuditsQuery) -> Result<Value, Error> {
        let limit = query.limit.unwrap_or(50).clamp(1, 200) as i64;
        let plugin_id = query
            .plugin_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let event = query
            .event
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let c = self.db.lock().map_err(|_| Error::Unavailable)?;
        let mut stmt = db(c.prepare(
            "select audit_id, plugin_id, event, status, detail, elapsed_ms, created_at
             from plugin_audits
             where (?1 is null or plugin_id=?1)
               and (?2 is null or event=?2)
             order by created_at desc, rowid desc
             limit ?3",
        ))?;
        let rows: Vec<Value> = db(db(stmt.query_map(params![plugin_id, event, limit], |r| {
            Ok(json!({
                "audit_id": r.get::<_, String>(0)?,
                "plugin_id": r.get::<_, String>(1)?,
                "event": r.get::<_, String>(2)?,
                "status": r.get::<_, String>(3)?,
                "detail": r.get::<_, String>(4)?,
                "elapsed_ms": r.get::<_, i64>(5)?,
                "created_at": r.get::<_, i64>(6)?,
            }))
        }))?
        .collect())?;
        Ok(json!({ "audits": rows }))
    }

    /// Check conversation-scoped feature gate with global `*` fallback (fail-closed `false` when absent).
    pub fn is_plugin_feature_enabled(&self, scope: &str, feature: &str) -> Result<bool, Error> {
        let c = self.db.lock().map_err(|_| Error::Unavailable)?;
        let local: Option<i64> = db(c
            .query_row(
                "select enabled from feature_gates where scope=?1 and feature=?2",
                params![scope, feature],
                |r| r.get(0),
            )
            .optional())?;
        if let Some(v) = local {
            return Ok(v != 0);
        }
        let global: Option<i64> = db(c
            .query_row(
                "select enabled from feature_gates where scope='*' and feature=?1",
                [feature],
                |r| r.get(0),
            )
            .optional())?;
        Ok(global.unwrap_or(0) != 0)
    }

    /// Check whether a conversation exists in SQLite (used by `host/outbound/send`).
    pub fn conversation_exists(&self, conversation: &str) -> Result<bool, Error> {
        let c = self.db.lock().map_err(|_| Error::Unavailable)?;
        db(c.query_row(
            "select exists(select 1 from conversations where id=?1)",
            [conversation],
            |r| r.get(0),
        ))
    }

    /// Provision a private delivery route (`actors`, `conversations`, `conversation_routes`,
    /// `members`) for a OneBot private target `onebot:<instance>:<self_id>:private:<uid>` ONLY
    /// when the user is a known active member of an authorized group on the exact same OneBot
    /// route (with `required_feature` enabled in `feature_gates` when specified, or group chat
    /// enabled otherwise).
    ///
    /// Security invariant: NEVER modifies `private_allowlist`, so non-allowlisted group members
    /// still cannot initiate private LLM chats; this strictly enables authorized plugin private
    /// outbound replies (e.g. QR login codes triggered from a feature-enabled group).
    pub fn ensure_group_member_private_route_for_plugin(
        &self,
        conversation: &str,
        required_feature: Option<&str>,
        now_ms: i64,
    ) -> Result<bool, Error> {
        let Some(rest) = conversation.strip_prefix("onebot:") else {
            return Ok(false);
        };
        let Some((route_part, uid)) = rest.rsplit_once(":private:") else {
            return Ok(false);
        };
        if uid.is_empty()
            || uid.len() > 24
            || uid == "0"
            || !uid.bytes().all(|b| b.is_ascii_digit())
        {
            return Ok(false);
        }
        let Some((route_instance, self_id)) = route_part.rsplit_once(':') else {
            return Ok(false);
        };
        if route_instance.is_empty() || self_id.is_empty() {
            return Ok(false);
        }
        let actor = format!("onebot:{route_instance}:{self_id}:user:{uid}");
        self.write(|tx| {
            let mut stmt = db(tx.prepare(
                "select cr.conversation, cr.peer_id
                 from conversation_routes cr
                 where cr.channel_kind='onebot'
                   and cr.route_instance=?1
                   and cr.self_id=?2
                   and cr.peer_kind='group'
                   and (
                       exists(
                           select 1 from members m
                           where m.conversation=cr.conversation
                             and m.actor=?3
                             and m.since<=?4
                             and (m.until is null or m.until>?4)
                       )
                       or exists(
                           select 1 from group_member_roles gmr
                           where gmr.conversation=cr.conversation
                             and gmr.user_id=?5
                       )
                   )",
            ))?;
            let groups: Vec<(String, String)> = db(db(stmt
                .query_map(params![route_instance, self_id, actor, now_ms, uid], |r| {
                    Ok((r.get(0)?, r.get(1)?))
                }))?
            .collect())?;
            drop(stmt);

            let mut authorized = false;
            for (g_conv, peer_gid) in &groups {
                if let Some(feat) = required_feature {
                    let local: Option<i64> = db(tx
                        .query_row(
                            "select enabled from feature_gates where scope=?1 and feature=?2",
                            params![g_conv, feat],
                            |r| r.get(0),
                        )
                        .optional())?;
                    let enabled = if let Some(v) = local {
                        v != 0
                    } else {
                        let global: Option<i64> = db(tx
                            .query_row(
                                "select enabled from feature_gates where scope='*' and feature=?1",
                                [feat],
                                |r| r.get(0),
                            )
                            .optional())?;
                        global.unwrap_or(0) != 0
                    };
                    if enabled {
                        authorized = true;
                        break;
                    }
                } else {
                    let allow: Option<i64> = db(tx
                        .query_row(
                            "select enabled from group_allowlist
                             where route_instance=?1 and self_id=?2 and group_id=?3",
                            params![route_instance, self_id, peer_gid],
                            |r| r.get(0),
                        )
                        .optional())?;
                    let enabled = match allow {
                        Some(v) => v != 0,
                        None => db(tx
                            .query_row(
                                "select enabled from group_policies where conversation=?1",
                                [g_conv],
                                |r| r.get::<_, i64>(0),
                            )
                            .optional())?
                        .is_some_and(|v| v != 0),
                    };
                    if enabled {
                        authorized = true;
                        break;
                    }
                }
            }
            if !authorized {
                return Ok(false);
            }

            db(tx.execute("insert or ignore into actors(id) values(?1)", [&actor]))?;
            db(tx.execute(
                "insert or ignore into conversations(id,kind) values(?1,'private')",
                [conversation],
            ))?;
            db(tx.execute(
                "insert or ignore into conversation_routes values(?1,'onebot',?2,?3,'private',?4)",
                params![conversation, route_instance, self_id, uid],
            ))?;
            db(tx.execute(
                "insert or ignore into members values(?1,?2,0,null)",
                params![conversation, actor],
            ))?;
            Ok(true)
        })
    }

    /// Resolve optional OneBot group metadata (sender display name, structured `@mentions`,
    /// and bounded group roster) for plugin slash commands.
    pub fn load_plugin_command_context(
        &self,
        input_id: &str,
        conversation: &str,
        audience_kind: &str,
        actor: &str,
        include_roster: bool,
        now_ms: i64,
    ) -> Result<PluginCommandContext, Error> {
        if audience_kind != "group" {
            return Ok(PluginCommandContext::default());
        }
        let c = self.db.lock().map_err(|_| Error::Unavailable)?;
        let route: Option<(String, String, String)> = db(c
            .query_row(
                "select channel_kind, route_instance, self_id
                 from conversation_routes
                 where conversation=?1",
                [conversation],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional())?;
        let Some((channel_kind, route_instance, self_id)) = route else {
            return Ok(PluginCommandContext::default());
        };
        if channel_kind != "onebot" {
            return Ok(PluginCommandContext::default());
        }

        let lookup_member_name = |uid: &str| -> Result<Option<String>, Error> {
            let row: Option<(String, String)> = db(c
                .query_row(
                    "select card, nick from group_member_roles
                     where conversation=?1 and user_id=?2",
                    params![conversation, uid],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional())?;
            Ok(row.and_then(|(card, nick)| {
                let c_trim = card.trim();
                if !c_trim.is_empty() {
                    Some(c_trim.to_owned())
                } else {
                    let n_trim = nick.trim();
                    (!n_trim.is_empty()).then(|| n_trim.to_owned())
                }
            }))
        };

        let resolve_person = |target_actor: &str| -> Result<String, Error> {
            db(c.query_row(
                "select coalesce((select person from memory_bindings where actor=?1),'person:'||?1)",
                [target_actor],
                |r| r.get(0),
            ))
        };

        let sender_display_name = actor
            .rsplit_once(":user:")
            .map(|(_, uid)| uid.trim())
            .filter(|uid| !uid.is_empty())
            .map(lookup_member_name)
            .transpose()?
            .flatten();

        let segs_json: Option<String> = db(c
            .query_row(
                "select segments_json from platform_messages where input_id=?1 limit 1",
                [input_id],
                |r| r.get(0),
            )
            .optional())?
        .flatten();
        let mut mentions = Vec::new();
        if let Some(raw_segs) = segs_json
            && let Ok(parsed) = serde_json::from_str::<Vec<Segment>>(&raw_segs)
        {
            for seg in parsed {
                if let Segment::At(target) = seg {
                    let trimmed = target.trim();
                    if trimmed == self_id {
                        continue;
                    }
                    if trimmed.eq_ignore_ascii_case("all") {
                        mentions.push(PluginCommandMentionRow {
                            qq: Some("all".into()),
                            person_id: None,
                            name: None,
                            at_all: true,
                            unresolved: false,
                        });
                    } else if !trimmed.is_empty()
                        && trimmed != "0"
                        && trimmed.len() <= 24
                        && trimmed.bytes().all(|b| b.is_ascii_digit())
                    {
                        let target_actor =
                            format!("onebot:{route_instance}:{self_id}:user:{trimmed}");
                        let person_id = resolve_person(&target_actor)?;
                        let name = lookup_member_name(trimmed)?;
                        mentions.push(PluginCommandMentionRow {
                            qq: Some(trimmed.to_owned()),
                            person_id: Some(person_id),
                            name,
                            at_all: false,
                            unresolved: false,
                        });
                    } else {
                        mentions.push(PluginCommandMentionRow {
                            qq: None,
                            person_id: None,
                            name: None,
                            at_all: false,
                            unresolved: true,
                        });
                    }
                }
            }
        }

        let mut group_roster = Vec::new();
        if include_roster {
            let mut stmt = db(c.prepare(
                "select user_id, card, nick
                 from group_member_roles
                 where conversation=?1
                 order by updated_at desc, user_id asc
                 limit 1000",
            ))?;
            let role_rows: Vec<(String, String, String)> = db(db(
                stmt.query_map([conversation], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            )?
            .collect())?;
            drop(stmt);

            for (uid, card, nick) in role_rows {
                let uid_trim = uid.trim();
                if uid_trim.is_empty() || uid_trim == self_id {
                    continue;
                }
                let member_actor = format!("onebot:{route_instance}:{self_id}:user:{uid_trim}");
                let person_id = resolve_person(&member_actor)?;
                let label = if !card.trim().is_empty() {
                    card.trim().to_owned()
                } else if !nick.trim().is_empty() {
                    nick.trim().to_owned()
                } else {
                    uid_trim.to_owned()
                };
                group_roster.push((person_id, label));
            }
            if group_roster.is_empty() {
                let mut mstmt = db(c.prepare(
                    "select distinct m.actor,
                            coalesce((select person from memory_bindings where actor=m.actor),'person:'||m.actor)
                     from members m
                     where m.conversation=?1
                       and m.since<=?2
                       and (m.until is null or m.until>?2)
                     limit 1000",
                ))?;
                let mem_rows: Vec<(String, String)> = db(db(mstmt
                    .query_map(params![conversation, now_ms], |r| {
                        Ok((r.get(0)?, r.get(1)?))
                    }))?
                .collect())?;
                drop(mstmt);
                for (member_actor, person_id) in mem_rows {
                    let uid = member_actor
                        .rsplit_once(":user:")
                        .map(|(_, u)| u)
                        .unwrap_or(member_actor.as_str());
                    if uid == self_id {
                        continue;
                    }
                    group_roster.push((person_id, uid.to_owned()));
                }
            }
        }

        Ok(PluginCommandContext {
            sender_display_name,
            mentions,
            group_roster,
        })
    }

    /// Read-only presence & active external lock snapshot for `host/presence`.
    pub fn presence_snapshot_for_plugin(
        &self,
        now_ms: i64,
    ) -> Result<StorePresenceSnapshot, Error> {
        let c = self.db.lock().map_err(|_| Error::Unavailable)?;
        let active_lock: Option<(String, String, Option<String>)> = db(c
            .query_row(
                "select lock_id, title, location_id
                 from world_external_locks
                 where state='active' and expires_at_ms > ?1
                 order by acquired_at_ms desc, rowid desc limit 1",
                [now_ms],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional())?;
        let saved_state: Option<String> = db(c
            .query_row(
                "select state_json from world_life_state where id=1",
                [],
                |r| r.get(0),
            )
            .optional())?;
        let parsed_wl = saved_state
            .as_deref()
            .and_then(|raw| serde_json::from_str::<silian_world::WorldLifeState>(raw).ok());

        let saved_map: Option<String> = db(c
            .query_row(
                "select map_json from world_maps order by updated_at desc, rowid desc limit 1",
                [],
                |r| r.get(0),
            )
            .optional())?;
        let parsed_map = saved_map
            .as_deref()
            .and_then(|raw| serde_json::from_str::<silian_world::WorldMapPack>(raw).ok());

        let tz_offset_ms: i64 = parsed_map
            .as_ref()
            .map(|m| m.tz_offset_ms)
            .or_else(|| {
                c.query_row("select tz_offset_ms from world_head where id=1", [], |r| {
                    r.get(0)
                })
                .optional()
                .ok()
                .flatten()
            })
            .unwrap_or(silian_world::SHANGHAI_OFFSET_MS);
        let hour = silian_world::local_hour(now_ms, tz_offset_ms);

        let weather_label: Option<String> = if let Some(ref map) = parsed_map {
            let key = format!("weather:{}", map.world_id);
            let raw_w: Option<String> = db(c
                .query_row(
                    "select payload_json from world_external_anchors where anchor_key=?1",
                    [&key],
                    |r| r.get(0),
                )
                .optional())?;
            raw_w
                .as_deref()
                .and_then(|s| serde_json::from_str::<silian_world::ExternalWeatherSnapshot>(s).ok())
                .map(|w| w.format_label())
        } else {
            None
        };

        let (presence, current_activity, current_location, sleep_phase, activity_summary) =
            if let Some(ref wl) = parsed_wl {
                let p = if active_lock.is_some() {
                    "hard_busy".to_owned()
                } else {
                    wl.presence.as_str().to_owned()
                };
                let act = active_lock
                    .as_ref()
                    .map(|(_, title, _)| title.clone())
                    .or_else(|| wl.active_block.as_ref().map(|b| b.title.clone()));
                let summary = active_lock
                    .as_ref()
                    .map(|(_, title, _)| title.clone())
                    .or_else(|| wl.active_block.as_ref().map(|b| b.share_summary.clone()))
                    .or_else(|| wl.last_block_summary.clone());
                let loc = active_lock
                    .as_ref()
                    .and_then(|(_, _, loc)| loc.clone())
                    .or_else(|| Some(wl.current_location_id.clone()));
                (
                    p,
                    act,
                    loc,
                    Some(wl.sleep.phase.as_str().to_owned()),
                    summary,
                )
            } else if let Some((_, ref title, ref loc)) = active_lock {
                (
                    "hard_busy".to_owned(),
                    Some(title.clone()),
                    loc.clone(),
                    None,
                    Some(title.clone()),
                )
            } else {
                ("idle".to_owned(), None, None, None, None)
            };

        let (location_display_name, location_indoor) = match (&parsed_map, &current_location) {
            (Some(map), Some(loc_id)) => {
                if let Some(node) = silian_world::find_location(map, loc_id) {
                    (Some(node.name.clone()), Some(node.indoor))
                } else {
                    (Some(loc_id.clone()), None)
                }
            }
            (None, Some(loc_id)) => (Some(loc_id.clone()), None),
            _ => (None, None),
        };

        let lighting_band = Some(silian_world::infer_lighting_band(
            hour,
            location_indoor,
            weather_label.as_deref(),
        ));

        Ok(StorePresenceSnapshot {
            presence,
            current_activity,
            current_location,
            active_external_lock: active_lock.map(|(lid, _, _)| lid),
            now_ms,
            tz_offset_ms,
            location_display_name,
            location_indoor,
            weather_label,
            lighting_band,
            local_hour: Some(hour),
            sleep_phase,
            activity_summary,
        })
    }

    /// Enqueue an authenticated external chat message from a plugin into an isolated
    /// `plugin:<plugin_id>:<surface_id>` private conversation for L0 decision execution.
    ///
    /// Security invariants:
    /// - Conversation is strictly isolated under `plugin:<plugin_id>:<surface_id>` with
    ///   `channel_kind = 'plugin'`, so OneBot/local delivery loops never claim its actions.
    /// - When `is_owner == true`, reuses an existing `owner_actors` entry (or creates
    ///   `plugin:<plugin_id>:owner` in `owner_actors` when none is configured) so owner
    ///   gates (`is_owner_actor_public`, `speakers[].is_owner`) evaluate truthfully while
    ///   keeping the conversation isolated.
    /// - When `is_owner == false`, maps to a non-owner `plugin:<plugin_id>:sender:<sanitized>`
    ///   actor that is NEVER added to `owner_actors`.
    pub fn enqueue_plugin_inbound_message(
        &self,
        plugin_id: &str,
        surface_id: &str,
        sender_name: &str,
        is_owner: bool,
        text: &str,
        now_ms: i64,
    ) -> Result<(String, String), Error> {
        let conv_id = format!("plugin:{plugin_id}:{surface_id}");
        let route_instance = format!("plugin:{plugin_id}");
        let safe_sender: String = sender_name
            .trim()
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
            .take(48)
            .collect();
        let non_owner_actor = if safe_sender.is_empty() {
            format!("plugin:{plugin_id}:sender:guest")
        } else {
            format!("plugin:{plugin_id}:sender:{safe_sender}")
        };
        let ts = now_ms.max(0);

        self.write(|tx| {
            let actor = if is_owner {
                let existing_owner: Option<String> = db(tx
                    .query_row(
                        "select actor from owner_actors order by actor limit 1",
                        [],
                        |r| r.get(0),
                    )
                    .optional())?;
                match existing_owner {
                    Some(owner_actor) => {
                        db(tx.execute(
                            "insert or ignore into actors(id) values(?1)",
                            [&owner_actor],
                        ))?;
                        owner_actor
                    }
                    None => {
                        let fallback = format!("plugin:{plugin_id}:owner");
                        db(tx.execute("insert or ignore into actors(id) values(?1)", [&fallback]))?;
                        db(tx.execute(
                            "insert or ignore into owner_actors(actor) values(?1)",
                            [&fallback],
                        ))?;
                        fallback
                    }
                }
            } else {
                db(tx.execute(
                    "insert or ignore into actors(id) values(?1)",
                    [&non_owner_actor],
                ))?;
                non_owner_actor
            };

            db(tx.execute(
                "insert or ignore into conversations(id,kind) values(?1,'private')",
                [&conv_id],
            ))?;
            db(tx.execute(
                "insert or ignore into conversation_routes(
                    conversation,channel_kind,route_instance,self_id,peer_kind,peer_id
                 ) values(?1,'plugin',?2,'plugin','private',?3)",
                params![conv_id, route_instance, surface_id],
            ))?;
            db(tx.execute(
                "insert or ignore into members(conversation,actor,since,until) values(?1,?2,0,null)",
                params![conv_id, actor],
            ))?;

            let input_id = uid();
            let event_id = uid();
            let client_key = format!("plugin:{plugin_id}:{input_id}");
            db(tx.execute(
                "insert into inbox(input_id,instance,actor,conversation,client_key,payload,received_at)
                 values(?1,?2,?3,?4,?5,?6,?7)",
                params![input_id, route_instance, actor, conv_id, client_key, text, ts],
            ))?;
            db(tx.execute(
                "update conversations set head=head+1 where id=?1",
                [&conv_id],
            ))?;
            db(tx.execute(
                "insert into events(message_id,conversation,seq,input_id,kind,body,occurred_at,audience_version)
                 select ?1,id,head,?2,'user_message',?3,?4,audience_version
                 from conversations where id=?5",
                params![event_id, input_id, text, ts, conv_id],
            ))?;
            db(tx.execute(
                "insert into event_readers
                 select distinct ?1,actor
                 from members
                 where conversation=?2 and since<=?3 and (until is null or until>?3)",
                params![event_id, conv_id, ts],
            ))?;
            Ok((input_id, conv_id))
        })
    }

    /// Mark a plugin inbound turn's delivery action confirmed once returned synchronously to the plugin.
    pub fn settle_plugin_inbound_delivery(&self, action_id: &str) -> Result<(), Error> {
        self.write(|tx| {
            db(tx.execute(
                "update delivery
                 set state='confirmed', receipt='plugin_inbound_returned'
                 where action=?1 and state='pending'",
                [action_id],
            ))?;
            Ok(())
        })
    }

    /// Inspect whether a plugin inbound `input_id` has reached a terminal disposition, returning
    /// `(disposition, optional_reply_text)` when finished.
    pub fn read_plugin_inbound_outcome(
        &self,
        input_id: &str,
    ) -> Result<Option<(String, Option<String>)>, Error> {
        let c = self.db.lock().map_err(|_| Error::Unavailable)?;
        let disp: Option<String> = db(c
            .query_row(
                "select disposition from inbox where input_id=?1",
                [input_id],
                |r| r.get(0),
            )
            .optional())?;
        let Some(disposition) = disp else {
            return Ok(Some(("missing".into(), None)));
        };
        if matches!(
            disposition.as_str(),
            "replied" | "silent" | "denied" | "skipped" | "filtered" | "deferred" | "recalled"
        ) {
            let reply_text = if disposition == "replied" {
                db(c.query_row(
                    "select body from events
                         where input_id=?1 and kind='assistant_message'
                         order by seq desc limit 1",
                    [input_id],
                    |r| r.get::<_, String>(0),
                )
                .optional())?
            } else {
                None
            };
            Ok(Some((disposition, reply_text)))
        } else {
            Ok(None)
        }
    }
}
