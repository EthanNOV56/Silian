//! SQLite `v21` persistence and live hot-apply helpers for `runtime_settings`
//! (`memory`, `onebot`, `logging`, `outbound_media`).

use super::*;
use std::collections::BTreeMap;

const VALID_SECTIONS: [&str; 4] = ["memory", "onebot", "logging", "outbound_media"];

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RuntimeSettingRow {
    pub section: String,
    pub config_json: String,
    pub updated_at: i64,
    pub updated_by: String,
}

fn validate_section(section: &str) -> Result<(), Error> {
    if VALID_SECTIONS.contains(&section) {
        Ok(())
    } else {
        Err(Error::Invalid)
    }
}

impl Store {
    /// Sync startup config for a `runtime_settings` section:
    /// - When the row is absent or `updated_by != 'admin'`, writes the startup config JSON
    ///   (`updated_by = 'config'`) and returns the stored row.
    /// - When `updated_by == 'admin'`, preserves the admin override in SQLite and returns it
    ///   so the runtime can immediately restore and hot-apply the persisted override.
    pub fn sync_runtime_settings_from_config(
        &self,
        section: &str,
        config_json: &str,
        now_ms: i64,
    ) -> Result<RuntimeSettingRow, Error> {
        validate_section(section)?;
        self.write(|tx| {
            let existing: Option<(String, i64, String)> = db(tx
                .query_row(
                    "select config_json, updated_at, updated_by from runtime_settings where section=?1",
                    [section],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .optional())?;
            if let Some((stored_json, updated_at, updated_by)) = existing
                && updated_by == "admin"
            {
                return Ok(RuntimeSettingRow {
                    section: section.to_owned(),
                    config_json: stored_json,
                    updated_at,
                    updated_by,
                });
            }
            db(tx.execute(
                "insert into runtime_settings(section, config_json, updated_at, updated_by)
                 values(?1, ?2, ?3, 'config')
                 on conflict(section) do update set
                   config_json=excluded.config_json,
                   updated_at=excluded.updated_at,
                   updated_by='config'",
                params![section, config_json, now_ms],
            ))?;
            Ok(RuntimeSettingRow {
                section: section.to_owned(),
                config_json: config_json.to_owned(),
                updated_at: now_ms,
                updated_by: "config".into(),
            })
        })
    }

    pub fn load_runtime_settings_section(
        &self,
        section: &str,
    ) -> Result<Option<RuntimeSettingRow>, Error> {
        validate_section(section)?;
        let c = self.db.lock().map_err(|_| Error::Unavailable)?;
        let row: Option<(String, i64, String)> = db(c
            .query_row(
                "select config_json, updated_at, updated_by from runtime_settings where section=?1",
                [section],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional())?;
        Ok(
            row.map(|(config_json, updated_at, updated_by)| RuntimeSettingRow {
                section: section.to_owned(),
                config_json,
                updated_at,
                updated_by,
            }),
        )
    }

    pub fn load_all_runtime_settings(&self) -> Result<BTreeMap<String, RuntimeSettingRow>, Error> {
        let c = self.db.lock().map_err(|_| Error::Unavailable)?;
        let mut stmt = db(c.prepare(
            "select section, config_json, updated_at, updated_by from runtime_settings order by section",
        ))?;
        let rows: Vec<RuntimeSettingRow> = db(db(stmt.query_map([], |r| {
            Ok(RuntimeSettingRow {
                section: r.get(0)?,
                config_json: r.get(1)?,
                updated_at: r.get(2)?,
                updated_by: r.get(3)?,
            })
        }))?
        .collect())?;
        let mut map = BTreeMap::new();
        for row in rows {
            map.insert(row.section.clone(), row);
        }
        Ok(map)
    }

    pub fn save_runtime_settings_admin(
        &self,
        section: &str,
        config_json: &str,
        now_ms: i64,
    ) -> Result<RuntimeSettingRow, Error> {
        validate_section(section)?;
        self.write(|tx| {
            db(tx.execute(
                "insert into runtime_settings(section, config_json, updated_at, updated_by)
                 values(?1, ?2, ?3, 'admin')
                 on conflict(section) do update set
                   config_json=excluded.config_json,
                   updated_at=excluded.updated_at,
                   updated_by='admin'",
                params![section, config_json, now_ms],
            ))?;
            Ok(RuntimeSettingRow {
                section: section.to_owned(),
                config_json: config_json.to_owned(),
                updated_at: now_ms,
                updated_by: "admin".into(),
            })
        })
    }

    /// Hot-apply `OneBotBehaviorConfig` to `access_policy.private_chat_enabled` and all
    /// live in-memory `onebot_routes` policies so subsequent turns/ingests observe the update immediately.
    pub fn apply_onebot_behavior_config(
        &self,
        cfg: &OneBotBehaviorConfig,
        now_ms: i64,
    ) -> Result<(), Error> {
        cfg.validate().map_err(|_| Error::Invalid)?;
        self.write(|tx| {
            db(tx.execute(
                "insert into access_policy(id, private_chat_enabled, auto_record_pending, updated_at, updated_by)
                 values(1, ?1, 1, ?2, 'admin')
                 on conflict(id) do update set
                   private_chat_enabled=excluded.private_chat_enabled,
                   updated_at=excluded.updated_at,
                   updated_by='admin'",
                params![i64::from(cfg.private_chat_enabled), now_ms],
            ))?;
            Ok(())
        })?;
        let batching = cfg.to_batching_config();
        if let Ok(mut routes) = self.onebot_routes.lock() {
            for policy in routes.values_mut() {
                policy.private_chat_enabled = cfg.private_chat_enabled;
                policy.group_require_mention = cfg.group_require_mention;
                policy.group_cooldown_ms = cfg.group_cooldown_ms;
                policy.batching = batching;
            }
        }
        self.invalidate_cache();
        Ok(())
    }

    /// Inspect the live in-memory `OneBotBehaviorConfig` from the primary registered route.
    pub fn current_onebot_behavior_config(&self) -> Option<OneBotBehaviorConfig> {
        let routes = self.onebot_routes.lock().ok()?;
        let policy = routes.values().next()?;
        Some(OneBotBehaviorConfig::from_parts(
            policy.private_chat_enabled,
            policy.group_require_mention,
            policy.group_cooldown_ms,
            policy.batching,
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("silian-v21-{tag}-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn v21_runtime_settings_sync_admin_override_and_onebot_hot_apply() {
        let dir = temp_dir("rt-settings");
        let store = Store::open(&dir).unwrap();
        let ver: i64 = store
            .db
            .lock()
            .unwrap()
            .query_row("pragma user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(ver, CURRENT_SCHEMA_VERSION);

        let route = Route {
            instance: "qq".into(),
            self_id: "10001".into(),
        };
        store
            .configure_onebot_route(route, &["20001".into()], &["30001".into()], false, 0)
            .unwrap();

        let startup_ob = OneBotBehaviorConfig::default();
        let startup_json = serde_json::to_string(&startup_ob).unwrap();
        let synced = store
            .sync_runtime_settings_from_config("onebot", &startup_json, 1_000)
            .unwrap();
        assert_eq!(synced.updated_by, "config");

        let admin_ob = OneBotBehaviorConfig {
            private_chat_enabled: false,
            group_require_mention: true,
            group_cooldown_ms: 4_500,
            private_debounce_ms: 1_800,
            private_typing_extend_ms: 4_200,
            private_max_wait_ms: 11_000,
            group_batch_window_ms: 1_200,
            group_batch_max_messages: 8,
            group_natural_join: true,
            group_followup_window_ms: 60_000,
            group_density_window_ms: 240_000,
            group_density_max_replies: 5,
            group_fatigue_halflife_ms: 180_000,
        };
        let admin_json = serde_json::to_string(&admin_ob).unwrap();
        let saved = store
            .save_runtime_settings_admin("onebot", &admin_json, 2_000)
            .unwrap();
        assert_eq!(saved.updated_by, "admin");
        store
            .apply_onebot_behavior_config(&admin_ob, 2_000)
            .unwrap();

        let live = store.current_onebot_behavior_config().unwrap();
        assert_eq!(live, admin_ob);

        // Subsequent startup sync MUST preserve the admin override!
        let after_restart = store
            .sync_runtime_settings_from_config("onebot", &startup_json, 3_000)
            .unwrap();
        assert_eq!(after_restart.updated_by, "admin");
        assert_eq!(after_restart.config_json, admin_json);

        let all = store.load_all_runtime_settings().unwrap();
        assert!(all.contains_key("onebot"));
        assert!(store.load_runtime_settings_section("invalid").is_err());

        drop(store);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
