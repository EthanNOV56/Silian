//! Persistence helpers for `v20` persistent global mood (`persona_mood_state`) and
//! independent self-protection gates (`social_protection_gates`, treating Owner identically).

use super::*;
use serde_json::{Value, json};
use silian_world::{
    MoodImpulse, MoodPhysiologyInput, PersistentMoodState, Presence, ProtectionGateLevel,
    apply_mood_impulse, decay_mood, decay_strike_points, physiology_equilibrium,
};

pub(super) fn load_or_init_persistent_mood_in_tx(
    tx: &Transaction,
    now_ms: i64,
) -> Result<PersistentMoodState, Error> {
    let row: Option<PersistentMoodState> = db(tx
        .query_row(
            "select valence_bp, arousal_bp, stress_carry_bp, last_event_tag, updated_at_ms
             from persona_mood_state where id=1",
            [],
            |r| {
                Ok(PersistentMoodState {
                    valence_bp: r.get(0)?,
                    arousal_bp: r.get(1)?,
                    stress_carry_bp: r.get(2)?,
                    last_event_tag: r.get(3)?,
                    updated_at_ms: r.get(4)?,
                })
            },
        )
        .optional())?;
    if let Some(st) = row {
        return Ok(st);
    }
    let init = PersistentMoodState {
        updated_at_ms: now_ms,
        ..Default::default()
    };
    save_persistent_mood_in_tx(tx, &init)?;
    Ok(init)
}

pub(super) fn save_persistent_mood_in_tx(
    tx: &Transaction,
    state: &PersistentMoodState,
) -> Result<(), Error> {
    db(tx.execute(
        "insert into persona_mood_state(id, valence_bp, arousal_bp, stress_carry_bp, last_event_tag, updated_at_ms)
         values(1, ?1, ?2, ?3, ?4, ?5)
         on conflict(id) do update set
           valence_bp=excluded.valence_bp,
           arousal_bp=excluded.arousal_bp,
           stress_carry_bp=excluded.stress_carry_bp,
           last_event_tag=excluded.last_event_tag,
           updated_at_ms=excluded.updated_at_ms",
        params![
            state.valence_bp.clamp(-10_000, 10_000),
            state.arousal_bp.clamp(0, 10_000),
            state.stress_carry_bp.clamp(0, 10_000),
            state.last_event_tag,
            state.updated_at_ms,
        ],
    ))?;
    Ok(())
}

pub(super) fn apply_mood_impulse_in_tx(
    tx: &Transaction,
    impulse: MoodImpulse,
    now_ms: i64,
) -> Result<PersistentMoodState, Error> {
    let current = load_or_init_persistent_mood_in_tx(tx, now_ms)?;
    let wl = super::world_life::load_saved_life_state_in_tx(tx)?;
    let phys = match wl.as_ref() {
        Some(st) => MoodPhysiologyInput::from_world_life(st, false, false),
        None => MoodPhysiologyInput::neutral(Presence::Idle, false, false),
    };
    let eq = physiology_equilibrium(&phys);
    let next = apply_mood_impulse(&current, &eq, impulse, now_ms);
    save_persistent_mood_in_tx(tx, &next)?;
    Ok(next)
}

