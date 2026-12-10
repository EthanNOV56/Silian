//! SQLite `v19` persistence for `provider_sources`, `model_instances`,
//! `model_routing_slots`, and `network_proxy_config`.

use super::*;
use rusqlite::{Connection, OptionalExtension, Transaction, params};
use silian_protocol::{
    AuthMode, Error, GlobalProxyMode, ModelCapability, ModelInstanceRow, ModelRoutingSlotRow,
    NetworkProxyConfigDto, ProviderProtocol, ProviderSourceRow, ProviderStoreState, ProxyMode,
    SlotBindingMode,
};

fn load_sources_conn(conn: &Connection) -> Result<Vec<ProviderSourceRow>, Error> {
    let mut stmt = db(conn.prepare(
        "SELECT source_id, display_name, protocol, base_url, auth_mode, api_key_env,
                api_key_ciphertext, api_key_nonce, api_key_hint, proxy_mode, proxy_url,
                allow_private_endpoint, allow_private_data, default_timeout_ms,
                custom_headers_json, enabled, created_at_ms, updated_at_ms
         FROM provider_sources
         ORDER BY source_id ASC",
    ))?;
    let rows = db(stmt.query_map([], |r| {
        let proto_s: String = r.get(2)?;
        let auth_s: String = r.get(4)?;
        let proxy_s: String = r.get(9)?;
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, String>(1)?,
            proto_s,
            r.get::<_, String>(3)?,
            auth_s,
            r.get::<_, String>(5)?,
            r.get::<_, Option<Vec<u8>>>(6)?,
            r.get::<_, Option<Vec<u8>>>(7)?,
            r.get::<_, String>(8)?,
            proxy_s,
            r.get::<_, String>(10)?,
            r.get::<_, i64>(11)?,
            r.get::<_, i64>(12)?,
            r.get::<_, i64>(13)?,
            r.get::<_, String>(14)?,
            r.get::<_, i64>(15)?,
            r.get::<_, i64>(16)?,
            r.get::<_, i64>(17)?,
        ))
    }))?;
    let mut out = Vec::new();
    for item in rows {
        let (
            source_id,
            display_name,
            proto_s,
            base_url,
            auth_s,
            api_key_env,
            api_key_ciphertext,
            api_key_nonce,
            api_key_hint,
            proxy_s,
            proxy_url,
            allow_private_endpoint,
            allow_private_data,
            default_timeout_ms,
            custom_headers_json,
            enabled,
            created_at_ms,
            updated_at_ms,
        ) = db(item)?;
        let protocol = ProviderProtocol::parse(&proto_s).ok_or(Error::Invalid)?;
        let auth_mode = AuthMode::parse(&auth_s).ok_or(Error::Invalid)?;
        let proxy_mode = ProxyMode::parse(&proxy_s).ok_or(Error::Invalid)?;
        out.push(ProviderSourceRow {
            source_id,
            display_name,
            protocol,
            base_url,
            auth_mode,
            api_key_env,
            api_key_ciphertext,
            api_key_nonce,
            api_key_hint,
            proxy_mode,
            proxy_url,
            allow_private_endpoint: allow_private_endpoint != 0,
            allow_private_data: allow_private_data != 0,
            default_timeout_ms: u64::try_from(default_timeout_ms.max(1_000)).unwrap_or(30_000),
            custom_headers_json,
            enabled: enabled != 0,
            created_at_ms,
            updated_at_ms,
        });
    }
    Ok(out)
}

