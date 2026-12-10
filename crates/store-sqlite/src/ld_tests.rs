//! Offline acceptance tests for Phase D `life-parity-and-group-gate` (`v18`):
//! - LD-01: v17 -> v18 strictly additive migration (zero ALTER/DROP TABLE) & restore roundtrip
//! - LD-02: Physiological hunger curve & meal activity weighting
//! - LD-03 & LD-04: Two-stage meal planning (leftover/dup guards + fallback) & independent budgets
//! - LD-05: Meal planning linkage with `proactive_companion` (`life_spillover`)
//! - LD-06 & LD-07: 07:30 daily intentions (timetable rejection) + yesterday diary + L4 & QZone
//! - LD-08 & LD-09: Group chat keyword pass-through + deterministic probability light gate

use super::*;
use rusqlite::Connection;
use serde_json::json;
use silian_kernel::{
    CallContext, CallMeta, DeliberateInput, EndpointPolicy, ExpressDraft, ExpressInput,
    LimitsPolicy, ModelError, Proposal, ReflectInput, ReflectOutput, ReviewDecision, ReviewInput,
    Role, RoleGateway, RoleResult, SummarizeInput, SummarizeOutput,
};
use silian_protocol::{
    ChatBatchingConfig, GroupGateConfig, GroupGateOverride, Origin, Peer, PlatformMessage,
    ProactiveCompanionConfig, Route, Segment, WorldLifeConfig,
};
use silian_world::{
    ActiveLifeBlock, ActivityTemplate, CalendarKind, ExternalAnchorSpec, GroupAddressing,
    GroupConversationHeat, GroupNaturalJoinConfig, GroupPolicy, GroupTriggerInput,
    GroupTriggerVerdict, Interruptibility, LifeProfile, LocationEdge, LocationNode, ReplyFriction,
    SleepPhase, SleepProfile, WorldLifeState, WorldMapPack, compute_hunger_bp,
    evaluate_group_trigger_v2, format_local_iso_date, format_yesterday_iso_date, parse_intentions,
    step_world_life,
};
use std::{
    collections::VecDeque,
    path::PathBuf,
    sync::{
        Mutex,
        atomic::{AtomicUsize, Ordering},
    },
};

const HOUR_MS: i64 = 3_600_000;
const DAY_MS: i64 = 24 * HOUR_MS;
const TZ_OFFSET: i64 = 8 * HOUR_MS; // Asia/Shanghai (+08:00)