/// Load the effective protection gate level for `person_id` at `now_ms`.
/// - `admin`-set gates never auto-decay.
/// - Auto-escalated `Block` stays active until cleared by Admin WebUI (`set_protection_gate(..., None)`).
/// - Auto-escalated `Warning` / `Firm` / `Disengage` decay strike points with a 24h half-life.
pub(super) fn load_protection_gate_in_tx(
    tx: &Transaction,
    person_id: &str,
    now_ms: i64,
) -> Result<ProtectionGateLevel, Error> {
    type GateRow = (String, i32, String, i64);
    let row: Option<GateRow> = db(tx
        .query_row(
            "select gate_level, strike_points, source, escalated_at_ms
             from social_protection_gates where person_id=?1",
            [person_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .optional())?;
    let Some((raw_level, strike_points, source, escalated_at_ms)) = row else {
        return Ok(ProtectionGateLevel::None);
    };
    let stored = ProtectionGateLevel::parse(&raw_level).unwrap_or(ProtectionGateLevel::None);
    if source == "admin" || stored == ProtectionGateLevel::Block {
        return Ok(stored);
    }
    let decayed_pts = decay_strike_points(strike_points, escalated_at_ms, now_ms);
    Ok(ProtectionGateLevel::from_strike_points(decayed_pts))
}

/// Escalate `social_protection_gates` for `person_id` by `delta_points` (Owner treated identically).
pub(super) fn escalate_protection_gate_in_tx(
    tx: &Transaction,
    person_id: &str,
    delta_points: i32,
    reason: &str,
    now_ms: i64,
) -> Result<ProtectionGateLevel, Error> {
    type GateRow = (String, i32, String, i64);
    let existing: Option<GateRow> = db(tx
        .query_row(
            "select gate_level, strike_points, source, escalated_at_ms
             from social_protection_gates where person_id=?1",
            [person_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .optional())?;

    let (base_points, existing_level, existing_source) = match existing {
        Some((raw_lvl, pts, src, esc_at)) => {
            let lvl = ProtectionGateLevel::parse(&raw_lvl).unwrap_or(ProtectionGateLevel::None);
            let eff_pts = if src == "admin" || lvl == ProtectionGateLevel::Block {
                pts.max(0)
            } else {
                decay_strike_points(pts, esc_at, now_ms)
            };
            (eff_pts, lvl, src)
        }
        None => (0, ProtectionGateLevel::None, "auto".to_owned()),
    };

    let next_points = base_points.saturating_add(delta_points.max(0));
    let mut next_level = ProtectionGateLevel::from_strike_points(next_points);
    if existing_source == "admin" && existing_level > next_level {
        next_level = existing_level;
    }
    let next_source = if existing_source == "admin" && existing_level >= next_level {
        "admin"
    } else {
        "auto"
    };

    db(tx.execute(
        "insert into social_protection_gates(
            person_id, gate_level, strike_points, reason, source, escalated_at_ms, updated_at_ms
         ) values(?1, ?2, ?3, ?4, ?5, ?6, ?6)
         on conflict(person_id) do update set
           gate_level=excluded.gate_level,
           strike_points=excluded.strike_points,
           reason=excluded.reason,
           source=excluded.source,
           escalated_at_ms=excluded.escalated_at_ms,
           updated_at_ms=excluded.updated_at_ms",
        params![
            person_id,
            next_level.as_str(),
            next_points,
            reason,
            next_source,
            now_ms,
        ],
    ))?;

    decision::append(
        tx,
        json!({
            "protection_gate_escalated": {
                "person_id": person_id,
                "gate_level": next_level.as_str(),
                "strike_points": next_points,
                "reason": reason,
                "at": now_ms,
            }
        }),
    )?;

    Ok(next_level)
}

impl Store {
    /// Return the effective decayed persistent global mood snapshot at `now_ms`.
    pub fn get_effective_mood_snapshot(&self, now_ms: i64) -> Result<PersistentMoodState, Error> {
        let mut c = self.db.lock().map_err(|_| Error::Unavailable)?;
        let tx = db(c.transaction())?;
        let row: Option<PersistentMoodState> = db(tx
            .query_row(
                "select valence_bp, arousal_bp, stress_carry_bp, last_event_tag, updated_at_ms
                 from persona_mood_state where id=1",
                [],
                |r| {
                    Ok(PersistentMoodState {
                        valence_bp: r.get(0)?,
                        arousal_bp: r.get(1)?,
                        stress_carry_bp: r.get(2)?,
                        last_event_tag: r.get(3)?,
                        updated_at_ms: r.get(4)?,
                    })
                },
            )
            .optional())?;
        let base = row.unwrap_or(PersistentMoodState {
            updated_at_ms: now_ms,
            ..Default::default()
        });
        let wl = super::world_life::load_saved_life_state_in_tx(&tx)?;
        let phys = match wl.as_ref() {
            Some(st) => MoodPhysiologyInput::from_world_life(st, false, false),
            None => MoodPhysiologyInput::neutral(Presence::Idle, false, false),
        };
        let eq = physiology_equilibrium(&phys);
        Ok(decay_mood(&base, &eq, now_ms))
    }

    /// Return a rich Admin API view of the current decayed persistent global mood + physiology projection.
    pub fn get_persona_mood_view(&self, now_ms: i64) -> Result<PersonaMoodView, Error> {
        let mut c = self.db.lock().map_err(|_| Error::Unavailable)?;
        let tx = db(c.transaction())?;
        let row: Option<PersistentMoodState> = db(tx
            .query_row(
                "select valence_bp, arousal_bp, stress_carry_bp, last_event_tag, updated_at_ms
                 from persona_mood_state where id=1",
                [],
                |r| {
                    Ok(PersistentMoodState {
                        valence_bp: r.get(0)?,
                        arousal_bp: r.get(1)?,
                        stress_carry_bp: r.get(2)?,
                        last_event_tag: r.get(3)?,
                        updated_at_ms: r.get(4)?,
                    })
                },
            )
            .optional())?;
        let base = row.unwrap_or(PersistentMoodState {
            updated_at_ms: now_ms,
            ..Default::default()
        });
        let wl = super::world_life::load_saved_life_state_in_tx(&tx)?;
        let phys = match wl.as_ref() {
            Some(st) => MoodPhysiologyInput::from_world_life(st, false, false),
            None => MoodPhysiologyInput::neutral(Presence::Idle, false, false),
        };
        let eq = physiology_equilibrium(&phys);
        let decayed = decay_mood(&base, &eq, now_ms);

        let profile_raw: Option<String> = db(tx
            .query_row(
                "select profile_json from persona_profiles where id=1",
                [],
                |r| r.get(0),
            )
            .optional())?;
        let profile = profile_raw
            .as_deref()
            .and_then(|s| serde_json::from_str::<silian_world::PersonaProfile>(s).ok())
            .unwrap_or_else(|| silian_world::PersonaProfile {
                persona_id: "default".into(),
                origin_version: 2,
                world_kind: "silicon_if".into(),
                worldline: String::new(),
                display_name: "Silian".into(),
                aliases: Vec::new(),
                continuity: String::new(),
                silicon_nature: String::new(),
                core_traits: Vec::new(),
                speech_rules: Vec::new(),
                origin_memories: Vec::new(),
                negative_canon: Vec::new(),
                daily_texture: Vec::new(),
                voice_cues: Vec::new(),
                expression: None,
                mood_styles: Default::default(),
                relationship_styles: Default::default(),
                boundary_styles: Default::default(),
            });
        let neutral_social = silian_world::SocialState {
            familiarity: 3000,
            trust: 4000,
            warmth: 4000,
            tension: 0,
            caution_habit: false,
        };
        let policy = silian_world::evaluate_policy_decision(
            silian_world::RelationshipTier::Acquaintance,
            "private",
            &decayed,
            ProtectionGateLevel::None,
        );
        let (projected, guidance) = silian_world::project_mood_and_guidance(
            &decayed,
            Some(&phys),
            &neutral_social,
            &policy,
            &profile,
        );
        Ok(PersonaMoodView {
            valence_bp: decayed.valence_bp,
            arousal_bp: decayed.arousal_bp,
            stress_carry_bp: decayed.stress_carry_bp,
            last_event_tag: decayed.last_event_tag,
            updated_at_ms: decayed.updated_at_ms,
            projected_mood: projected.as_str().to_owned(),
            mood_guidance: guidance,
            presence: Some(phys.presence.as_str().to_owned()),
            sleep_phase: Some(phys.sleep_phase.as_str().to_owned()),
            energy_bp: wl.as_ref().map(|w| w.energy_bp),
            social_battery_bp: wl.as_ref().map(|w| w.social_battery_bp),
            stress_bp: wl.as_ref().map(|w| w.stress_bp),
            hunger_bp: wl.as_ref().map(|w| w.hunger_bp),
        })
    }

    /// Persist a global mood event impulse atomically.
    pub fn apply_mood_impulse(
        &self,
        impulse: MoodImpulse,
        now_ms: i64,
    ) -> Result<PersistentMoodState, Error> {
        self.write(|tx| apply_mood_impulse_in_tx(tx, impulse, now_ms))
    }

    /// Read the effective protection gate level for `person_id` at `now_ms`.
    pub fn get_protection_gate(
        &self,
        person_id: &str,
        now_ms: i64,
    ) -> Result<ProtectionGateLevel, Error> {
        let mut c = self.db.lock().map_err(|_| Error::Unavailable)?;
        let tx = db(c.transaction())?;
        load_protection_gate_in_tx(&tx, person_id, now_ms)
    }

    /// Explicitly set or clear (`ProtectionGateLevel::None`) a person's protection gate
    /// (Admin WebUI override — clears auto-blocked Owners as well).
    pub fn set_protection_gate(
        &self,
        person_id: &str,
        level: ProtectionGateLevel,
        reason: &str,
        now_ms: i64,
    ) -> Result<(), Error> {
        let pid = person_id.trim();
        if pid.is_empty() || pid.len() > 160 {
            return Err(Error::Invalid);
        }
        let strike_points = match level {
            ProtectionGateLevel::None => 0,
            ProtectionGateLevel::Warning => 1,
            ProtectionGateLevel::Firm => 2,
            ProtectionGateLevel::Disengage => 3,
            ProtectionGateLevel::Block => 4,
        };
        self.write(|tx| {
            db(tx.execute(
                "insert into social_protection_gates(
                    person_id, gate_level, strike_points, reason, source, escalated_at_ms, updated_at_ms
                 ) values(?1, ?2, ?3, ?4, 'admin', ?5, ?5)
                 on conflict(person_id) do update set
                   gate_level=excluded.gate_level,
                   strike_points=excluded.strike_points,
                   reason=excluded.reason,
                   source='admin',
                   escalated_at_ms=excluded.escalated_at_ms,
                   updated_at_ms=excluded.updated_at_ms",
                params![pid, level.as_str(), strike_points, reason, now_ms],
            ))?;
            decision::append(
                tx,
                json!({
                    "admin_set_protection_gate": {
                        "person_id": pid,
                        "gate_level": level.as_str(),
                        "strike_points": strike_points,
                        "reason": reason,
                        "at": now_ms,
                    }
                }),
            )?;
            Ok(())
        })
    }

    /// List all recorded protection gate rows with their effective level at `now_ms`.
    pub fn list_protection_gates(&self, now_ms: i64) -> Result<Vec<Value>, Error> {
        let c = self.db.lock().map_err(|_| Error::Unavailable)?;
        let mut stmt = db(c.prepare(
            "select person_id, gate_level, strike_points, reason, source, escalated_at_ms, updated_at_ms
             from social_protection_gates
             order by (gate_level='block') desc, updated_at_ms desc
             limit 200",
        ))?;
        let rows: Vec<Value> = db(db(stmt.query_map([], |r| {
            let pid: String = r.get(0)?;
            let raw_level: String = r.get(1)?;
            let pts: i32 = r.get(2)?;
            let reason: String = r.get(3)?;
            let source: String = r.get(4)?;
            let esc_at: i64 = r.get(5)?;
            let upd_at: i64 = r.get(6)?;
            let stored =
                ProtectionGateLevel::parse(&raw_level).unwrap_or(ProtectionGateLevel::None);
            let effective = if source == "admin" || stored == ProtectionGateLevel::Block {
                stored
            } else {
                ProtectionGateLevel::from_strike_points(decay_strike_points(pts, esc_at, now_ms))
            };
            Ok(json!({
                "person_id": pid,
                "gate_level": effective.as_str(),
                "stored_gate_level": raw_level,
                "strike_points": pts,
                "reason": reason,
                "source": source,
                "escalated_at_ms": esc_at,
                "updated_at_ms": upd_at,
            }))
        }))?
        .collect())?;
        Ok(rows)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use silian_kernel::DecisionStore;
    use silian_kernel::{
        CallContext, CallMeta, DeliberateInput, EndpointPolicy, ExpressDraft, ExpressInput, Intent,
        LimitsPolicy, ModelError, Proposal, ReflectInput, ReflectOutput, ReviewDecision,
        ReviewInput, ReviewRejectCode, Role, RoleGateway, RoleResult, SocialGradeProposal,
        StanceHint, SummarizeInput, SummarizeOutput, run_turn,
    };
    use silian_world::{
        GroupAddressing, GroupConversationHeat, GroupNaturalJoinConfig, GroupPolicy,
        GroupTriggerInput, GroupTriggerVerdict, MoodState, RelationshipTier, SocialGrade,
        ToneLevel, evaluate_group_trigger_v2, evaluate_policy_decision,
    };
    use std::sync::Mutex as StdMutex;

    const HOUR: i64 = 3_600_000;
    const DAY: i64 = 24 * HOUR;
    const T0: i64 = 1_795_000_000_000;

    fn temp_dir(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("silian-m2p1-{tag}-{}", uid()));
        let _ = std::fs::create_dir_all(&dir);
        dir
    }

    fn seed_persona_profile(store: &Store) {
        let toml = r#"
persona_id = "m2_neutral"
origin_version = 2
world_kind = "silicon_if"
display_name = "星野"
aliases = ["星野"]
negative_canon = ["不是人类，绝不自称「人工智能助手」"]

[expression]
register = "casual"
max_sentence_chars = 40
max_paragraph_chars = 140
markdown = "none"
emoji = "sparse"
nonverbal_actions = "none"
default_tone = "calm"
"#;
        let profile = silian_world::parse_persona_origin_toml(toml).unwrap();
        let raw = serde_json::to_string(&profile).unwrap();
        store
            .write(|tx| {
                db(tx.execute(
                    "insert or replace into persona_profiles(id,persona_id,display_name,profile_json,source_digest,updated_at,updated_by)
                     values(1,'m2_neutral','星野',?1,'test-digest',?2,'test')",
                    params![raw, T0],
                ))?;
                Ok(())
            })
            .unwrap();
    }

    #[test]
    fn m2_v19_to_v20_migration_and_restore_roundtrip() {
        let dir = temp_dir("v19-v20-mig");
        let backup = temp_dir("v19-backup");
        // 1. Construct a genuine v19 SQLite database.
        {
            let conn = Connection::open(dir.join("silian.db")).unwrap();
            for sql in [
                include_str!("schema.sql"),
                include_str!("v2.sql"),
                include_str!("v3.sql"),
                include_str!("v4.sql"),
                include_str!("v5.sql"),
                include_str!("v6.sql"),
                include_str!("v7.sql"),
                include_str!("v8.sql"),
                include_str!("v9.sql"),
                include_str!("v10.sql"),
                include_str!("v11.sql"),
                include_str!("v12.sql"),
                include_str!("v13.sql"),
                include_str!("v14.sql"),
                include_str!("v15.sql"),
                include_str!("v16.sql"),
                include_str!("v17.sql"),
                include_str!("v18.sql"),
                include_str!("v19.sql"),
            ] {
                conn.execute_batch(sql).unwrap();
            }
            let tx = conn.unchecked_transaction().unwrap();
            history::baseline(&tx).unwrap();
            tx.commit().unwrap();
            let v: i64 = conn
                .query_row("pragma user_version", [], |r| r.get(0))
                .unwrap();
            assert_eq!(v, 19);
        }
        std::fs::copy(dir.join("silian.db"), backup.join("silian.db")).unwrap();

        // 2. Open with v20 Store -> lossless upgrade, all 6 v20 tables exist!
        let store = Store::open(&dir).unwrap();
        {
            let c = store.db.lock().unwrap();
            let ver: i64 = c
                .query_row("pragma user_version", [], |r| r.get(0))
                .unwrap();
            assert_eq!(ver, CURRENT_SCHEMA_VERSION);
            for tbl in [
                "persona_mood_state",
                "social_protection_gates",
                "persona_living_self",
                "persona_living_self_versions",
                "persona_evolution_evidence",
                "visual_reference_assets",
            ] {
                let exists: bool = c
                    .query_row(
                        "select exists(select 1 from sqlite_schema where type='table' and name=?1)",
                        [tbl],
                        |r| r.get(0),
                    )
                    .unwrap();
                assert!(exists, "v20 table {tbl} missing");
            }
        }

        // 3. Mutate v20 authoritative tables, seal tail, and restore from v19 backup!
        store
            .apply_mood_impulse(MoodImpulse::Conflict, T0 + 1000)
            .unwrap();
        store
            .set_protection_gate(
                "person:owner1",
                ProtectionGateLevel::Block,
                "test_block",
                T0 + 2000,
            )
            .unwrap();
        drop(store);

        let tail = dir.join("tail.json");
        let seal_file = dir.join("seal.json");
        let seal_str = Store::seal_memory(&dir, Some(&tail)).unwrap();
        std::fs::write(&seal_file, seal_str).unwrap();

        let restored_dir = temp_dir("v20-restored");
        let _ = std::fs::remove_dir_all(&restored_dir);
        Store::restore_memory(&restored_dir, &backup, &tail, &seal_file).unwrap();

        let rstore = Store::open(&restored_dir).unwrap();
        assert_eq!(
            rstore
                .get_protection_gate("person:owner1", T0 + 3000)
                .unwrap(),
            ProtectionGateLevel::Block
        );
        let mood = rstore.get_effective_mood_snapshot(T0 + 1000).unwrap();
        assert_eq!(mood.last_event_tag, "conflict");
        assert!(mood.valence_bp < 0);

        let _ = std::fs::remove_dir_all(dir);
        let _ = std::fs::remove_dir_all(backup);
        let _ = std::fs::remove_dir_all(restored_dir);
    }

    #[test]
    fn m2_owner_protection_gate_escalates_blocks_and_webui_clears() {
        let dir = temp_dir("owner-gate");
        let store = Store::open(&dir).unwrap();
        seed_persona_profile(&store);

        let route = Route {
            instance: "prod".into(),
            self_id: "9000".into(),
        };
        let owner_uid = "10001";
        store
            .configure_onebot_route_with_access(
                route.clone(),
                &[owner_uid.to_owned()],
                true,
                &[owner_uid.to_owned()],
                &[],
                false,
                0,
                ChatBatchingConfig::default(),
            )
            .unwrap();
        let origin = Origin {
            route: route.clone(),
            generation: 1,
        };
        store.on_connection_ready(&origin, T0).unwrap();
        let owner_actor = route.actor_id(owner_uid).0;
        let owner_person = format!("person:{owner_actor}");
        let owner_speaker_id = format!("user:{owner_uid}");

        // 0. Owner venting about an interview with profanity (Reflect grades NormalPositive):
        //    MUST NOT trigger hardcoded keyword abuse or escalate protection gate!
        let gw_vent = PreGuardRetryGateway::with_reflect_grades(
            vec!["听着确实挺气人的。".into()],
            vec![SocialGradeProposal {
                speaker_id: owner_speaker_id.clone(),
                grade: SocialGrade::NormalPositive,
            }],
        );
        store
            .receive_platform(
                &origin,
                PlatformMessage {
                    peer: Peer::Private(owner_uid.into()),
                    sender: owner_uid.into(),
                    sender_nick: Some("Owner".into()),
                    sender_card: None,
                    sender_role: None,
                    message_id: "o-vent-1".into(),
                    occurred_ms: T0 + 500,
                    segments: vec![Segment::Text(
                        "今天面试碰到个傻逼面试官，草泥马的破面试".into(),
                    )],
                },
                T0 + 500,
            )
            .unwrap();
        assert_eq!(
            store.get_protection_gate(&owner_person, T0 + 500).unwrap(),
            ProtectionGateLevel::None
        );
        let view_vent = store.begin_attempt(T0 + 600).unwrap().unwrap();
        run_turn(&store, &gw_vent, &view_vent, || Ok(T0 + 700)).unwrap();
        assert_eq!(
            store.get_protection_gate(&owner_person, T0 + 700).unwrap(),
            ProtectionGateLevel::None
        );
        let abuse_obs_after_vent: i64 = store
            .db
            .lock()
            .unwrap()
            .query_row(
                "select count(*) from social_observations where id like 'obs:abuse:%'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(abuse_obs_after_vent, 0);

        // 1st Reflect-confirmed severe abuse from Owner (+2 -> Firm): NOT blocked yet,
        // next turn enters with Cold tone + `<priority>` directive!
        let gw_abuse = PreGuardRetryGateway::with_reflect_grades(
            vec!["先冷静一下吧。".into()],
            vec![SocialGradeProposal {
                speaker_id: owner_speaker_id.clone(),
                grade: SocialGrade::SevereAbuse,
            }],
        );
        store
            .receive_platform(
                &origin,
                PlatformMessage {
                    peer: Peer::Private(owner_uid.into()),
                    sender: owner_uid.into(),
                    sender_nick: Some("Owner".into()),
                    sender_card: None,
                    sender_role: None,
                    message_id: "o-abuse-1".into(),
                    occurred_ms: T0 + 1000,
                    segments: vec![Segment::Text("操你妈傻逼".into())],
                },
                T0 + 1000,
            )
            .unwrap();
        let view0 = store.begin_attempt(T0 + 1500).unwrap().unwrap();
        run_turn(&store, &gw_abuse, &view0, || Ok(T0 + 1600)).unwrap();
        assert_eq!(
            store.get_protection_gate(&owner_person, T0 + 1600).unwrap(),
            ProtectionGateLevel::Firm
        );

        // 2nd severe abuse from Owner enters under Firm (`cold` + `<priority>`),
        // and Reflect-confirmed SevereAbuse escalates (+2 -> 4 -> Block)!
        store
            .receive_platform(
                &origin,
                PlatformMessage {
                    peer: Peer::Private(owner_uid.into()),
                    sender: owner_uid.into(),
                    sender_nick: Some("Owner".into()),
                    sender_card: None,
                    sender_role: None,
                    message_id: "o-abuse-2".into(),
                    occurred_ms: T0 + 2500,
                    segments: vec![Segment::Text("操你妈滚蛋".into())],
                },
                T0 + 2500,
            )
            .unwrap();
        let view1 = store.begin_attempt(T0 + 2800).unwrap().unwrap();
        assert_eq!(view1.tone, "cold");
        let p1 = view1.persona.as_ref().unwrap();
        assert_eq!(p1.effective_tone, Some(ToneLevel::Cold));
        assert_eq!(p1.protection_gate, Some(ProtectionGateLevel::Firm));
        assert!(
            p1.priority_boundary_directive
                .as_deref()
                .is_some_and(|d| d.contains("<priority>"))
        );
        run_turn(&store, &gw_abuse, &view1, || Ok(T0 + 3000)).unwrap();
        assert_eq!(
            store.get_protection_gate(&owner_person, T0 + 3000).unwrap(),
            ProtectionGateLevel::Block
        );

        // Subsequent normal message from Owner stays silently blocked even after 72h!
        store
            .receive_platform(
                &origin,
                PlatformMessage {
                    peer: Peer::Private(owner_uid.into()),
                    sender: owner_uid.into(),
                    sender_nick: Some("Owner".into()),
                    sender_card: None,
                    sender_role: None,
                    message_id: "o-normal-blocked".into(),
                    occurred_ms: T0 + 72 * HOUR,
                    segments: vec![Segment::Text("在吗聊一下".into())],
                },
                T0 + 72 * HOUR,
            )
            .unwrap();
        let blocked_disp: String = store
            .db
            .lock()
            .unwrap()
            .query_row(
                "select disposition from inbox where payload='在吗聊一下'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(blocked_disp, "silent");

        // Admin clears protection gate -> Owner resumes normal communication!
        store
            .set_protection_gate(
                &owner_person,
                ProtectionGateLevel::None,
                "admin_cleared",
                T0 + 73 * HOUR,
            )
            .unwrap();
        assert_eq!(
            store
                .get_protection_gate(&owner_person, T0 + 73 * HOUR)
                .unwrap(),
            ProtectionGateLevel::None
        );
        store
            .receive_platform(
                &origin,
                PlatformMessage {
                    peer: Peer::Private(owner_uid.into()),
                    sender: owner_uid.into(),
                    sender_nick: Some("Owner".into()),
                    sender_card: None,
                    sender_role: None,
                    message_id: "o-normal-ok".into(),
                    occurred_ms: T0 + 74 * HOUR,
                    segments: vec![Segment::Text("解除以后打个招呼".into())],
                },
                T0 + 74 * HOUR,
            )
            .unwrap();
        let ok_disp: String = store
            .db
            .lock()
            .unwrap()
            .query_row(
                "select disposition from inbox where payload='解除以后打个招呼'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(ok_disp, "pending");

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn m2_tension_48h_decay_caution_recovery_and_group_policy_decision() {
        let dir = temp_dir("tension-policy");
        let store = Store::open(&dir).unwrap();
        let pid = "person:local:a";

        // Two conflicts at T0 and T0 + 1h trigger caution_habit and high tension.
        store
            .record_social_observation(
                "o1", pid, "private", "", "conflict", -600, 8000, "c1", "test", "auto", "r1", None,
                None, T0,
            )
            .unwrap();
        let s_conf = store
            .record_social_observation(
                "o2",
                pid,
                "private",
                "",
                "conflict",
                -600,
                8000,
                "c2",
                "test",
                "auto",
                "r2",
                None,
                None,
                T0 + HOUR,
            )
            .unwrap();
        assert!(s_conf.caution_habit);
        assert!(s_conf.tension > 1000);

        // Two positive/repair interactions + >7 days elapsed -> tension decays & caution_habit clears!
        store
            .record_social_observation(
                "o3",
                pid,
                "private",
                "",
                "repair",
                450,
                4500,
                "rep",
                "test",
                "auto",
                "r3",
                None,
                None,
                T0 + 2 * DAY,
            )
            .unwrap();
        let s_rec = store
            .record_social_observation(
                "o4",
                pid,
                "private",
                "",
                "interaction",
                450,
                4500,
                "pos",
                "test",
                "auto",
                "r4",
                None,
                None,
                T0 + 9 * DAY,
            )
            .unwrap();
        assert!(s_rec.tension < 1500);
        assert!(!s_rec.caution_habit);

        // PolicyDecision blocks voluntary open-floor joins for Stranger & Disengage, allows Close.
        let policy = GroupPolicy {
            conversation: ConversationId("g-test".into()),
            enabled: true,
            require_mention: false,
            cooldown_ms: 0,
            last_reply_at: None,
        };
        let join_cfg = GroupNaturalJoinConfig {
            natural_join: true,
            ..Default::default()
        };
        let heat = GroupConversationHeat::default();
        let aliases = vec!["星野".to_owned()];
        let mood = PersistentMoodState::default();

        let stranger_pd = evaluate_policy_decision(
            RelationshipTier::Stranger,
            "group",
            &mood,
            ProtectionGateLevel::None,
        );
        let v_stranger = evaluate_group_trigger_v2(&GroupTriggerInput {
            policy: &policy,
            join_cfg: &join_cfg,
            heat: &heat,
            addressing: GroupAddressing::OpenFloor,
            sender_actor: "u-stranger",
            text: "有人知道明天几点开会吗？",
            is_command: false,
            persona_aliases: &aliases,
            recent_two_party_exchange: false,
            explicit_decline_until: None,
            now: T0,
            group_gate: None,
            prob_seed: "p1",
            policy_decision: Some(&stranger_pd),
        });
        assert_eq!(v_stranger, GroupTriggerVerdict::SilenceNoJoinSignal);

        let close_pd = evaluate_policy_decision(
            RelationshipTier::Close,
            "group",
            &mood,
            ProtectionGateLevel::None,
        );
        let v_close = evaluate_group_trigger_v2(&GroupTriggerInput {
            policy: &policy,
            join_cfg: &join_cfg,
            heat: &heat,
            addressing: GroupAddressing::OpenFloor,
            sender_actor: "u-close",
            text: "有人知道明天几点开会吗？",
            is_command: false,
            persona_aliases: &aliases,
            recent_two_party_exchange: false,
            explicit_decline_until: None,
            now: T0,
            group_gate: None,
            prob_seed: "p1",
            policy_decision: Some(&close_pd),
        });
        assert_eq!(v_close, GroupTriggerVerdict::RespondNaturalJoin);

        let _ = std::fs::remove_dir_all(dir);
    }

    struct PreGuardRetryGateway {
        policy: EndpointPolicy,
        limits: LimitsPolicy,
        drafts: StdMutex<Vec<String>>,
        reflect_grades: StdMutex<Vec<SocialGradeProposal>>,
        express_inputs: StdMutex<Vec<ExpressInput>>,
        review_calls: StdMutex<Vec<ReviewInput>>,
    }

    impl PreGuardRetryGateway {
        fn new(drafts: Vec<String>) -> Self {
            Self::with_reflect_grades(drafts, Vec::new())
        }

        fn with_reflect_grades(
            drafts: Vec<String>,
            reflect_grades: Vec<SocialGradeProposal>,
        ) -> Self {
            Self {
                policy: EndpointPolicy {
                    role: Role::Express,
                    provider_id: "mock".into(),
                    model: "mock-v20".into(),
                    allow_private: true,
                    timeout_ms: 5_000,
                    max_output_tokens: 256,
                    max_context_tokens: 4096,
                    context_window_source: "test".into(),
                    reasoning_effort: None,
                    temperature: None,
                    top_p: None,
                    context_overflow: silian_kernel::OverflowPolicy::TruncateRounds,
                    keep_recent_rounds: 4,
                    adapter_version: "test".into(),
                    custom_header_names: Vec::new(),
                    custom_extra_body_keys: Vec::new(),
                    tool_mode: silian_protocol::ToolWireMode::default(),
                },
                limits: LimitsPolicy::default(),
                drafts: StdMutex::new(drafts),
                reflect_grades: StdMutex::new(reflect_grades),
                express_inputs: StdMutex::new(Vec::new()),
                review_calls: StdMutex::new(Vec::new()),
            }
        }
    }

    impl RoleGateway for PreGuardRetryGateway {
        fn policy(&self, _role: Role) -> &EndpointPolicy {
            &self.policy
        }

        fn limits(&self) -> &LimitsPolicy {
            &self.limits
        }

        fn deliberate(
            &self,
            _: &CallContext,
            _: &DeliberateInput,
        ) -> Result<RoleResult<Proposal>, ModelError> {
            Ok(RoleResult {
                value: Proposal::Decide {
                    intent: Intent::Answer {},
                    fact_ids: Vec::new(),
                    target_speaker_id: None,
                    stance_hint: StanceHint::Normal,
                    chat_hold: Default::default(),
                },
                meta: CallMeta::default(),
            })
        }

        fn express(
            &self,
            _: &CallContext,
            input: &ExpressInput,
        ) -> Result<RoleResult<ExpressDraft>, ModelError> {
            self.express_inputs.lock().unwrap().push(input.clone());
            let mut d = self.drafts.lock().unwrap();
            let text = if d.is_empty() {
                "正常回复。".to_owned()
            } else {
                d.remove(0)
            };
            Ok(RoleResult {
                value: ExpressDraft { text },
                meta: CallMeta::default(),
            })
        }

        fn review(
            &self,
            _: &CallContext,
            input: &ReviewInput,
        ) -> Result<RoleResult<ReviewDecision>, ModelError> {
            self.review_calls.lock().unwrap().push(input.clone());
            Ok(RoleResult {
                value: ReviewDecision {
                    allow: true,
                    reject_code: ReviewRejectCode::None,
                    reason: None,
                },
                meta: CallMeta::default(),
            })
        }

        fn reflect(
            &self,
            _: &CallContext,
            _: &ReflectInput,
        ) -> Result<RoleResult<ReflectOutput>, ModelError> {
            Ok(RoleResult {
                value: ReflectOutput {
                    social_grades: self.reflect_grades.lock().unwrap().clone(),
                    ..ReflectOutput::default()
                },
                meta: CallMeta::default(),
            })
        }

        fn summarize(
            &self,
            _: &CallContext,
            _: &SummarizeInput,
        ) -> Result<RoleResult<SummarizeOutput>, ModelError> {
            Ok(RoleResult {
                value: SummarizeOutput {
                    text: "ok".into(),
                    evidence_ids: Vec::new(),
                    key_facts: Vec::new(),
                    topics: Vec::new(),
                },
                meta: CallMeta::default(),
            })
        }
    }

    #[test]
    fn m2_pre_review_guard_triggers_single_targeted_retry_and_skips_wasted_review() {
        let dir = temp_dir("pre-guard-retry");
        let store = Store::open(&dir).unwrap();
        seed_persona_profile(&store);

        let token = store.issue(ActorId("a".into())).unwrap().token;
        store
            .receive(
                &token,
                ConversationId("dm-a".into()),
                Message {
                    client_message_id: "m-pre-1".into(),
                    text: "今天累不累".into(),
                    mention_self: false,
                    reply_to: None,
                },
                T0,
            )
            .unwrap();
        let v = store.begin_attempt(T0 + 100).unwrap().unwrap();
        assert_eq!(v.persona.as_ref().unwrap().mood, MoodState::CalmSteady);

        let gw = PreGuardRetryGateway::new(vec![
            "*叹气* 今天确实有点累呢。".to_owned(),
            "今天还行，不算太累。".to_owned(),
        ]);

        run_turn(&store, &gw, &v, || Ok(T0 + 200)).unwrap();

        let expresses = gw.express_inputs.lock().unwrap();
        let reviews = gw.review_calls.lock().unwrap();
        assert_eq!(expresses.len(), 2, "must trigger 1 targeted Express retry");
        assert!(expresses[0].retry_guidance.is_none());
        assert!(
            expresses[1]
                .retry_guidance
                .is_some_and(|g| g.contains("括号动作"))
        );
        assert_eq!(
            reviews.len(),
            1,
            "draft 1 violated pre-review guard so Review LLM call must be skipped on draft 1"
        );
        assert_eq!(reviews[0].draft, "今天还行，不算太累。");
        assert!(!reviews[0].negative_canon.is_empty());
        assert!(!reviews[0].expression_rules.is_empty());
        assert!(!reviews[0].effective_tone.is_empty());

        let _ = std::fs::remove_dir_all(dir);
    }
}