fn load_models_conn(conn: &Connection) -> Result<Vec<ModelInstanceRow>, Error> {
    let mut stmt = db(conn.prepare(
        "SELECT model_id, source_id, display_name, remote_model, capability,
                max_context_tokens, max_output_tokens, embedding_dimension,
                default_params_json, enabled, created_at_ms, updated_at_ms
         FROM model_instances
         ORDER BY model_id ASC",
    ))?;
    let rows = db(stmt.query_map([], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, String>(2)?,
            r.get::<_, String>(3)?,
            r.get::<_, String>(4)?,
            r.get::<_, i64>(5)?,
            r.get::<_, i64>(6)?,
            r.get::<_, i64>(7)?,
            r.get::<_, String>(8)?,
            r.get::<_, i64>(9)?,
            r.get::<_, i64>(10)?,
            r.get::<_, i64>(11)?,
        ))
    }))?;
    let mut out = Vec::new();
    for item in rows {
        let (
            model_id,
            source_id,
            display_name,
            remote_model,
            cap_s,
            max_context_tokens,
            max_output_tokens,
            embedding_dimension,
            default_params_json,
            enabled,
            created_at_ms,
            updated_at_ms,
        ) = db(item)?;
        let capability = ModelCapability::parse(&cap_s).ok_or(Error::Invalid)?;
        out.push(ModelInstanceRow {
            model_id,
            source_id,
            display_name,
            remote_model,
            capability,
            max_context_tokens: u32::try_from(max_context_tokens.max(0)).unwrap_or(0),
            max_output_tokens: u32::try_from(max_output_tokens.max(0)).unwrap_or(2048),
            embedding_dimension: usize::try_from(embedding_dimension.max(0)).unwrap_or(0),
            default_params_json,
            enabled: enabled != 0,
            created_at_ms,
            updated_at_ms,
        });
    }
    Ok(out)
}

fn load_routing_conn(conn: &Connection) -> Result<Vec<ModelRoutingSlotRow>, Error> {
    let mut stmt = db(conn.prepare(
        "SELECT slot_key, binding_mode, model_id, overrides_json, updated_at_ms, updated_by
         FROM model_routing_slots
         ORDER BY slot_key ASC",
    ))?;
    let rows = db(stmt.query_map([], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, Option<String>>(2)?,
            r.get::<_, String>(3)?,
            r.get::<_, i64>(4)?,
            r.get::<_, String>(5)?,
        ))
    }))?;
    let mut out = Vec::new();
    for item in rows {
        let (slot_key, mode_s, model_id, overrides_json, updated_at_ms, updated_by) = db(item)?;
        let binding_mode = SlotBindingMode::parse(&mode_s).ok_or(Error::Invalid)?;
        out.push(ModelRoutingSlotRow {
            slot_key,
            binding_mode,
            model_id,
            overrides_json,
            updated_at_ms,
            updated_by,
        });
    }
    Ok(out)
}

fn load_network_conn(conn: &Connection) -> Result<NetworkProxyConfigDto, Error> {
    let row = db(conn
        .query_row(
            "SELECT default_proxy_mode, default_proxy_url, no_proxy, sidecar_forward_env,
                    updated_at_ms, updated_by
             FROM network_proxy_config WHERE id = 1",
            [],
            |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, i64>(3)?,
                    r.get::<_, i64>(4)?,
                    r.get::<_, String>(5)?,
                ))
            },
        )
        .optional())?;
    let Some((mode_s, url, no_proxy, forward, updated_at_ms, updated_by)) = row else {
        return Ok(NetworkProxyConfigDto::default());
    };
    let default_proxy_mode = GlobalProxyMode::parse(&mode_s).unwrap_or_default();
    Ok(NetworkProxyConfigDto {
        default_proxy_mode,
        default_proxy_url: url,
        no_proxy,
        sidecar_forward_env: forward != 0,
        updated_at_ms,
        updated_by,
    })
}