fn temp_dir(tag: &str) -> PathBuf {
    let p = std::env::temp_dir().join(format!(
        "silian-ld-store-{tag}-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&p).unwrap();
    p
}

fn scalar<T: rusqlite::types::FromSql>(store: &Store, sql: &str) -> T {
    let c = store.db.lock().unwrap();
    c.query_row(sql, [], |r| r.get(0)).unwrap()
}

fn sample_map() -> WorldMapPack {
    WorldMapPack {
        schema_version: 1,
        world_id: "test_town".into(),
        world_rev: 1,
        display_name: "测试小镇".into(),
        timezone: "Asia/Shanghai".into(),
        tz_offset_ms: TZ_OFFSET,
        external_anchor: ExternalAnchorSpec {
            anchor_label: "测试地".into(),
            latitude: Some(30.0),
            longitude: Some(120.0),
            holiday_calendar: "weekend_only".into(),
        },
        locations: vec![
            LocationNode {
                id: "home:bed".into(),
                name: "卧室".into(),
                zone: "home".into(),
                indoor: true,
                reply_friction: ReplyFriction::Low,
                open_hour: None,
                close_hour: None,
                affordances: vec!["sleep".into(), "rest".into()],
                ambient_tags: vec!["安静".into()],
            },
            LocationNode {
                id: "home:kitchen".into(),
                name: "客厅餐桌".into(),
                zone: "home".into(),
                indoor: true,
                reply_friction: ReplyFriction::Low,
                open_hour: None,
                close_hour: None,
                affordances: vec!["eat".into(), "read".into()],
                ambient_tags: vec!["暖灯".into()],
            },
        ],
        edges: vec![LocationEdge {
            from: "home:bed".into(),
            to: "home:kitchen".into(),
            mode: "walk".into(),
            travel_ms: 60_000,
            bidirectional: true,
            transit_friction: ReplyFriction::Low,
        }],
    }
}

fn sample_profile() -> LifeProfile {
    LifeProfile {
        schema_version: 1,
        persona_id: "neutral_actor".into(),
        world_id: "test_town".into(),
        home_location_id: "home:kitchen".into(),
        sleep_location_id: "home:bed".into(),
        sleep: SleepProfile {
            preferred_bed_hour: 23,
            preferred_wake_hour: 7,
            target_sleep_ms: 8 * HOUR_MS,
            night_owl_bp: 1500,
            insomnia_sensitivity_bp: 1000,
            weekend_late_bonus_ms: HOUR_MS,
            nap_enabled: false,
            wake_buffer_min_ms: 300_000,
            wake_buffer_max_ms: 600_000,
        },
        activities: vec![
            ActivityTemplate {
                id: "home_meal".into(),
                title: "吃顿热饭".into(),
                affordance: "eat".into(),
                interruptibility: Interruptibility::SoftBusy,
                min_duration_ms: 1_200_000,
                max_duration_ms: 1_800_000,
                checkpoint_ms: None,
                preferred_hours: vec![8, 12, 18],
                weekend_only: false,
                indoor_only: true,
                avoid_rain: false,
                energy_delta_per_hour: 800,
                social_delta_per_hour: 200,
                stimulation_bp: 2000,
                engrossing_bp: 2000,
                weight: 100,
                share_summary: "正在餐桌吃饭".into(),
            },
            ActivityTemplate {
                id: "quiet_read".into(),
                title: "翻会儿书".into(),
                affordance: "read".into(),
                interruptibility: Interruptibility::Free,
                min_duration_ms: 1_200_000,
                max_duration_ms: 1_800_000,
                checkpoint_ms: None,
                preferred_hours: vec![9, 10, 11, 14, 15, 16, 20],
                weekend_only: false,
                indoor_only: true,
                avoid_rain: false,
                energy_delta_per_hour: 100,
                social_delta_per_hour: 200,
                stimulation_bp: 1500,
                engrossing_bp: 2000,
                weight: 100,
                share_summary: "正在桌边看书".into(),
            },
        ],
    }
}

struct MockParityGateway {
    limits: LimitsPolicy,
    policy: EndpointPolicy,
    neutral_replies: Mutex<VecDeque<Result<String, ModelError>>>,
    captured_prompts: Mutex<Vec<(String, String)>>,
    captured_max_tokens: Mutex<Vec<Option<u32>>>,
    neutral_calls: AtomicUsize,
}

impl MockParityGateway {
    fn new(replies: Vec<Result<String, ModelError>>) -> Self {
        Self {
            limits: LimitsPolicy::default(),
            policy: EndpointPolicy {
                role: Role::Express,
                provider_id: "mock".into(),
                model: "mock-model".into(),
                allow_private: true,
                timeout_ms: 5000,
                max_output_tokens: 256,
                max_context_tokens: 8_192,
                context_window_source: "mock".into(),
                reasoning_effort: None,
                temperature: None,
                top_p: None,
                context_overflow: silian_kernel::OverflowPolicy::TruncateRounds,
                keep_recent_rounds: 2,
                adapter_version: "mock".into(),
                custom_header_names: Vec::new(),
                custom_extra_body_keys: Vec::new(),
                tool_mode: silian_protocol::ToolWireMode::Json,
            },
            neutral_replies: Mutex::new(replies.into()),
            captured_prompts: Mutex::new(Vec::new()),
            captured_max_tokens: Mutex::new(Vec::new()),
            neutral_calls: AtomicUsize::new(0),
        }
    }

    fn calls(&self) -> usize {
        self.neutral_calls.load(Ordering::SeqCst)
    }

    fn prompts(&self) -> Vec<(String, String)> {
        self.captured_prompts.lock().unwrap().clone()
    }

    fn max_tokens_seen(&self) -> Vec<Option<u32>> {
        self.captured_max_tokens.lock().unwrap().clone()
    }
}

impl RoleGateway for MockParityGateway {
    fn limits(&self) -> &LimitsPolicy {
        &self.limits
    }
    fn policy(&self, _role: Role) -> &EndpointPolicy {
        &self.policy
    }
    fn deliberate(
        &self,
        _ctx: &CallContext,
        _input: &DeliberateInput,
    ) -> Result<RoleResult<Proposal>, ModelError> {
        Ok(RoleResult {
            value: Proposal::Decide {
                intent: silian_kernel::Intent::Answer {},
                fact_ids: vec![],
                target_speaker_id: None,
                stance_hint: silian_kernel::StanceHint::Normal,
                chat_hold: Default::default(),
            },
            meta: CallMeta::default(),
        })
    }
    fn express(
        &self,
        _ctx: &CallContext,
        input: &ExpressInput,
    ) -> Result<RoleResult<ExpressDraft>, ModelError> {
        let hint = input
            .facts
            .first()
            .map(|f| f.as_str())
            .unwrap_or("刚吃完饭");
        Ok(RoleResult {
            value: ExpressDraft {
                text: format!("刚吃上饭啦，{hint}"),
            },
            meta: CallMeta::default(),
        })
    }
    fn review(
        &self,
        _ctx: &CallContext,
        _input: &ReviewInput,
    ) -> Result<RoleResult<ReviewDecision>, ModelError> {
        Ok(RoleResult {
            value: ReviewDecision {
                allow: true,
                reject_code: silian_kernel::ReviewRejectCode::None,
                reason: None,
            },
            meta: CallMeta::default(),
        })
    }
    fn reflect(
        &self,
        _ctx: &CallContext,
        _input: &ReflectInput,
    ) -> Result<RoleResult<ReflectOutput>, ModelError> {
        Ok(RoleResult {
            value: ReflectOutput::default(),
            meta: CallMeta::default(),
        })
    }
    fn summarize(
        &self,
        _ctx: &CallContext,
        _input: &SummarizeInput,
    ) -> Result<RoleResult<SummarizeOutput>, ModelError> {
        Ok(RoleResult {
            value: SummarizeOutput {
                text: "摘要".into(),
                evidence_ids: vec![],
                key_facts: vec![],
                topics: vec![],
            },
            meta: CallMeta::default(),
        })
    }
    fn complete_neutral(
        &self,
        system_prompt: &str,
        user_prompt: &str,
        _contains_private_data: bool,
        max_tokens: Option<u32>,
    ) -> Result<String, ModelError> {
        self.neutral_calls.fetch_add(1, Ordering::SeqCst);
        self.captured_prompts
            .lock()
            .unwrap()
            .push((system_prompt.to_owned(), user_prompt.to_owned()));
        self.captured_max_tokens.lock().unwrap().push(max_tokens);
        self.neutral_replies
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or(Err(ModelError::Unavailable))
    }
}

/// LD-01: Existing v17 DB upgrades losslessly to v18 with zero ALTER/DROP TABLE,
/// tracks all 6 V18_TABLES in history.rs, and survives seal_memory + restore_memory.
#[test]
fn ld_01_v17_to_v18_migration_and_restore_roundtrip() {
    let v18_sql = include_str!("v18.sql");
    let upper = v18_sql.to_ascii_uppercase();
    assert!(!upper.contains("ALTER TABLE"));
    assert!(!upper.contains("DROP TABLE"));

    let dir = temp_dir("mig");
    let db_path = dir.join("silian.db");
    {
        let conn = Connection::open(&db_path).unwrap();
        conn.execute_batch(include_str!("schema.sql")).unwrap();
        for sql in [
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
        ] {
            conn.execute_batch(sql).unwrap();
        }
        let tx = conn.unchecked_transaction().unwrap();
        history::baseline(&tx).unwrap();
        tx.commit().unwrap();
        let ver: i64 = conn
            .query_row("pragma user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(ver, 17);
    }

    let backup_v17 = temp_dir("backup-v17");
    std::fs::copy(&db_path, backup_v17.join("silian.db")).unwrap();

    let store = Store::open(&dir).unwrap();
    assert_eq!(
        scalar::<i64>(&store, "pragma user_version"),
        CURRENT_SCHEMA_VERSION
    );
    for tbl in [
        "life_llm_budget",
        "life_meals",
        "life_intentions",
        "life_diaries",
        "group_gate_config",
        "group_gate_overrides",
    ] {
        let exists: i64 = store
            .db
            .lock()
            .unwrap()
            .query_row(
                "select exists(select 1 from sqlite_master where type='table' and name=?1)",
                [tbl],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(exists, 1, "missing v18 table {tbl}");
    }

    // Write rows into v18 tables so journal tracks them.
    let gg = GroupGateConfig {
        enabled: true,
        keywords: vec!["测试词".into()],
        random_reply_prob_bp: 500,
        ..GroupGateConfig::default()
    };
    store.admin_update_group_gate_config(&gg, 10_000).unwrap();
    store
        .admin_upsert_group_gate_override(
            "30001",
            &GroupGateOverride {
                random_reply_prob_bp: Some(1200),
                ..Default::default()
            },
            10_001,
        )
        .unwrap();
    store
        .set_life_llm_budget_for_test("2026-11-22", "meal", 2, 10_002)
        .unwrap();
    drop(store);

    let seal_dir = temp_dir("seal");
    let tail_file = seal_dir.join("tail.json");
    let seal_file = seal_dir.join("seal.json");
    let seal_json = Store::seal_memory(&dir, Some(&tail_file)).unwrap();
    std::fs::write(&seal_file, seal_json).unwrap();

    let restored_dir = temp_dir("restored");
    let target = restored_dir.join("db");
    Store::restore_memory(&target, &backup_v17, &tail_file, &seal_file).unwrap();
    let rstore = Store::open(&target).unwrap();
    assert_eq!(
        scalar::<i64>(&rstore, "pragma user_version"),
        CURRENT_SCHEMA_VERSION
    );
    assert_eq!(
        rstore.load_life_llm_budget("2026-11-22", "meal").unwrap(),
        2
    );
    let ov = rstore.admin_group_gate_overview().unwrap();
    assert_eq!(ov["config"]["random_reply_prob_bp"], 500);
    assert_eq!(ov["overrides"].as_array().unwrap().len(), 1);

    drop(rstore);
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&backup_v17);
    let _ = std::fs::remove_dir_all(&seal_dir);
    let _ = std::fs::remove_dir_all(&restored_dir);
}

/// LD-02: Physiological hunger curve (3h grace, 2000 bp/h climb, 5500 bp sleeping cap)
/// and meal activity weighting in `step_world_life`.
#[test]
fn ld_02_physiological_hunger_curve_and_meal_activity_weighting() {
    let meal_t = 1_763_773_200_000_i64; // 09:00 local
    assert_eq!(
        compute_hunger_bp(meal_t + 2 * HOUR_MS, Some(meal_t), None, TZ_OFFSET, false),
        0
    );
    assert_eq!(
        compute_hunger_bp(meal_t + 3 * HOUR_MS, Some(meal_t), None, TZ_OFFSET, false),
        0
    );
    assert_eq!(
        compute_hunger_bp(meal_t + 5 * HOUR_MS, Some(meal_t), None, TZ_OFFSET, false),
        4000
    );
    assert_eq!(
        compute_hunger_bp(meal_t + 8 * HOUR_MS, Some(meal_t), None, TZ_OFFSET, false),
        10_000
    );
    // Sleeping cap <= 5500 bp even after 10 hours without food.
    assert_eq!(
        compute_hunger_bp(meal_t + 10 * HOUR_MS, Some(meal_t), None, TZ_OFFSET, true),
        5500
    );

    // High hunger biases activity choice heavily toward meal; low hunger suppresses meal.
    let map = sample_map();
    let profile = sample_profile();
    let noon = 1_763_784_000_000_i64; // 12:00 local
    let mut meal_picks_hungry = 0usize;
    let mut meal_picks_full = 0usize;
    for i in 0..40 {
        let seed = format!("hunger-seed-{i}");
        let mut hungry_state = WorldLifeState::initial(noon - 300_000, &map, &profile);
        hungry_state.sleep.phase = SleepPhase::Awake;
        hungry_state.last_meal_at_ms = Some(noon - 8 * HOUR_MS);
        hungry_state.hunger_bp = 9500;
        let (st_h, _) = step_world_life(
            &hungry_state,
            &map,
            &profile,
            None,
            CalendarKind::Workday,
            noon,
            &seed,
        );
        if st_h
            .active_block
            .as_ref()
            .and_then(|b| b.template_id.as_deref())
            == Some("home_meal")
        {
            meal_picks_hungry += 1;
        }

        let mut full_state = WorldLifeState::initial(noon - 300_000, &map, &profile);
        full_state.sleep.phase = SleepPhase::Awake;
        full_state.last_meal_at_ms = Some(noon - 30 * 60_000);
        full_state.hunger_bp = 0;
        let (st_f, _) = step_world_life(
            &full_state,
            &map,
            &profile,
            None,
            CalendarKind::Workday,
            noon,
            &seed,
        );
        if st_f
            .active_block
            .as_ref()
            .and_then(|b| b.template_id.as_deref())
            == Some("home_meal")
        {
            meal_picks_full += 1;
        }
    }
    assert!(
        meal_picks_hungry > meal_picks_full * 3,
        "expected hungry meal picks ({meal_picks_hungry}) >> full meal picks ({meal_picks_full})"
    );
}

/// LD-03 & LD-04: Two-stage meal planning (leftover/duplicate rejection + fallback)
/// and strict budget independence between `daily_life` and `meal`.
#[test]
fn ld_03_and_04_two_stage_meal_planning_guards_and_independent_budgets() {
    let dir = temp_dir("meal");
    let store = Store::open(&dir).unwrap();
    let map = sample_map();
    let profile = sample_profile();
    let now_breakfast = 1_763_769_600_000_i64; // 2025-11-22 08:00 +08:00
    let now_lunch = now_breakfast + 4 * HOUR_MS; // 2025-11-22 12:00 +08:00
    let today = format_local_iso_date(now_breakfast, TZ_OFFSET);

    let cfg = WorldLifeConfig {
        enabled: true,
        hunger_enabled: true,
        meal_planner_enabled: true,
        meal_daily_llm_budget: 4,
        intentions_enabled: false,
        diary_enabled: false,
        daily_life_llm_budget: 2,
        ..WorldLifeConfig::default()
    };
    store
        .sync_world_life_from_config(&cfg, now_breakfast)
        .unwrap();
    store
        .sync_world_life_packs(&map, "m1", &profile, "p1", now_breakfast)
        .unwrap();

    // Exhaust `daily_life` budget completely BEFORE breakfast!
    store
        .set_life_llm_budget_for_test(&today, "daily_life", 2, now_breakfast)
        .unwrap();

    // Set an active meal block (breakfast #1).
    let mut st = store.load_world_life_state().unwrap().unwrap();
    st.active_block = Some(ActiveLifeBlock {
        block_id: "act:home_meal:breakfast1".into(),
        template_id: Some("home_meal".into()),
        title: "吃顿热饭".into(),
        location_id: "home:kitchen".into(),
        target_location_id: None,
        interruptibility: Interruptibility::SoftBusy,
        started_at_ms: now_breakfast,
        expected_end_ms: now_breakfast + 1_200_000,
        next_checkpoint_ms: None,
        is_external_lock: false,
        share_summary: "正在吃饭".into(),
        engrossing_bp: 2000,
        stimulation_bp: 2000,
        energy_delta_per_hour: 800,
        social_delta_per_hour: 200,
        queued_template_id: None,
    });
    store
        .set_world_life_state_for_test(&st, now_breakfast)
        .unwrap();

    // Even though `daily_life` budget is 2/2 exhausted, `meal` budget is independent (0/4) -> 2 LLM calls succeed!
    let gw1 = MockParityGateway::new(vec![
        Ok("早上想吃点暖胃清爽的。".into()),
        Ok(r#"{"dish":"番茄滑蛋盖饭","description":"番茄炒出浓汁裹上嫩滑鸡蛋浇热米饭","kind":"homemade"}"#.into()),
    ]);
    let out1 = store.step_life_parity_once(&gw1, now_breakfast).unwrap();
    assert!(out1.meal_planned);
    assert!(!out1.meal_used_fallback);
    assert_eq!(out1.meal_dish.as_deref(), Some("番茄滑蛋盖饭"));
    assert_eq!(gw1.calls(), 2);
    assert_eq!(gw1.max_tokens_seen(), vec![Some(1024), Some(1024)]);
    assert_eq!(out1.meal_budget_used, 2);
    assert_eq!(out1.daily_life_budget_used, 2); // Untouched!

    // Idempotent re-run for same block_id does 0 extra calls.
    let out1_dup = store
        .step_life_parity_once(&gw1, now_breakfast + 5_000)
        .unwrap();
    assert!(!out1_dup.meal_planned);
    assert_eq!(gw1.calls(), 2);

    // Duplicate breakfast on the SAME local_date with a NEW block_id (e.g. 78 min later with hunger=0)
    // MUST be skipped: 0 extra LLM calls, no duplicate breakfast row!
    let now_breakfast_dup = now_breakfast + 78 * 60_000; // 09:18 local (still breakfast!)
    st.active_block.as_mut().unwrap().block_id = "act:home_meal:breakfast2".into();
    st.active_block.as_mut().unwrap().started_at_ms = now_breakfast_dup;
    st.active_block.as_mut().unwrap().expected_end_ms = now_breakfast_dup + 1_200_000;
    store
        .set_world_life_state_for_test(&st, now_breakfast_dup)
        .unwrap();
    store
        .write(|tx| {
            super::world_life::record_life_event_pub_in_tx(
                tx,
                "wl:test:life_block_started:breakfast2",
                "life_block_started",
                now_breakfast_dup,
                "public",
                json!({
                    "block_id": "act:home_meal:breakfast2",
                    "hunger_before_bp": 0,
                    "is_meal": true
                }),
            )
        })
        .unwrap();
    let gw_dup = MockParityGateway::new(vec![]);
    let out_dup_slot = store
        .step_life_parity_once(&gw_dup, now_breakfast_dup)
        .unwrap();
    assert!(!out_dup_slot.meal_planned);
    assert_eq!(gw_dup.calls(), 0);
    assert_eq!(out_dup_slot.meal_budget_used, 2);

    // Lunch (#2): model tries to return "剩菜" / duplicate -> rejected and deterministically falls back!
    st.active_block.as_mut().unwrap().block_id = "act:home_meal:lunch1".into();
    st.active_block.as_mut().unwrap().started_at_ms = now_lunch;
    st.active_block.as_mut().unwrap().expected_end_ms = now_lunch + 1_200_000;
    store.set_world_life_state_for_test(&st, now_lunch).unwrap();
    let gw2 = MockParityGateway::new(vec![
        Ok("中午想吃热乎一点的。".into()),
        Ok(r#"{"dish":"热剩菜配饭","description":"剩菜热一热","kind":"homemade"}"#.into()),
    ]);
    let out2 = store.step_life_parity_once(&gw2, now_lunch).unwrap();
    assert!(out2.meal_planned);
    assert!(out2.meal_used_fallback);
    let d2 = out2.meal_dish.unwrap();
    assert!(!d2.contains("剩菜") && d2 != "番茄滑蛋盖饭");
    assert_eq!(out2.meal_budget_used, 4); // Now meal budget 4/4 exhausted.

    // Dinner (#3): meal budget is 4/4 exhausted -> 0 LLM calls, clean deterministic fallback!
    let now_dinner = now_lunch + 6 * HOUR_MS; // 18:00 local
    st.active_block.as_mut().unwrap().block_id = "act:home_meal:dinner1".into();
    st.active_block.as_mut().unwrap().started_at_ms = now_dinner;
    st.active_block.as_mut().unwrap().expected_end_ms = now_dinner + 1_200_000;
    store
        .set_world_life_state_for_test(&st, now_dinner)
        .unwrap();
    let gw3 = MockParityGateway::new(vec![]);
    let out3 = store.step_life_parity_once(&gw3, now_dinner).unwrap();
    assert!(out3.meal_planned);
    assert!(out3.meal_used_fallback);
    assert_eq!(gw3.calls(), 0);
    assert_ne!(out3.meal_dish.as_deref(), Some(d2.as_str()));

    // Verify exactly 3 meals (breakfast, lunch, dinner) were stored for today — zero duplicates!
    let meals = store.load_recent_meals(10).unwrap();
    assert_eq!(meals.len(), 3);
    let keys: Vec<&str> = meals
        .iter()
        .filter_map(|m| m["meal_key"].as_str())
        .collect();
    assert!(keys.contains(&"breakfast"));
    assert!(keys.contains(&"lunch"));
    assert!(keys.contains(&"dinner"));

    drop(store);
    let _ = std::fs::remove_dir_all(&dir);
}

/// Regression: not-hungry post-meal cooldown across slot boundary (e.g. 09:30 breakfast -> 10:30 lunch
/// with hunger=0) is skipped, and a single remaining meal budget call is preserved for Stage 2 dish selection.
#[test]
fn ld_meal_cooldown_and_single_remaining_budget_stage2_preservation() {
    let dir = temp_dir("meal-guard");
    let store = Store::open(&dir).unwrap();
    let map = sample_map();
    let profile = sample_profile();
    let t_0930 = 1_763_775_000_000_i64; // 2025-11-22 09:30 +08:00 (breakfast)
    let today = format_local_iso_date(t_0930, TZ_OFFSET);

    let cfg = WorldLifeConfig {
        enabled: true,
        hunger_enabled: true,
        meal_planner_enabled: true,
        meal_daily_llm_budget: 3, // Odd budget: 2 for breakfast, 1 remaining for dinner!
        intentions_enabled: false,
        diary_enabled: false,
        ..WorldLifeConfig::default()
    };
    store.sync_world_life_from_config(&cfg, t_0930).unwrap();
    store
        .sync_world_life_packs(&map, "m1", &profile, "p1", t_0930)
        .unwrap();

    // 1. Breakfast at 09:30 consumes 2 calls (2/3).
    let mut st = store.load_world_life_state().unwrap().unwrap();
    st.active_block = Some(ActiveLifeBlock {
        block_id: "act:home_meal:b0930".into(),
        template_id: Some("home_meal".into()),
        title: "吃早饭".into(),
        location_id: "home:kitchen".into(),
        target_location_id: None,
        interruptibility: Interruptibility::SoftBusy,
        started_at_ms: t_0930,
        expected_end_ms: t_0930 + 1_200_000,
        next_checkpoint_ms: None,
        is_external_lock: false,
        share_summary: "正在吃早饭".into(),
        engrossing_bp: 1000,
        stimulation_bp: 1000,
        energy_delta_per_hour: 800,
        social_delta_per_hour: 200,
        queued_template_id: None,
    });
    store.set_world_life_state_for_test(&st, t_0930).unwrap();
    let gw_b = MockParityGateway::new(vec![
        Ok("早上想喝热乎清淡的。".into()),
        Ok(r#"{"dish":"皮蛋瘦肉粥","description":"绵密热粥配葱花","kind":"homemade"}"#.into()),
    ]);
    let out_b = store.step_life_parity_once(&gw_b, t_0930).unwrap();
    assert!(out_b.meal_planned);
    assert!(!out_b.meal_used_fallback);
    assert_eq!(out_b.meal_budget_used, 2);

    // 2. Meal block at 10:30 (lunch slot, only 60 min later) with hunger_before_bp = 0 -> skipped!
    let t_1030 = t_0930 + HOUR_MS;
    st.active_block.as_mut().unwrap().block_id = "act:home_meal:l1030".into();
    st.active_block.as_mut().unwrap().started_at_ms = t_1030;
    st.active_block.as_mut().unwrap().expected_end_ms = t_1030 + 1_200_000;
    store.set_world_life_state_for_test(&st, t_1030).unwrap();
    store
        .write(|tx| {
            super::world_life::record_life_event_pub_in_tx(
                tx,
                "wl:test:life_block_started:l1030",
                "life_block_started",
                t_1030,
                "public",
                json!({
                    "block_id": "act:home_meal:l1030",
                    "hunger_before_bp": 0,
                    "is_meal": true
                }),
            )
        })
        .unwrap();
    let gw_skip = MockParityGateway::new(vec![]);
    let out_skip = store.step_life_parity_once(&gw_skip, t_1030).unwrap();
    assert!(!out_skip.meal_planned);
    assert_eq!(gw_skip.calls(), 0);

    // 3. Dinner at 18:30 with only 1 remaining meal budget call (2/3 used):
    //    Stage 1 uses deterministic taste (0 calls) so the 1 remaining call goes to Stage 2 -> used_fallback = false!
    let t_1830 = t_0930 + 9 * HOUR_MS;
    st.active_block.as_mut().unwrap().block_id = "act:home_meal:d1830".into();
    st.active_block.as_mut().unwrap().started_at_ms = t_1830;
    st.active_block.as_mut().unwrap().expected_end_ms = t_1830 + 1_200_000;
    store.set_world_life_state_for_test(&st, t_1830).unwrap();
    let gw_d = MockParityGateway::new(vec![Ok(
        r#"{"dish":"酸汤肥牛面","description":"微酸热汤配细面和青菜","kind":"homemade"}"#.into(),
    )]);
    let out_d = store.step_life_parity_once(&gw_d, t_1830).unwrap();
    assert!(out_d.meal_planned);
    assert!(!out_d.meal_used_fallback);
    assert_eq!(out_d.meal_dish.as_deref(), Some("酸汤肥牛面"));
    assert_eq!(gw_d.calls(), 1);
    assert_eq!(store.load_life_llm_budget(&today, "meal").unwrap(), 3);

    drop(store);
    let _ = std::fs::remove_dir_all(&dir);
}

/// LD-05: `meal_planned` event in `world_life_events` triggers a `LifeSpillover` candidate
/// in `proactive_companion` for whitelisted peers and passes Express + Review.
#[test]
fn ld_05_meal_planned_links_with_proactive_companion() {
    let dir = temp_dir("proactive-meal");
    let store = Store::open(&dir).unwrap();
    let map = sample_map();
    let profile = sample_profile();
    let now = 1_763_784_000_000_i64; // 12:00 local (outside quiet hours)

    let route = Route {
        instance: "qq-ld".into(),
        self_id: "90001".into(),
    };
    let origin = Origin {
        route: route.clone(),
        generation: 1,
    };
    store
        .configure_onebot_route_with_access(
            route.clone(),
            &["10001".into()],
            true,
            &["10001".into()],
            &[],
            true,
            0,
            ChatBatchingConfig::default(),
        )
        .unwrap();
    store.on_connection_ready(&origin, now - HOUR_MS).unwrap();

    // Configure world_life + proactive_companion (shadow mode for whitelisted peer 10001).
    let wl_cfg = WorldLifeConfig {
        enabled: true,
        meal_planner_enabled: true,
        intentions_enabled: false,
        diary_enabled: false,
        ..WorldLifeConfig::default()
    };
    store.sync_world_life_from_config(&wl_cfg, now).unwrap();
    store
        .sync_world_life_packs(&map, "m1", &profile, "p1", now)
        .unwrap();
    let pc_cfg = ProactiveCompanionConfig {
        enabled: true,
        mode: "shadow".into(),
        allowed_private_peers: vec!["10001".into()],
        enable_life_spillover: true,
        enable_follow_up: false,
        enable_commitment_reminder: false,
        enable_idle_checkin: false,
        ..ProactiveCompanionConfig::default()
    };
    store
        .sync_proactive_companion_from_config(&pc_cfg, now)
        .unwrap();

    // Put an active meal block (SoftBusy, not HardBusy/Sleeping so proactive can fire!).
    let mut st = store.load_world_life_state().unwrap().unwrap();
    st.sleep.phase = SleepPhase::Awake;
    st.active_block = Some(ActiveLifeBlock {
        block_id: "act:home_meal:spill1".into(),
        template_id: Some("home_meal".into()),
        title: "吃午饭".into(),
        location_id: "home:kitchen".into(),
        target_location_id: None,
        interruptibility: Interruptibility::SoftBusy,
        started_at_ms: now,
        expected_end_ms: now + 1_200_000,
        next_checkpoint_ms: None,
        is_external_lock: false,
        share_summary: "正在吃午饭".into(),
        engrossing_bp: 1000,
        stimulation_bp: 1000,
        energy_delta_per_hour: 800,
        social_delta_per_hour: 200,
        queued_template_id: None,
    });
    store.set_world_life_state_for_test(&st, now).unwrap();

    let gw = MockParityGateway::new(vec![
        Ok("中午想吃清淡热乎的面条。".into()),
        Ok(
            r#"{"dish":"菌菇清汤面","description":"鲜菌菇慢煮清汤配手工面","kind":"homemade"}"#
                .into(),
        ),
    ]);
    let mp = store.step_life_parity_once(&gw, now).unwrap();
    assert!(mp.meal_planned);
    assert_eq!(mp.meal_dish.as_deref(), Some("菌菇清汤面"));

    // Scan proactive sources -> creates `life_spillover` candidate from `meal_planned`.
    let created = store.scan_proactive_sources(now + 180_000).unwrap();
    assert!(created >= 1);

    let step = store
        .step_proactive_companion_once(&gw, now + 180_000)
        .unwrap();
    assert!(step.processed);
    assert_eq!(step.state.as_deref(), Some("shadowed"));

    let ov = store
        .admin_proactive_companion_overview(now + 180_000)
        .unwrap();
    let cands = ov["candidates"].as_array().unwrap();
    assert!(
        cands.iter().any(|c| {
            c["trigger_kind"] == "life_spillover"
                && c["context_fact"]
                    .as_str()
                    .unwrap_or("")
                    .contains("菌菇清汤面")
        }),
        "expected meal_planned life_spillover candidate: {cands:?}"
    );

    drop(store);
    let _ = std::fs::remove_dir_all(&dir);
}

/// LD-06 & LD-07: 07:30 daily intentions (timetable rejection + idempotency + L4 injection)
/// and yesterday ledger diary + highlights (feeding intentions & QZone material collection).
#[test]
fn ld_06_and_07_daily_0730_intentions_yesterday_diary_l4_and_qzone_highlights() {
    // Pure parser rejects explicit clock-time schedules.
    let parsed = parse_intentions(
        r#"{"intentions":[
            {"text":"08:00起床背单词","window":"morning"},
            {"text":"下午3点去买菜","window":"afternoon"},
            {"text":"上午翻一会儿书","window":"morning","affordance":"read"},
            {"text":"下午出门走一圈","window":"afternoon","affordance":"walk"},
            {"text":"晚上留一段安静发呆的时间","window":"evening"}
        ]}"#,
        "2026-11-22",
        4,
        1_000,
    );
    assert_eq!(parsed.len(), 3);
    assert!(
        parsed
            .iter()
            .all(|i| !i.text.contains("08:00") && !i.text.contains("3点"))
    );

    let dir = temp_dir("daily");
    let store = Store::open(&dir).unwrap();
    let map = sample_map();
    let profile = sample_profile();

    // 2025-11-22 07:29 local -> 07:30 local
    let t_0729 = 1_763_767_740_000_i64;
    let t_0730 = t_0729 + 60_000;
    let today = format_local_iso_date(t_0730, TZ_OFFSET);
    let yesterday = format_yesterday_iso_date(t_0730, TZ_OFFSET);

    let cfg = WorldLifeConfig {
        enabled: true,
        intentions_enabled: true,
        intentions_trigger_minute: 450, // 07:30
        intentions_count: 4,
        diary_enabled: true,
        meal_planner_enabled: false,
        daily_life_llm_budget: 4,
        ..WorldLifeConfig::default()
    };
    store.sync_world_life_from_config(&cfg, t_0729).unwrap();
    store
        .sync_world_life_packs(&map, "m1", &profile, "p1", t_0729)
        .unwrap();

    // Seed yesterday's real ledger event (public life event, NO private chat).
    let y_mid = t_0730 - DAY_MS + 5 * HOUR_MS;
    store
        .write(|tx| {
            super::world_life::record_life_event_pub_in_tx(
                tx,
                "seed:y1",
                "life_block_completed",
                y_mid,
                "public",
                json!({"detail": "下午在窗边安安静静翻完了半本书"}),
            )?;
            Ok(())
        })
        .unwrap();

    // At 07:29 -> neither diary nor intentions trigger!
    let gw_early = MockParityGateway::new(vec![]);
    let out_early = store.step_life_parity_once(&gw_early, t_0729).unwrap();
    assert!(!out_early.diary_written);
    assert_eq!(out_early.intentions_planned, 0);
    assert_eq!(gw_early.calls(), 0);

    // At 07:30 -> diary runs FIRST, then today's intentions receive yesterday's diary in prompt!
    let gw_0730 = MockParityGateway::new(vec![
        Ok(r#"{"diary":"昨天下午在窗边安安静静翻完了半本书，光线刚好，整个人都很放松，日子就这样慢慢走过去了。","highlights":["窗边翻完半本书","午后光线很舒服"]}"#.into()),
        Ok(r#"{"intentions":[
            {"text":"上午继续翻几页没看完的书","window":"morning","affordance":"read"},
            {"text":"中午认真吃顿热乎饭","window":"afternoon","affordance":"eat"},
            {"text":"晚上给自己留一会儿发呆的时间","window":"evening"}
        ]}"#.into()),
    ]);
    let out_0730 = store.step_life_parity_once(&gw_0730, t_0730).unwrap();
    assert!(out_0730.diary_written);
    assert!(!out_0730.diary_used_fallback);
    assert_eq!(out_0730.diary_date.as_deref(), Some(yesterday.as_str()));
    assert_eq!(out_0730.intentions_planned, 3);
    assert!(!out_0730.intentions_used_fallback);
    assert_eq!(out_0730.daily_life_budget_used, 2);

    // Verify intentions prompt actually received yesterday's diary text!
    let prompts = gw_0730.prompts();
    assert_eq!(prompts.len(), 2);
    assert!(
        prompts[1].1.contains("翻完了半本书"),
        "expected yesterday diary in intention prompt: {}",
        prompts[1].1
    );

    // Idempotent re-run at 07:35 does 0 LLM calls and inserts nothing duplicate.
    let out_again = store
        .step_life_parity_once(&gw_0730, t_0730 + 300_000)
        .unwrap();
    assert!(!out_again.diary_written);
    assert_eq!(out_again.intentions_planned, 0);
    assert_eq!(gw_0730.calls(), 2);

    // QZone factual context includes yesterday's diary highlights!
    let (_, _, feed_facts) = store
        .load_social_feed_draft_context(t_0730 + 300_000)
        .unwrap();
    assert!(
        feed_facts.iter().any(|f| f.contains("窗边翻完半本书")),
        "expected diary highlight in social feed facts: {feed_facts:?}"
    );

    // L4 enrichment on PersonaContext carries daily_life_context (intentions + yesterday diary) and hunger_label!
    let mut st = store.load_world_life_state().unwrap().unwrap();
    st.sleep.phase = SleepPhase::Awake;
    st.hunger_bp = 8200;
    st.last_meal_at_ms = Some(t_0730 - 9 * HOUR_MS);
    st.active_block = Some(ActiveLifeBlock {
        block_id: "act:quiet_read:l4test".into(),
        template_id: Some("quiet_read".into()),
        title: "翻会儿书".into(),
        location_id: "home:kitchen".into(),
        target_location_id: None,
        interruptibility: Interruptibility::Free,
        started_at_ms: t_0730,
        expected_end_ms: t_0730 + 1_200_000,
        next_checkpoint_ms: None,
        is_external_lock: false,
        share_summary: "正在桌边看书".into(),
        engrossing_bp: 1500,
        stimulation_bp: 1500,
        energy_delta_per_hour: 100,
        social_delta_per_hour: 200,
        queued_template_id: None,
    });
    store.set_world_life_state_for_test(&st, t_0730).unwrap();

    let mut persona = silian_world::PersonaContext {
        persona_id: "neutral_actor".into(),
        display_name: "Neutral".into(),
        identity_brief: "称呼：Neutral".into(),
        mood: silian_world::MoodState::CalmSteady,
        mood_guidance: "平稳".into(),
        presence: silian_world::Presence::Idle,
        relationship_tier: silian_world::RelationshipTier::Close,
        relationship_stance: "熟人".into(),
        boundary_guidance: Vec::new(),
        tone: "warm".into(),
        expression_rules: Vec::new(),
        worldbook_snippets: Vec::new(),
        negative_canon: Vec::new(),
        daily_texture: Vec::new(),
        voice_cues: Vec::new(),
        origin_memories: Vec::new(),
        local_time_label: None,
        calendar_kind_label: None,
        current_activity: None,
        hunger_label: None,
        daily_life_context: None,
        current_location: None,
        weather_label: None,
        sleep_phase_label: None,
        delay_context: None,
        interruption_context: None,
        group_permission_context: None,
        social_feed_self_context: None,
        plugin_context_snippets: Vec::new(),
        kb_rule_digests: Vec::new(),
        kb_recalled_notes: Vec::new(),
        expression_config: None,
        effective_tone: None,
        tone_range: None,
        protection_gate: None,
        priority_boundary_directive: None,
        living_self_context: None,
    };
    store
        .write(|tx| {
            super::world_life::enrich_persona_context_from_world_life_in_tx(
                tx,
                "nonexistent-turn",
                t_0730 + 60_000,
                &mut persona,
            )
        })
        .unwrap();
    assert!(
        persona.hunger_label.as_deref().unwrap_or("").contains("饿"),
        "expected hunger_label in L4: {:?}",
        persona.hunger_label
    );
    let dlc = persona.daily_life_context.as_deref().unwrap_or("");
    assert!(
        dlc.contains("翻几页没看完的书") && dlc.contains("翻完了半本书"),
        "expected intentions + yesterday diary in L4 daily_life_context: {dlc}"
    );
    assert_eq!(store.load_today_intentions(&today).unwrap().len(), 3);
    assert!(store.load_diary_for_date(&yesterday).unwrap().is_some());

    drop(store);
    let _ = std::fs::remove_dir_all(&dir);
}

/// LD-08 & LD-09: Group chat keyword direct pass-through + deterministic probability light gate
/// (pure rules + ingress/open consistency + WorldLife sleeping suppression).
#[test]
fn ld_08_and_09_group_keyword_passthrough_and_deterministic_prob_gate() {
    let t0 = 1_763_784_000_000_i64;
    let policy_mention = GroupPolicy {
        conversation: ConversationId("g-mention".into()),
        enabled: true,
        require_mention: true,
        cooldown_ms: 60_000,
        last_reply_at: None,
    };
    let join_cfg = GroupNaturalJoinConfig {
        natural_join: true,
        followup_window_ms: 90_000,
        density_window_ms: 300_000,
        density_max_replies: 3,
        fatigue_halflife_ms: 300_000,
    };
    let gate = GroupGateConfig {
        enabled: true,
        keywords: vec!["星轨".into(), "coffee".into()],
        keyword_bypass_require_mention: true,
        keyword_respect_cooldown: true,
        random_reply_prob_bp: 3000, // 30%
        random_bypass_require_mention: false,
        min_message_chars: 4,
        prob_max_fatigue_milli: 1500,
    };
    let heat = GroupConversationHeat::default();
    let aliases = vec!["Neutral".to_owned()];

    // LD-08: Keyword bypasses require_mention=true (case-insensitive).
    let v_kw = evaluate_group_trigger_v2(&GroupTriggerInput {
        policy: &policy_mention,
        join_cfg: &join_cfg,
        heat: &heat,
        addressing: GroupAddressing::OpenFloor,
        sender_actor: "u1",
        text: "今天想喝杯 COFFEE 提提神",
        is_command: false,
        persona_aliases: &aliases,
        recent_two_party_exchange: false,
        explicit_decline_until: None,
        now: t0,
        group_gate: Some(&gate),
        prob_seed: "msg-kw-1",
        policy_decision: None,
    });
    assert_eq!(v_kw, GroupTriggerVerdict::RespondKeyword);

    // DirectToOther one-vote veto beats keyword!
    let v_other = evaluate_group_trigger_v2(&GroupTriggerInput {
        policy: &policy_mention,
        join_cfg: &join_cfg,
        heat: &heat,
        addressing: GroupAddressing::DirectToOther,
        sender_actor: "u1",
        text: "@别人 你喝coffee吗",
        is_command: false,
        persona_aliases: &aliases,
        recent_two_party_exchange: false,
        explicit_decline_until: None,
        now: t0,
        group_gate: Some(&gate),
        prob_seed: "msg-kw-2",
        policy_decision: None,
    });
    assert_eq!(v_other, GroupTriggerVerdict::SilenceAddressedToOther);

    // Explicit decline ("别插嘴") beats keyword when Silian recently spoke in this group!
    let mut heat_recent = heat.clone();
    heat_recent.last_self_reply_at = Some(t0 - 15_000);
    let v_dec = evaluate_group_trigger_v2(&GroupTriggerInput {
        policy: &policy_mention,
        join_cfg: &join_cfg,
        heat: &heat_recent,
        addressing: GroupAddressing::OpenFloor,
        sender_actor: "u1",
        text: "别插嘴，星轨的事我俩自己说",
        is_command: false,
        persona_aliases: &aliases,
        recent_two_party_exchange: false,
        explicit_decline_until: None,
        now: t0,
        group_gate: Some(&gate),
        prob_seed: "msg-kw-3",
        policy_decision: None,
    });
    assert_eq!(v_dec, GroupTriggerVerdict::SilenceExplicitDecline);

    // LD-09: Deterministic probability light gate in open-floor group.
    let policy_open = GroupPolicy {
        conversation: ConversationId("g-open".into()),
        enabled: true,
        require_mention: false,
        cooldown_ms: 0,
        last_reply_at: None,
    };
    let mut hits = 0usize;
    for i in 0..500 {
        let seed = format!("prob-sample-{i}");
        let v = evaluate_group_trigger_v2(&GroupTriggerInput {
            policy: &policy_open,
            join_cfg: &join_cfg,
            heat: &heat,
            addressing: GroupAddressing::OpenFloor,
            sender_actor: "u1",
            text: "今天路边的树叶颜色还挺好看的",
            is_command: false,
            persona_aliases: &aliases,
            recent_two_party_exchange: false,
            explicit_decline_until: None,
            now: t0,
            group_gate: Some(&gate),
            prob_seed: &seed,
            policy_decision: None,
        });
        // Same seed MUST yield identical verdict on replay!
        let v_replay = evaluate_group_trigger_v2(&GroupTriggerInput {
            policy: &policy_open,
            join_cfg: &join_cfg,
            heat: &heat,
            addressing: GroupAddressing::OpenFloor,
            sender_actor: "u1",
            text: "今天路边的树叶颜色还挺好看的",
            is_command: false,
            persona_aliases: &aliases,
            recent_two_party_exchange: false,
            explicit_decline_until: None,
            now: t0 + 1_200, // Later open timestamp still yields identical verdict!
            group_gate: Some(&gate),
            prob_seed: &seed,
            policy_decision: None,
        });
        assert_eq!(v, v_replay);
        if v == GroupTriggerVerdict::RespondProbabilistic {
            hits += 1;
        }
    }
    assert!(
        (100..=200).contains(&hits),
        "expected ~30% (150/500) hits for prob_bp=3000, got {hits}"
    );

    // Short message (< min_message_chars=4) NEVER triggers probability gate even at 100%!
    let gate_full = GroupGateConfig {
        random_reply_prob_bp: 10_000,
        ..gate.clone()
    };
    let v_short = evaluate_group_trigger_v2(&GroupTriggerInput {
        policy: &policy_open,
        join_cfg: &join_cfg,
        heat: &heat,
        addressing: GroupAddressing::OpenFloor,
        sender_actor: "u1",
        text: "嗯嗯好",
        is_command: false,
        persona_aliases: &aliases,
        recent_two_party_exchange: false,
        explicit_decline_until: None,
        now: t0,
        group_gate: Some(&gate_full),
        prob_seed: "short-1",
        policy_decision: None,
    });
    assert_eq!(v_short, GroupTriggerVerdict::SilenceNoJoinSignal);

    // End-to-end Store ingress test: keyword triggers in require_mention=true group when awake,
    // and is suppressed when WorldLife is Sleeping!
    let dir = temp_dir("gate-store");
    let store = Store::open(&dir).unwrap();
    let map = sample_map();
    let profile = sample_profile();
    let route = Route {
        instance: "qq-gg".into(),
        self_id: "80001".into(),
    };
    let origin = Origin {
        route: route.clone(),
        generation: 1,
    };
    store
        .configure_onebot_route_with_access(
            route.clone(),
            &["10001".into()],
            true,
            &[],
            &["50001".into()],
            true, // require_mention = true!
            0,
            ChatBatchingConfig::default(),
        )
        .unwrap();
    store.on_connection_ready(&origin, t0 - 10_000).unwrap();
    store
        .sync_group_members(
            &origin,
            "50001",
            &["80001".into(), "10001".into()],
            t0 - 10_000,
        )
        .unwrap();
    store
        .admin_update_group_gate_config(&gate, t0 - 5_000)
        .unwrap();

    // Awake: keyword "星轨" bypasses require_mention=true -> inbox disposition = 'pending'.
    let ing1 = store
        .receive_platform(
            &origin,
            PlatformMessage {
                peer: Peer::Group("50001".into()),
                sender: "10001".into(),
                sender_nick: None,
                sender_card: None,
                sender_role: None,
                message_id: "gmsg-kw-awake".into(),
                occurred_ms: t0,
                segments: vec![Segment::Text("刚看到星轨新消息".into())],
            },
            t0,
        )
        .unwrap();
    let id1 = match ing1 {
        silian_protocol::Ingress::Accepted(id) => id.0,
        other => panic!("expected accepted, got {other:?}"),
    };
    let disp1: String = store
        .db
        .lock()
        .unwrap()
        .query_row(
            "select disposition from inbox where input_id=?1",
            [&id1],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(disp1, "pending");

    // Sleeping: WorldLife enabled + SleepPhase::Sleeping -> keyword gate MUST be suppressed ('silent')!
    let wl_cfg = WorldLifeConfig {
        enabled: true,
        ..WorldLifeConfig::default()
    };
    store.sync_world_life_from_config(&wl_cfg, t0).unwrap();
    store
        .sync_world_life_packs(&map, "m1", &profile, "p1", t0)
        .unwrap();
    let mut st = store.load_world_life_state().unwrap().unwrap();
    st.sleep.phase = SleepPhase::Sleeping;
    st.sleep.planned_wake_ms = Some(t0 + 4 * HOUR_MS);
    st.last_settled_ms = t0 + 10_000;
    store
        .set_world_life_state_for_test(&st, t0 + 10_000)
        .unwrap();

    let ing2 = store
        .receive_platform(
            &origin,
            PlatformMessage {
                peer: Peer::Group("50001".into()),
                sender: "10001".into(),
                sender_nick: None,
                sender_card: None,
                sender_role: None,
                message_id: "gmsg-kw-sleep".into(),
                occurred_ms: t0 + 10_000,
                segments: vec![Segment::Text("半夜还在聊星轨".into())],
            },
            t0 + 10_000,
        )
        .unwrap();
    let id2 = match ing2 {
        silian_protocol::Ingress::Accepted(id) => id.0,
        other => panic!("expected accepted, got {other:?}"),
    };
    let disp2: String = store
        .db
        .lock()
        .unwrap()
        .query_row(
            "select disposition from inbox where input_id=?1",
            [&id2],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(disp2, "silent");

    drop(store);
    let _ = std::fs::remove_dir_all(&dir);
}