fn upsert_source_in_tx(tx: &Transaction, row: &ProviderSourceRow) -> Result<(), Error> {
    db(tx.execute(
        "INSERT INTO provider_sources(
            source_id, display_name, protocol, base_url, auth_mode, api_key_env,
            api_key_ciphertext, api_key_nonce, api_key_hint, proxy_mode, proxy_url,
            allow_private_endpoint, allow_private_data, default_timeout_ms,
            custom_headers_json, enabled, created_at_ms, updated_at_ms
         ) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18)
         ON CONFLICT(source_id) DO UPDATE SET
            display_name = excluded.display_name,
            protocol = excluded.protocol,
            base_url = excluded.base_url,
            auth_mode = excluded.auth_mode,
            api_key_env = excluded.api_key_env,
            api_key_ciphertext = excluded.api_key_ciphertext,
            api_key_nonce = excluded.api_key_nonce,
            api_key_hint = excluded.api_key_hint,
            proxy_mode = excluded.proxy_mode,
            proxy_url = excluded.proxy_url,
            allow_private_endpoint = excluded.allow_private_endpoint,
            allow_private_data = excluded.allow_private_data,
            default_timeout_ms = excluded.default_timeout_ms,
            custom_headers_json = excluded.custom_headers_json,
            enabled = excluded.enabled,
            updated_at_ms = excluded.updated_at_ms",
        params![
            row.source_id,
            row.display_name,
            row.protocol.as_str(),
            row.base_url,
            row.auth_mode.as_str(),
            row.api_key_env,
            row.api_key_ciphertext,
            row.api_key_nonce,
            row.api_key_hint,
            row.proxy_mode.as_str(),
            row.proxy_url,
            i64::from(row.allow_private_endpoint),
            i64::from(row.allow_private_data),
            i64::try_from(row.default_timeout_ms).unwrap_or(30_000),
            row.custom_headers_json,
            i64::from(row.enabled),
            row.created_at_ms,
            row.updated_at_ms,
        ],
    ))?;
    Ok(())
}

fn upsert_model_in_tx(tx: &Transaction, row: &ModelInstanceRow) -> Result<(), Error> {
    db(tx.execute(
        "INSERT INTO model_instances(
            model_id, source_id, display_name, remote_model, capability,
            max_context_tokens, max_output_tokens, embedding_dimension,
            default_params_json, enabled, created_at_ms, updated_at_ms
         ) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12)
         ON CONFLICT(model_id) DO UPDATE SET
            source_id = excluded.source_id,
            display_name = excluded.display_name,
            remote_model = excluded.remote_model,
            capability = excluded.capability,
            max_context_tokens = excluded.max_context_tokens,
            max_output_tokens = excluded.max_output_tokens,
            embedding_dimension = excluded.embedding_dimension,
            default_params_json = excluded.default_params_json,
            enabled = excluded.enabled,
            updated_at_ms = excluded.updated_at_ms",
        params![
            row.model_id,
            row.source_id,
            row.display_name,
            row.remote_model,
            row.capability.as_str(),
            i64::from(row.max_context_tokens),
            i64::from(row.max_output_tokens),
            i64::try_from(row.embedding_dimension).unwrap_or(0),
            row.default_params_json,
            i64::from(row.enabled),
            row.created_at_ms,
            row.updated_at_ms,
        ],
    ))?;
    Ok(())
}

fn upsert_routing_slot_in_tx(tx: &Transaction, row: &ModelRoutingSlotRow) -> Result<(), Error> {
    db(tx.execute(
        "INSERT INTO model_routing_slots(
            slot_key, binding_mode, model_id, overrides_json, updated_at_ms, updated_by
         ) VALUES (?1,?2,?3,?4,?5,?6)
         ON CONFLICT(slot_key) DO UPDATE SET
            binding_mode = excluded.binding_mode,
            model_id = excluded.model_id,
            overrides_json = excluded.overrides_json,
            updated_at_ms = excluded.updated_at_ms,
            updated_by = excluded.updated_by",
        params![
            row.slot_key,
            row.binding_mode.as_str(),
            row.model_id,
            row.overrides_json,
            row.updated_at_ms,
            row.updated_by,
        ],
    ))?;
    Ok(())
}

fn save_network_in_tx(tx: &Transaction, cfg: &NetworkProxyConfigDto) -> Result<(), Error> {
    db(tx.execute(
        "INSERT INTO network_proxy_config(
            id, default_proxy_mode, default_proxy_url, no_proxy,
            sidecar_forward_env, updated_at_ms, updated_by
         ) VALUES (1, ?1, ?2, ?3, ?4, ?5, ?6)
         ON CONFLICT(id) DO UPDATE SET
            default_proxy_mode = excluded.default_proxy_mode,
            default_proxy_url = excluded.default_proxy_url,
            no_proxy = excluded.no_proxy,
            sidecar_forward_env = excluded.sidecar_forward_env,
            updated_at_ms = excluded.updated_at_ms,
            updated_by = excluded.updated_by",
        params![
            cfg.default_proxy_mode.as_str(),
            cfg.default_proxy_url,
            cfg.no_proxy,
            i64::from(cfg.sidecar_forward_env),
            cfg.updated_at_ms,
            cfg.updated_by,
        ],
    ))?;
    Ok(())
}

impl Store {
    /// Load full `v19` provider hub & network proxy state outside any write transaction.
    pub fn load_provider_store_state(&self) -> Result<ProviderStoreState, Error> {
        let c = self.db.lock().map_err(|_| Error::Unavailable)?;
        let sources = load_sources_conn(&c)?;
        let models = load_models_conn(&c)?;
        let routing = load_routing_conn(&c)?;
        let network = load_network_conn(&c)?;
        Ok(ProviderStoreState {
            sources,
            models,
            routing,
            network,
        })
    }

    pub fn provider_source_count(&self) -> Result<i64, Error> {
        let c = self.db.lock().map_err(|_| Error::Unavailable)?;
        db(c.query_row("SELECT COUNT(*) FROM provider_sources", [], |r| r.get(0)))
    }

    /// One-time seed import from legacy `format = 2` TOML when `provider_sources` is empty.
    /// Returns `Ok(true)` if seeded, `Ok(false)` if DB already has sources (skipped).
    pub fn seed_provider_store_if_empty(
        &self,
        state: &ProviderStoreState,
        now_ms: i64,
    ) -> Result<bool, Error> {
        self.write(|tx| {
            let count: i64 =
                db(tx.query_row("SELECT COUNT(*) FROM provider_sources", [], |r| r.get(0)))?;
            if count > 0 {
                return Ok(false);
            }
            for src in &state.sources {
                upsert_source_in_tx(tx, src)?;
            }
            for model in &state.models {
                upsert_model_in_tx(tx, model)?;
            }
            for slot in &state.routing {
                upsert_routing_slot_in_tx(tx, slot)?;
            }
            save_network_in_tx(tx, &state.network)?;
            decision::append(
                tx,
                serde_json::json!({
                    "provider_seed_import": true,
                    "sources": state.sources.len(),
                    "models": state.models.len(),
                    "slots": state.routing.len(),
                    "at": now_ms,
                }),
            )?;
            Ok(true)
        })
    }

    pub fn create_provider_source_row(&self, row: &ProviderSourceRow) -> Result<(), Error> {
        self.write(|tx| {
            let exists: bool = db(tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM provider_sources WHERE source_id = ?1)",
                [&row.source_id],
                |r| r.get(0),
            ))?;
            if exists {
                return Err(Error::Conflict);
            }
            upsert_source_in_tx(tx, row)?;
            Ok(())
        })
    }

    pub fn update_provider_source_row(&self, row: &ProviderSourceRow) -> Result<(), Error> {
        self.write(|tx| {
            let exists: bool = db(tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM provider_sources WHERE source_id = ?1)",
                [&row.source_id],
                |r| r.get(0),
            ))?;
            if !exists {
                return Err(Error::Missing);
            }
            upsert_source_in_tx(tx, row)?;
            Ok(())
        })
    }

    pub fn delete_provider_source_row(&self, source_id: &str) -> Result<(), Error> {
        self.write(|tx| {
            let exists: bool = db(tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM provider_sources WHERE source_id = ?1)",
                [source_id],
                |r| r.get(0),
            ))?;
            if !exists {
                return Err(Error::Missing);
            }
            let child_models: i64 = db(tx.query_row(
                "SELECT COUNT(*) FROM model_instances WHERE source_id = ?1",
                [source_id],
                |r| r.get(0),
            ))?;
            if child_models > 0 {
                return Err(Error::Conflict);
            }
            match tx.execute(
                "DELETE FROM provider_sources WHERE source_id = ?1",
                [source_id],
            ) {
                Ok(_) => Ok(()),
                Err(rusqlite::Error::SqliteFailure(e, _))
                    if e.code == rusqlite::ErrorCode::ConstraintViolation =>
                {
                    Err(Error::Conflict)
                }
                Err(_) => Err(Error::Unavailable),
            }
        })
    }

    pub fn create_model_instance_row(&self, row: &ModelInstanceRow) -> Result<(), Error> {
        self.write(|tx| {
            let exists: bool = db(tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM model_instances WHERE model_id = ?1)",
                [&row.model_id],
                |r| r.get(0),
            ))?;
            if exists {
                return Err(Error::Conflict);
            }
            let src_exists: bool = db(tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM provider_sources WHERE source_id = ?1)",
                [&row.source_id],
                |r| r.get(0),
            ))?;
            if !src_exists {
                return Err(Error::Invalid);
            }
            upsert_model_in_tx(tx, row)?;
            Ok(())
        })
    }

    pub fn update_model_instance_row(&self, row: &ModelInstanceRow) -> Result<(), Error> {
        self.write(|tx| {
            let exists: bool = db(tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM model_instances WHERE model_id = ?1)",
                [&row.model_id],
                |r| r.get(0),
            ))?;
            if !exists {
                return Err(Error::Missing);
            }
            let src_exists: bool = db(tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM provider_sources WHERE source_id = ?1)",
                [&row.source_id],
                |r| r.get(0),
            ))?;
            if !src_exists {
                return Err(Error::Invalid);
            }
            upsert_model_in_tx(tx, row)?;
            Ok(())
        })
    }

    pub fn delete_model_instance_row(&self, model_id: &str) -> Result<(), Error> {
        self.write(|tx| {
            let exists: bool = db(tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM model_instances WHERE model_id = ?1)",
                [model_id],
                |r| r.get(0),
            ))?;
            if !exists {
                return Err(Error::Missing);
            }
            let refs: i64 = db(tx.query_row(
                "SELECT COUNT(*) FROM model_routing_slots WHERE model_id = ?1",
                [model_id],
                |r| r.get(0),
            ))?;
            if refs > 0 {
                return Err(Error::Conflict);
            }
            match tx.execute(
                "DELETE FROM model_instances WHERE model_id = ?1",
                [model_id],
            ) {
                Ok(_) => Ok(()),
                Err(rusqlite::Error::SqliteFailure(e, _))
                    if e.code == rusqlite::ErrorCode::ConstraintViolation =>
                {
                    Err(Error::Conflict)
                }
                Err(_) => Err(Error::Unavailable),
            }
        })
    }

    pub fn save_routing_slots_batch(&self, rows: &[ModelRoutingSlotRow]) -> Result<(), Error> {
        self.write(|tx| {
            for row in rows {
                upsert_routing_slot_in_tx(tx, row)?;
            }
            Ok(())
        })
    }

    pub fn save_network_proxy_config(&self, cfg: &NetworkProxyConfigDto) -> Result<(), Error> {
        self.write(|tx| save_network_in_tx(tx, cfg))
    }

    pub fn load_network_proxy_config(&self) -> Result<NetworkProxyConfigDto, Error> {
        let c = self.db.lock().map_err(|_| Error::Unavailable)?;
        load_network_conn(&c)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_source(id: &str) -> ProviderSourceRow {
        ProviderSourceRow {
            source_id: id.into(),
            display_name: "Synthetic Source".into(),
            protocol: ProviderProtocol::OpenaiCompatible,
            base_url: "https://api.example.com/v1".into(),
            auth_mode: AuthMode::Encrypted,
            api_key_env: String::new(),
            api_key_ciphertext: Some(vec![0xDE, 0xAD, 0xBE, 0xEF]),
            api_key_nonce: Some(vec![0x11; 12]),
            api_key_hint: "sk-...7890".into(),
            proxy_mode: ProxyMode::Inherit,
            proxy_url: String::new(),
            allow_private_endpoint: false,
            allow_private_data: true,
            default_timeout_ms: 30_000,
            custom_headers_json: "{}".into(),
            enabled: true,
            created_at_ms: 100,
            updated_at_ms: 100,
        }
    }

    fn sample_model(mid: &str, sid: &str) -> ModelInstanceRow {
        ModelInstanceRow {
            model_id: mid.into(),
            source_id: sid.into(),
            display_name: "Synthetic Model".into(),
            remote_model: "synthetic-chat-1".into(),
            capability: ModelCapability::Chat,
            max_context_tokens: 8192,
            max_output_tokens: 1024,
            embedding_dimension: 0,
            default_params_json: "{}".into(),
            enabled: true,
            created_at_ms: 100,
            updated_at_ms: 100,
        }
    }

    #[test]
    fn v19_provider_tables_crud_restrict_fk_and_seed_once() {
        let dir =
            std::env::temp_dir().join(format!("silian-v19-prov-{}", uuid::Uuid::new_v4().simple()));
        let store = Store::open(&dir).unwrap();

        // Confirm schema user_version == 19 and all 4 v19 tables exist
        {
            let c = store.db.lock().unwrap();
            let ver: i64 = c
                .query_row("PRAGMA user_version", [], |r| r.get(0))
                .unwrap();
            assert_eq!(ver, CURRENT_SCHEMA_VERSION);
            for tbl in [
                "provider_sources",
                "model_instances",
                "model_routing_slots",
                "network_proxy_config",
            ] {
                let exists: bool = c
                    .query_row(
                        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name=?1)",
                        [tbl],
                        |r| r.get(0),
                    )
                    .unwrap();
                assert!(exists, "v19 table {tbl} missing");
            }
        }

        // Seed once when empty; second seed attempt is a no-op
        let seed_a = ProviderStoreState {
            sources: vec![sample_source("src-1")],
            models: vec![sample_model("m-1", "src-1")],
            routing: vec![ModelRoutingSlotRow {
                slot_key: "role.express".into(),
                binding_mode: SlotBindingMode::Explicit,
                model_id: Some("m-1".into()),
                overrides_json: "{}".into(),
                updated_at_ms: 100,
                updated_by: "seed".into(),
            }],
            network: NetworkProxyConfigDto::default(),
        };
        assert!(store.seed_provider_store_if_empty(&seed_a, 100).unwrap());

        let seed_b = ProviderStoreState {
            sources: vec![sample_source("src-2")],
            models: vec![],
            routing: vec![],
            network: NetworkProxyConfigDto::default(),
        };
        assert!(!store.seed_provider_store_if_empty(&seed_b, 200).unwrap());
        assert_eq!(store.provider_source_count().unwrap(), 1);

        // Referential integrity: ON DELETE RESTRICT returns Error::Conflict
        assert_eq!(
            store.delete_provider_source_row("src-1"),
            Err(Error::Conflict)
        );
        assert_eq!(store.delete_model_instance_row("m-1"), Err(Error::Conflict));

        // Verify direct SQL rows in provider_sources store only ciphertext + masked hint
        {
            let c = store.db.lock().unwrap();
            let (hint, ct_len, nonce_len): (String, i64, i64) = c
                .query_row(
                    "SELECT api_key_hint, length(api_key_ciphertext), length(api_key_nonce) FROM provider_sources WHERE source_id='src-1'",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .unwrap();
            assert_eq!(hint, "sk-...7890");
            assert_eq!(ct_len, 4);
            assert_eq!(nonce_len, 12);
        }

        // Network proxy roundtrip
        let net = NetworkProxyConfigDto {
            default_proxy_mode: GlobalProxyMode::Explicit,
            default_proxy_url: "socks5h://127.0.0.1:1080".into(),
            no_proxy: "127.0.0.1,localhost".into(),
            sidecar_forward_env: false,
            updated_at_ms: 300,
            updated_by: "admin".into(),
        };
        store.save_network_proxy_config(&net).unwrap();
        assert_eq!(store.load_network_proxy_config().unwrap(), net);

        drop(store);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
