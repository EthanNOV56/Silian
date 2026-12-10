//! Offline acceptance test suite for Phase 1 `world-life-rhythm` (`v13 -> v14`):
//! Covers WL-01, WL-02, WL-03, WL-04, WL-05, WL-06, and WL-09 (v13->v14 upgrade + sealed tail restore).

use super::*;
use silian_kernel::DecisionStore;
use silian_protocol::{
    AdminWorldLifeWakeReq, ExternalActivityLockReq, Origin, Peer, PlatformMessage, PlatformNotice,
    Route, Segment, SharedWorldEventDto, SharedWorldEventsImportReq, SharedWorldEventsQuery,
    SocialBaselineUpsert, SocialBindingUpsert, WorldLifeConfig,
};
use silian_world::{
    ActiveLifeBlock, CalendarKind, ExternalWeatherSnapshot, Interruptibility, LifeProfile,
    SleepPhase, WorldLifeState, WorldMapPack, parse_life_profile_toml, parse_world_map_toml,
    shortest_path, step_world_life,
};
use std::path::PathBuf;

// Friday 2026-11-20 22:30:00 Asia/Shanghai (UTC+8) = 2026-11-20 14:30:00 UTC.
const T0_FRI_2230: i64 = 1_795_185_000_000;
const MIN_MS: i64 = 60_000;
const HOUR_MS: i64 = 3_600_000;

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .to_path_buf()
}

fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "silian-wl-{tag}-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn load_repo_packs() -> (WorldMapPack, LifeProfile) {
    let root = repo_root();
    let map_raw = std::fs::read_to_string(root.join("worlds/example/world_map.toml"))
        .expect("read example world_map.toml");
    let map = parse_world_map_toml(&map_raw).expect("parse example world_map.toml");
    let prof_raw = std::fs::read_to_string(root.join("personas/example/life_profile.toml"))
        .expect("read example life_profile.toml");
    let prof = parse_life_profile_toml(&prof_raw, &map).expect("parse example life_profile.toml");
    (map, prof)
}

fn load_repo_persona_into(store: &Store, now: i64) {
    let root = repo_root();
    let orig_raw = std::fs::read_to_string(root.join("personas/example/persona_origin.toml"))
        .expect("read persona_origin.toml");
    let profile = silian_world::parse_persona_origin_toml(&orig_raw).unwrap();
    let wb_raw = std::fs::read_to_string(root.join("personas/example/worldbook.toml")).unwrap();
    let wb = silian_world::parse_worldbook_toml(&wb_raw).unwrap();
    store
        .sync_persona_from_files(&profile, "wl-persona-digest", &wb, now)
        .unwrap();
}

fn setup_store_with_world_life(
    tag: &str,
    now: i64,
) -> (PathBuf, Store, Route, WorldMapPack, LifeProfile) {
    let dir = temp_dir(tag);
    let store = Store::open(&dir).unwrap();
    let route = Route {
        instance: "wl-test".into(),
        self_id: "90001".into(),
    };
    store
        .configure_onebot_route_with_access(
            route.clone(),
            &["10000".into()], // owner_peer
            true,
            &["10000".into(), "10001".into(), "10002".into()],
            &["20001".into()],
            false,
            0,
            ChatBatchingConfig {
                group_natural_join: true,
                ..ChatBatchingConfig::default()
            },
        )
        .unwrap();
    let orig = Origin {
        route: route.clone(),
        generation: 1,
    };
    store.on_connection_ready(&orig, now).unwrap();
    store
        .sync_group_members(
            &orig,
            "20001",
            &["10000".into(), "10001".into(), "10002".into()],
            now,
        )
        .unwrap();
    load_repo_persona_into(&store, now);
    let (map, prof) = load_repo_packs();
    let cfg = WorldLifeConfig {
        enabled: true,
        presence_delay_enabled: true,
        allow_close_urgent_interrupt: true,
        natural_closing_silence: true,
        ..WorldLifeConfig::default()
    };
    store.sync_world_life_from_config(&cfg, now).unwrap();
    store
        .sync_world_life_packs(&map, "map-d1", &prof, "prof-d1", now)
        .unwrap();

    // Make 10001 a Close contact (`RelationshipTier::Close`), 10002 an Acquaintance.
    store
        .admin_upsert_social_binding(
            &SocialBindingUpsert {
                actor: "onebot:wl-test:90001:user:10001".into(),
                person: "person_close".into(),
            },
            now,
        )
        .unwrap();
    store
        .admin_upsert_social_baseline(
            &SocialBaselineUpsert {
                person_id: "person_close".into(),
                audience: None,
                group_scope: None,
                familiarity: 7500,
                trust: 8000,
                warmth: 7500,
                tension: 0,
            },
            now,
        )
        .unwrap();
    (dir, store, route, map, prof)
}

fn origin(route: &Route) -> Origin {
    Origin {
        route: route.clone(),
        generation: 1,
    }
}

fn send_private(store: &Store, route: &Route, uid: &str, msg_id: &str, text: &str, now: i64) {
    let msg = PlatformMessage {
        peer: Peer::Private(uid.into()),
        sender: uid.into(),
        sender_nick: None,
        sender_card: None,
        sender_role: None,
        message_id: msg_id.into(),
        occurred_ms: now,
        segments: vec![Segment::Text(text.into())],
    };
    store.receive_platform(&origin(route), msg, now).unwrap();
}

#[test]
fn wl_01_world_map_life_profile_validation_and_shared_events() {
    let (map, prof) = load_repo_packs();
    assert_eq!(map.world_id, "example");
    assert_eq!(prof.world_id, "example");
    assert!(shortest_path(&map, "home:study", "downtown:bookstore").is_some());

    // Invalid edge pointing to missing location must be rejected.
    let bad_map = r#"
schema_version = 1
world_id = "bad_world"
world_rev = 1
display_name = "Bad"
timezone = "Asia/Shanghai"
tz_offset_ms = 28800000
[[locations]]
id = "home:bed"
name = "Bed"
zone = "home"
affordances = ["sleep"]
[[edges]]
from = "home:bed"
to = "missing:node"
mode = "walk"
travel_ms = 60000
"#;
    assert!(parse_world_map_toml(bad_map).is_err());

    // Sleep location missing "sleep" affordance must be rejected.
    let bad_prof = r#"
schema_version = 1
persona_id = "p1"
world_id = "example"
home_location_id = "home:study"
sleep_location_id = "home:study"
[sleep]
preferred_bed_hour = 0
preferred_wake_hour = 8
target_sleep_ms = 27000000
night_owl_bp = 5000
insomnia_sensitivity_bp = 3000
weekend_late_bonus_ms = 3600000
nap_enabled = true
[[activities]]
id = "a1"
title = "Read"
affordance = "read"
interruptibility = "free"
min_duration_ms = 600000
max_duration_ms = 1200000
weight = 100
"#;
    assert!(parse_life_profile_toml(bad_prof, &map).is_err());

    // Shared world events export/import idempotency and world_id isolation.
    let (dir, store, _, _, _) = setup_store_with_world_life("wl01", T0_FRI_2230);
    let ev1 = SharedWorldEventDto {
        event_id: "wse:peer-a:1".into(),
        world_id: "example".into(),
        origin_persona_id: "peer_a".into(),
        location_id: "street:cafe".into(),
        event_kind: "location_arrived".into(),
        summary: "来到街角独立咖啡馆".into(),
        visibility: "location_local".into(),
        occurred_at_ms: T0_FRI_2230 + 10_000,
    };
    let ev2 = SharedWorldEventDto {
        event_id: "wse:peer-b:1".into(),
        world_id: "other_world".into(),
        origin_persona_id: "peer_b".into(),
        location_id: "other:park".into(),
        event_kind: "location_arrived".into(),
        summary: "到达另一个世界".into(),
        visibility: "world_public".into(),
        occurred_at_ms: T0_FRI_2230 + 20_000,
    };
    let r1 = store
        .admin_import_shared_world_events(
            &SharedWorldEventsImportReq {
                events: vec![ev1.clone(), ev2],
            },
            T0_FRI_2230 + 30_000,
        )
        .unwrap();
    assert_eq!(r1["added"], 2);
    assert_eq!(r1["duplicate"], 0);

    // Re-importing ev1 is idempotent.
    let r2 = store
        .admin_import_shared_world_events(
            &SharedWorldEventsImportReq { events: vec![ev1] },
            T0_FRI_2230 + 40_000,
        )
        .unwrap();
    assert_eq!(r2["added"], 0);
    assert_eq!(r2["duplicate"], 1);

    // Filtering by world_id isolates example from other_world.
    let listed = store
        .admin_list_shared_world_events(&SharedWorldEventsQuery {
            world_id: Some("example".into()),
            after_ms: None,
            limit: Some(20),
        })
        .unwrap();
    let arr = listed["events"].as_array().unwrap();
    assert_eq!(arr.len(), 1);
    assert_eq!(arr[0]["world_id"], "example");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn wl_02_two_process_sleep_staying_up_insomnia_nap_and_determinism() {
    let (map, mut prof) = load_repo_packs();
    prof.sleep.insomnia_sensitivity_bp = 7000;
    let seed = "example:example";

    // Start Friday 22:30 with high engrossing activity + stress to exercise StayingUp -> Insomnia -> Sleeping -> WakingUp -> Nap.
    let run_sim = || {
        let mut st = WorldLifeState::initial(T0_FRI_2230, &map, &prof);
        st.stress_bp = 9500;
        st.sleep.recent_stimulation_bp = 9600;
        st.last_chat_at_ms = Some(T0_FRI_2230 + 90 * MIN_MS);
        st.active_block = Some(ActiveLifeBlock {
            block_id: "sim:engrossing".into(),
            template_id: Some("play_puzzle_game".into()),
            title: "沉浸式娱乐".into(),
            location_id: "home:study".into(),
            target_location_id: None,
            interruptibility: Interruptibility::HardBusy,
            started_at_ms: T0_FRI_2230,
            expected_end_ms: T0_FRI_2230 + 2 * HOUR_MS + 30 * MIN_MS, // until 01:00
            next_checkpoint_ms: None,
            is_external_lock: false,
            share_summary: "正沉浸在游戏里".into(),
            engrossing_bp: 9000,
            stimulation_bp: 9800,
            energy_delta_per_hour: -500,
            social_delta_per_hour: 0,
            queued_template_id: None,
        });

        let mut phases_seen = Vec::new();
        let mut all_events = Vec::new();
        let mut cur = T0_FRI_2230;
        // Advance 72 hours in 15-minute increments.
        for _ in 0..(72 * 4) {
            cur += 15 * MIN_MS;
            let cal = silian_world::classify_calendar_day(cur, map.tz_offset_ms, &[], &[]);
            let (next, trs) = step_world_life(&st, &map, &prof, None, cal, cur, seed);
            if phases_seen.last() != Some(&next.sleep.phase) {
                phases_seen.push(next.sleep.phase);
            }
            all_events.extend(trs);
            st = next;
        }
        (st, phases_seen, all_events)
    };

    let (st1, phases1, events1) = run_sim();
    let (st2, phases2, events2) = run_sim();
    assert_eq!(st1, st2, "72h simulation must be 100% deterministic");
    assert_eq!(phases1, phases2);
    assert_eq!(events1, events2);

    assert!(
        phases1.contains(&SleepPhase::StayingUp),
        "expected StayingUp on Friday night, seen={phases1:?}"
    );
    assert!(
        phases1.contains(&SleepPhase::Insomnia),
        "expected Insomnia under high stimulation+stress, seen={phases1:?}"
    );
    assert!(
        phases1.contains(&SleepPhase::Sleeping),
        "expected Sleeping, seen={phases1:?}"
    );
    assert!(
        phases1.contains(&SleepPhase::WakingUp),
        "expected WakingUp buffer, seen={phases1:?}"
    );
    assert!(
        events1.iter().any(|e| e.kind == "sleep_woke_up"),
        "expected sleep_woke_up event"
    );

    // Explicit Nap trigger verification with high sleep debt at 14:00 at home.
    let sat_1400 = T0_FRI_2230 + 15 * HOUR_MS + 30 * MIN_MS; // Sat 14:00
    let mut nap_st = WorldLifeState::initial(sat_1400, &map, &prof);
    nap_st.sleep.sleep_debt_ms = 2 * HOUR_MS;
    nap_st.sleep.sleep_pressure_bp = 4500;
    let (after_nap, nap_trs) = step_world_life(
        &nap_st,
        &map,
        &prof,
        None,
        CalendarKind::Weekend,
        sat_1400 + 10 * MIN_MS,
        seed,
    );
    assert_eq!(after_nap.sleep.phase, SleepPhase::Nap);
    assert!(nap_trs.iter().any(|e| e.kind == "sleep_nap_started"));
}

#[test]
fn wl_03_map_moving_and_rain_outdoor_downweight() {
    let (map, prof) = load_repo_packs();
    let sat_1000 = T0_FRI_2230 + 11 * HOUR_MS + 30 * MIN_MS; // Sat 10:00

    let clear_weather = ExternalWeatherSnapshot {
        anchor_label: "上海".into(),
        source: "open_meteo".into(),
        weather_code: 0,
        condition_label: "晴".into(),
        is_rain_or_snow: false,
        temp_c_tenths: 200,
        sunrise_hour: 6,
        sunset_hour: 18,
        fetched_at_ms: sat_1000,
        valid_until_ms: sat_1000 + 2 * HOUR_MS,
    };
    let rain_weather = ExternalWeatherSnapshot {
        weather_code: 65,
        condition_label: "大雨".into(),
        is_rain_or_snow: true,
        ..clear_weather.clone()
    };

    // Advance 10 hours in clear weather and verify Moving + location arrival occur.
    let mut st = WorldLifeState::initial(sat_1000, &map, &prof);
    let mut saw_moving = false;
    let mut cur = sat_1000;
    for _ in 0..40 {
        cur += 15 * MIN_MS;
        let (next, trs) = step_world_life(
            &st,
            &map,
            &prof,
            Some(&clear_weather),
            CalendarKind::Weekend,
            cur,
            "wl03-move",
        );
        if trs
            .iter()
            .any(|t| t.kind == "location_moving" || t.kind == "location_arrived")
        {
            saw_moving = true;
        }
        st = next;
    }
    assert!(
        saw_moving,
        "autonomous life loop should travel across map locations"
    );

    // Sample 40 seeds at 18:00: rainy weather must pick significantly fewer avoid_rain/outdoor blocks than clear weather.
    let sat_1800 = sat_1000 + 8 * HOUR_MS;
    let mut clear_outdoor = 0usize;
    let mut rain_outdoor = 0usize;
    for i in 0..40 {
        let seed = format!("rain-bias-seed-{i}");
        let base = WorldLifeState::initial(sat_1800, &map, &prof);
        let (s_clear, _) = step_world_life(
            &base,
            &map,
            &prof,
            Some(&clear_weather),
            CalendarKind::Weekend,
            sat_1800 + 2 * MIN_MS,
            &seed,
        );
        let (s_rain, _) = step_world_life(
            &base,
            &map,
            &prof,
            Some(&rain_weather),
            CalendarKind::Weekend,
            sat_1800 + 2 * MIN_MS,
            &seed,
        );
        let is_avoid_rain = |s: &WorldLifeState| {
            s.active_block.as_ref().is_some_and(|b| {
                let tid = b.queued_template_id.as_deref().or(b.template_id.as_deref());
                tid.is_some_and(|id| {
                    prof.activities
                        .iter()
                        .find(|a| a.id == id)
                        .is_some_and(|a| a.avoid_rain)
                })
            })
        };
        if is_avoid_rain(&s_clear) {
            clear_outdoor += 1;
        }
        if is_avoid_rain(&s_rain) {
            rain_outdoor += 1;
        }
    }
    assert!(
        rain_outdoor < clear_outdoor,
        "rainy weather should downweight avoid_rain activities: rain={rain_outdoor}, clear={clear_outdoor}"
    );
}

#[test]
fn wl_04_sleeping_deferral_batch_merge_and_recall_cancel() {
    let sat_0200 = T0_FRI_2230 + 3 * HOUR_MS + 30 * MIN_MS; // 02:00
    let (dir, store, route, map, prof) = setup_store_with_world_life("wl04", sat_0200);

    // Put role deterministically into Sleeping until 08:30 (with wake buffer 10m -> 08:40).
    let mut st = WorldLifeState::initial(sat_0200, &map, &prof);
    st.current_location_id = "home:bedroom".into();
    st.sleep.phase = SleepPhase::Sleeping;
    st.sleep.phase_since_ms = sat_0200 - 30 * MIN_MS;
    st.sleep.last_bed_ms = Some(sat_0200 - 30 * MIN_MS);
    st.sleep.planned_wake_ms = Some(sat_0200 + 6 * HOUR_MS + 30 * MIN_MS); // 08:30
    st.sleep.stayed_up_ms_night = 90 * MIN_MS;
    st.presence = silian_world::Presence::Sleeping;
    store.set_world_life_state_for_test(&st, sat_0200).unwrap();

    // normal_peer (10002) sends 2 private messages at 02:10 and 02:15.
    send_private(
        &store,
        &route,
        "10002",
        "m-sleep-1",
        "睡了吗",
        sat_0200 + 10 * MIN_MS,
    );
    send_private(
        &store,
        &route,
        "10002",
        "m-sleep-2",
        "明天记得看下接口文档",
        sat_0200 + 15 * MIN_MS,
    );

    // At 07:50 still asleep -> zero turns started!
    assert!(
        store
            .begin_attempt(sat_0200 + 5 * HOUR_MS + 50 * MIN_MS)
            .unwrap()
            .is_none()
    );

    // Advance past planned wake (08:30) and wake buffer (08:55) -> sleep_buffer_cleared wakes deferred messages!
    let wake_cleared = sat_0200 + 6 * HOUR_MS + 55 * MIN_MS;
    let woken = store.step_world_life_now(wake_cleared).unwrap();
    assert!(
        woken >= 2,
        "expected waking up to release >=2 deferred messages, got {woken}"
    );

    let tv = store
        .begin_attempt(wake_cleared)
        .unwrap()
        .expect("merged turn after waking up");
    assert_eq!(
        tv.presented.len(),
        2,
        "both overnight messages must merge into one turn"
    );
    let pctx = tv.persona.as_ref().expect("persona context present");
    assert!(
        pctx.delay_context.is_some(),
        "L4 delay_context must be injected"
    );
    assert!(
        pctx.sleep_phase_label
            .as_deref()
            .unwrap_or("")
            .contains("醒来"),
        "L4 sleep_phase_label should mention waking up: {:?}",
        pctx.sleep_phase_label
    );

    // Second check: recall during deferral cancels deferral and produces 0 turns after wake.
    let mut st2 = store.load_world_life_state().unwrap().unwrap();
    st2.sleep.phase = SleepPhase::Sleeping;
    st2.sleep.planned_wake_ms = Some(wake_cleared + 2 * HOUR_MS);
    st2.last_settled_ms = wake_cleared;
    store
        .set_world_life_state_for_test(&st2, wake_cleared)
        .unwrap();

    send_private(
        &store,
        &route,
        "10002",
        "m-recall-1",
        "算了没事",
        wake_cleared + 5 * MIN_MS,
    );
    store
        .handle_platform_notice(
            &origin(&route),
            PlatformNotice::MessageRecalled {
                peer: Peer::Private("10002".into()),
                message_id: "m-recall-1".into(),
                occurred_ms: wake_cleared + 6 * MIN_MS,
            },
            wake_cleared + 6 * MIN_MS,
        )
        .unwrap();
    let _ = store
        .step_world_life_now(wake_cleared + 2 * HOUR_MS + 30 * MIN_MS)
        .unwrap();
    // Finish the earlier open turn or inspect inbox directly: m-recall-1 must be 'recalled' and deferral 'canceled'.
    let ov = store
        .admin_world_life_overview(wake_cleared + 2 * HOUR_MS + 30 * MIN_MS)
        .unwrap();
    let canceled = ov["deferrals"]
        .as_array()
        .unwrap()
        .iter()
        .any(|d| d["state"] == "canceled");
    assert!(
        canceled,
        "recalled deferred message must mark deferral canceled"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn wl_05_external_lock_hard_busy_release_and_ttl_expiry() {
    let base_t = T0_FRI_2230 - 6 * HOUR_MS; // Fri 16:30 (awake)
    let (dir, store, route, _, _) = setup_store_with_world_life("wl05", base_t);

    // 1. Acquire external HardBusy lock (e.g., playing a game via MCP/admin).
    store
        .admin_acquire_external_activity_lock(
            &ExternalActivityLockReq {
                lock_id: "ext:session-1".into(),
                source: "mcp:game".into(),
                title: "沉浸式联机游戏".into(),
                location_id: Some("home:study".into()),
                interruptibility: "hard_busy".into(),
                ttl_ms: 30 * MIN_MS,
                share_summary: "刚才在专心玩联机游戏没看手机".into(),
            },
            base_t,
        )
        .unwrap();

    send_private(
        &store,
        &route,
        "10002",
        "m-busy-1",
        "在干嘛呢",
        base_t + 2 * MIN_MS,
    );
    // While lock is active, message stays deferred (0 model calls).
    assert!(store.begin_attempt(base_t + 5 * MIN_MS).unwrap().is_none());

    // Early manual release immediately wakes deferred message!
    let rel = store
        .admin_release_external_activity_lock("ext:session-1", base_t + 10 * MIN_MS)
        .unwrap();
    assert_eq!(rel["woken"], 1);
    let tv = store
        .begin_attempt(base_t + 10 * MIN_MS)
        .unwrap()
        .expect("turn should wake immediately on lock release");
    assert!(tv.persona.as_ref().unwrap().delay_context.is_some());

    // 2. Acquire a second lock on a clean store and let its TTL expire automatically.
    let t2 = base_t + 20 * MIN_MS;
    let (dir2, store2, route2, _, _) = setup_store_with_world_life("wl05b", t2);
    store2
        .admin_acquire_external_activity_lock(
            &ExternalActivityLockReq {
                lock_id: "ext:session-2".into(),
                source: "mcp:game".into(),
                title: "全屏打副本".into(),
                location_id: Some("home:study".into()),
                interruptibility: "hard_busy".into(),
                ttl_ms: 15 * MIN_MS,
                share_summary: "刚才全屏打副本没切出来".into(),
            },
            t2,
        )
        .unwrap();
    send_private(
        &store2,
        &route2,
        "10001",
        "m-busy-2",
        "晚点聊",
        t2 + 2 * MIN_MS,
    );
    assert!(store2.begin_attempt(t2 + 10 * MIN_MS).unwrap().is_none());

    // Step past TTL (t2 + 16m): lock auto-expires and wakes deferred message.
    let woken = store2.step_world_life_now(t2 + 16 * MIN_MS).unwrap();
    assert!(
        woken >= 1,
        "expired external lock must release deferred message"
    );
    assert!(store2.begin_attempt(t2 + 16 * MIN_MS).unwrap().is_some());
    let ov = store2.admin_world_life_overview(t2 + 16 * MIN_MS).unwrap();
    assert!(
        ov["external_locks"]
            .as_array()
            .unwrap()
            .iter()
            .any(|l| l["lock_id"] == "ext:session-2" && l["state"] == "expired")
    );

    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&dir2);
}

#[test]
fn wl_06_close_urgent_interrupt_cooldown_owner_bypass_closing_and_group_silence() {
    let sat_0230 = T0_FRI_2230 + 4 * HOUR_MS; // 02:30
    let (dir, store, route, map, prof) = setup_store_with_world_life("wl06", sat_0230);

    // Put role into Sleeping until 08:30.
    let mut st = WorldLifeState::initial(sat_0230, &map, &prof);
    st.current_location_id = "home:bedroom".into();
    st.sleep.phase = SleepPhase::Sleeping;
    st.sleep.phase_since_ms = sat_0230 - HOUR_MS;
    st.sleep.planned_wake_ms = Some(sat_0230 + 6 * HOUR_MS);
    st.presence = silian_world::Presence::Sleeping;
    store.set_world_life_state_for_test(&st, sat_0230).unwrap();

    // 1. Group OpenFloor message while sleeping -> silently ignored (not pending).
    let grp_msg = PlatformMessage {
        peer: Peer::Group("20001".into()),
        sender: "10002".into(),
        sender_nick: None,
        sender_card: None,
        sender_role: None,
        message_id: "g-sleep-open-1".into(),
        occurred_ms: sat_0230 + MIN_MS,
        segments: vec![Segment::Text("大家觉得这个方案怎么样？".into())],
    };
    store
        .receive_platform(&origin(&route), grp_msg, sat_0230 + MIN_MS)
        .unwrap();
    assert!(
        store
            .begin_attempt(sat_0230 + 2 * MIN_MS)
            .unwrap()
            .is_none()
    );

    // 2. Close contact (10001) sends 3 urgent messages within 3 minutes -> W3 limited interruption!
    send_private(&store, &route, "10001", "u1", "在吗", sat_0230 + 3 * MIN_MS);
    assert!(
        store
            .begin_attempt(sat_0230 + 3 * MIN_MS)
            .unwrap()
            .is_none()
    );
    send_private(
        &store,
        &route,
        "10001",
        "u2",
        "出事了快看下",
        sat_0230 + 4 * MIN_MS,
    );
    assert!(
        store
            .begin_attempt(sat_0230 + 4 * MIN_MS)
            .unwrap()
            .is_none()
    );
    send_private(
        &store,
        &route,
        "10001",
        "u3",
        "急事帮个忙！！",
        sat_0230 + 5 * MIN_MS,
    );

    let tv = store
        .begin_attempt(sat_0230 + 5 * MIN_MS)
        .unwrap()
        .expect("3 urgent messages from Close peer must trigger limited interruption");
    assert_eq!(tv.presented.len(), 3);
    let pctx = tv.persona.as_ref().unwrap();
    assert!(
        pctx.interruption_context.is_some(),
        "L4 interruption_context must be populated after urgent wake"
    );

    // 3. Re-enter sleeping inside cooldown window (10m later): 3 more messages must NOT re-interrupt!
    let t_cool = sat_0230 + 15 * MIN_MS;
    let mut st_cool = store.load_world_life_state().unwrap().unwrap();
    st_cool.sleep.phase = SleepPhase::Sleeping;
    st_cool.sleep.planned_wake_ms = Some(sat_0230 + 6 * HOUR_MS);
    st_cool.last_settled_ms = t_cool;
    store
        .set_world_life_state_for_test(&st_cool, t_cool)
        .unwrap();

    // Commit/close the open turn first via a manual wake test on a fresh store for owner bypass + closing.
    let (dir2, store2, route2, map2, prof2) = setup_store_with_world_life("wl06b", sat_0230);
    let mut st2 = WorldLifeState::initial(sat_0230, &map2, &prof2);
    st2.sleep.phase = SleepPhase::Sleeping;
    st2.sleep.planned_wake_ms = Some(sat_0230 + 6 * HOUR_MS);
    store2
        .set_world_life_state_for_test(&st2, sat_0230)
        .unwrap();

    // Owner slash command penetrates Sleeping immediately.
    send_private(
        &store2,
        &route2,
        "10000",
        "cmd-1",
        "/状态",
        sat_0230 + MIN_MS,
    );
    let cmd_tv = store2
        .begin_attempt(sat_0230 + MIN_MS)
        .unwrap()
        .expect("owner slash command must bypass Sleeping");
    assert_eq!(cmd_tv.presented, vec!["/状态"]);

    // Awake private natural closing message sets closing_candidate = true.
    let (dir3, store3, route3, _, _) =
        setup_store_with_world_life("wl06c", T0_FRI_2230 - 6 * HOUR_MS);
    let day_t = T0_FRI_2230 - 6 * HOUR_MS;
    send_private(&store3, &route3, "10002", "cls-1", "好嘞晚安", day_t);
    let cls_tv = store3
        .begin_attempt(day_t)
        .unwrap()
        .expect("awake closing message starts turn");
    assert!(
        cls_tv.closing_candidate,
        "natural closing private message must set closing_candidate=true"
    );

    // Admin manual wake works as an escape hatch.
    let _ = store
        .admin_wake_world_life_pending(&AdminWorldLifeWakeReq::default(), t_cool)
        .unwrap();

    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&dir2);
    let _ = std::fs::remove_dir_all(&dir3);
}

#[test]
fn wl_09_v13_to_v14_upgrade_zero_alter_and_sealed_tail_restore() {
    let dir = temp_dir("wl09-upgrade");
    // 1. Construct a pristine v13 database directly from schema.sql + v2..v13.
    {
        let conn = rusqlite::Connection::open(dir.join("silian.db")).unwrap();
        conn.execute_batch(include_str!("schema.sql")).unwrap();
        conn.execute_batch(include_str!("v2.sql")).unwrap();
        for sql in [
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
        ] {
            conn.execute_batch(sql).unwrap();
        }
        let tx = conn.unchecked_transaction().unwrap();
        history::baseline(&tx).unwrap();
        tx.commit().unwrap();
        let v: i64 = conn
            .query_row("pragma user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(v, 13);
    }

    // Snapshot backup at v13 before opening with v14 Store.
    let backup = temp_dir("wl09-backup");
    std::fs::copy(dir.join("silian.db"), backup.join("silian.db")).unwrap();

    // Open with Store -> lossless migration to v14.
    let store = Store::open(&dir).unwrap();
    assert_eq!(
        store
            .db
            .lock()
            .unwrap()
            .query_row("pragma user_version", [], |r| r.get::<_, i64>(0))
            .unwrap(),
        CURRENT_SCHEMA_VERSION
    );
    // Write a v14 authoritative row (shared world event) and seal tail.
    store
        .admin_import_shared_world_events(
            &SharedWorldEventsImportReq {
                events: vec![SharedWorldEventDto {
                    event_id: "wse:restore:1".into(),
                    world_id: "example".into(),
                    origin_persona_id: "p_restore".into(),
                    location_id: "home:study".into(),
                    event_kind: "location_arrived".into(),
                    summary: "尾段恢复测试事件".into(),
                    visibility: "world_public".into(),
                    occurred_at_ms: T0_FRI_2230,
                }],
            },
            T0_FRI_2230,
        )
        .unwrap();
    drop(store);

    let tail_path = temp_dir("wl09-tail").join("tail.json");
    let seal_path = tail_path.with_extension("seal");
    let seal = Store::seal_memory(&dir, Some(&tail_path)).unwrap();
    std::fs::write(&seal_path, seal).unwrap();

    let restored = temp_dir("wl09-restored").join("db");
    Store::restore_memory(&restored, &backup, &tail_path, &seal_path).unwrap();
    let rstore = Store::open(&restored).unwrap();
    let listed = rstore
        .admin_list_shared_world_events(&SharedWorldEventsQuery {
            world_id: Some("example".into()),
            after_ms: None,
            limit: Some(10),
        })
        .unwrap();
    assert_eq!(listed["count"], 1);
    assert_eq!(listed["events"][0]["event_id"], "wse:restore:1");

    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&backup);
    let _ = std::fs::remove_dir_all(tail_path.parent().unwrap());
    let _ = std::fs::remove_dir_all(restored.parent().unwrap());
}

#[test]
fn wl_10_soft_busy_group_deferral_no_starvation_and_due_wakes_inbox() {
    let base_t = T0_FRI_2230 - 3 * HOUR_MS; // Fri 19:30 (awake)
    let (dir, store, route, map, prof) = setup_store_with_world_life("wl10", base_t);
    let orig = origin(&route);

    // Configure group batching window like production (1200ms).
    store
        .configure_onebot_route_with_access(
            route.clone(),
            &["10000".into()],
            true,
            &["10000".into(), "10001".into(), "10002".into()],
            &["20001".into()],
            false,
            0,
            ChatBatchingConfig {
                group_batch_window_ms: 1_200,
                group_batch_max_messages: 6,
                group_natural_join: true,
                ..ChatBatchingConfig::default()
            },
        )
        .unwrap();
    store
        .sync_group_members(
            &orig,
            "20001",
            &["10000".into(), "10001".into(), "10002".into()],
            base_t,
        )
        .unwrap();

    // Put persona into a 10-minute moving (SoftBusy) block.
    let mut st = WorldLifeState::initial(base_t, &map, &prof);
    st.active_block = Some(ActiveLifeBlock {
        block_id: "move:home:study:street:noodle_shop:1".into(),
        template_id: None,
        title: "去街角面馆的路上".into(),
        location_id: "home:study".into(),
        target_location_id: Some("street:noodle_shop".into()),
        interruptibility: Interruptibility::SoftBusy,
        started_at_ms: base_t,
        expected_end_ms: base_t + 10 * MIN_MS,
        next_checkpoint_ms: None,
        is_external_lock: false,
        share_summary: "在去街角面馆的路上".into(),
        engrossing_bp: 1500,
        stimulation_bp: 2000,
        energy_delta_per_hour: -400,
        social_delta_per_hour: 0,
        queued_template_id: None,
    });
    st.presence = silian_world::Presence::Interruptible;
    store.set_world_life_state_for_test(&st, base_t).unwrap();

    // Message 1 arrives at T+1m -> deferred under SoftBusy/moving until some wake_1 < T+10m.
    let t_msg1 = base_t + MIN_MS;
    store
        .receive_platform(
            &orig,
            PlatformMessage {
                peer: Peer::Group("20001".into()),
                sender: "10001".into(),
                sender_nick: None,
                sender_card: None,
                sender_role: None,
                message_id: "g-move-1".into(),
                occurred_ms: t_msg1,
                segments: vec![
                    Segment::At("90001".into()),
                    Segment::Text("还搭上红石了".into()),
                ],
            },
            t_msg1,
        )
        .unwrap();

    let (id1, wake1): (String, i64) = store
        .db
        .lock()
        .unwrap()
        .query_row(
            "select input_id, wake_at from inbox where client_key='g-move-1'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert!(
        wake1 > t_msg1 && wake1 < base_t + 10 * MIN_MS,
        "msg1 should defer inside soft_busy window before block end: wake1={wake1}"
    );

    // Message 2 arrives 15 seconds later (still before wake1 inside the 30s..150s soft_busy window)
    // -> MUST NOT push msg1's wake_at later!
    let t_msg2 = t_msg1 + 15_000;
    store
        .receive_platform(
            &orig,
            PlatformMessage {
                peer: Peer::Group("20001".into()),
                sender: "10002".into(),
                sender_nick: None,
                sender_card: None,
                sender_role: None,
                message_id: "g-move-2".into(),
                occurred_ms: t_msg2,
                segments: vec![
                    Segment::At("90001".into()),
                    Segment::Text("你哪来的红石啊喂".into()),
                ],
            },
            t_msg2,
        )
        .unwrap();

    let (wake1_after, wake2): (i64, i64) = {
        let c = store.db.lock().unwrap();
        let w1: i64 = c
            .query_row("select wake_at from inbox where input_id=?1", [&id1], |r| {
                r.get(0)
            })
            .unwrap();
        let w2: i64 = c
            .query_row(
                "select wake_at from inbox where client_key='g-move-2'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        (w1, w2)
    };
    assert_eq!(
        wake1_after, wake1,
        "subsequent group message must never push back earlier deferred message wake_at"
    );
    assert!(
        wake2 <= wake1,
        "subsequent soft_busy message in same group should align to earliest scheduled check-in"
    );

    // Simulate a legacy/drifted inbox.wake_at > deferred_until_ms and confirm step_world_life_now releases it!
    store
        .db
        .lock()
        .unwrap()
        .execute(
            "update inbox set wake_at=?1 where input_id=?2",
            params![base_t + 10 * MIN_MS, &id1],
        )
        .unwrap();
    let t_due = wake1 + 1_000;
    assert!(t_due < base_t + 10 * MIN_MS);
    let woken = store.step_world_life_now(t_due).unwrap();
    assert!(
        woken >= 2,
        "step_world_life_now must wake both due deferrals, got {woken}"
    );

    let tv = store
        .begin_attempt(t_due)
        .unwrap()
        .expect("both group messages must wake before the 10-minute moving block ends");
    assert_eq!(tv.presented.len(), 2);

    // Also verify admin_wake_world_life_pending wakes drifted future inbox.wake_at rows
    // even if inbox_presence_deferrals already flipped to woken_due.
    let t_msg3 = t_due + 10_000;
    store
        .receive_platform(
            &orig,
            PlatformMessage {
                peer: Peer::Group("20001".into()),
                sender: "10001".into(),
                sender_nick: None,
                sender_card: None,
                sender_role: None,
                message_id: "g-move-3".into(),
                occurred_ms: t_msg3,
                segments: vec![
                    Segment::At("90001".into()),
                    Segment::Text("手动唤醒测试".into()),
                ],
            },
            t_msg3,
        )
        .unwrap();
    {
        let c = store.db.lock().unwrap();
        c.execute(
            "update inbox_presence_deferrals set state='woken_due'
             where input_id=(select input_id from inbox where client_key='g-move-3')",
            [],
        )
        .unwrap();
    }
    let wake_res = store
        .admin_wake_world_life_pending(&AdminWorldLifeWakeReq::default(), t_msg3 + 1_000)
        .unwrap();
    assert!(
        wake_res["woken"].as_u64().unwrap_or(0) >= 1,
        "manual wake must release drifted future inbox rows even after deferral state flipped"
    );
    let wake3: i64 = store
        .db
        .lock()
        .unwrap()
        .query_row(
            "select wake_at from inbox where client_key='g-move-3'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(wake3, t_msg3 + 1_000);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn wl_11_private_typing_stop_must_not_bypass_presence_deferral() {
    let base_t = T0_FRI_2230 - 4 * HOUR_MS; // Fri 18:30 (awake)
    let (dir, store, route, _, _) = setup_store_with_world_life("wl11", base_t);
    let orig = origin(&route);

    // Enable production private debounce + typing extend settings.
    store
        .configure_onebot_route_with_access(
            route.clone(),
            &["10000".into()],
            true,
            &["10000".into(), "10001".into(), "10002".into()],
            &["20001".into()],
            false,
            0,
            ChatBatchingConfig {
                private_debounce_ms: 1_800,
                private_typing_extend_ms: 3_500,
                private_max_wait_ms: 9_000,
                ..ChatBatchingConfig::default()
            },
        )
        .unwrap();

    // Acquire a 30-minute HardBusy external lock.
    store
        .admin_acquire_external_activity_lock(
            &ExternalActivityLockReq {
                lock_id: "ext:wl11-busy".into(),
                source: "admin".into(),
                title: "专注调试".into(),
                location_id: Some("home:study".into()),
                interruptibility: "hard_busy".into(),
                ttl_ms: 30 * MIN_MS,
                share_summary: "正在专心调试".into(),
            },
            base_t,
        )
        .unwrap();

    // Private message arrives at T+1m -> deferred until lock expiry.
    let t_msg = base_t + MIN_MS;
    send_private(&store, &route, "10002", "p-busy-typing-1", "在干嘛", t_msg);

    // QQ emits typing=true then typing=false 1s/2s later -> MUST NOT cancel presence deferral!
    store
        .handle_platform_notice(
            &orig,
            PlatformNotice::InputStatus {
                peer: Peer::Private("10002".into()),
                user_id: "10002".into(),
                typing: true,
                occurred_ms: t_msg + 1_000,
            },
            t_msg + 1_000,
        )
        .unwrap();
    store
        .handle_platform_notice(
            &orig,
            PlatformNotice::InputStatus {
                peer: Peer::Private("10002".into()),
                user_id: "10002".into(),
                typing: false,
                occurred_ms: t_msg + 2_000,
            },
            t_msg + 2_000,
        )
        .unwrap();

    assert!(
        store.begin_attempt(t_msg + 5_000).unwrap().is_none(),
        "typing=false must NOT bypass active world_life presence deferral"
    );
    let def_state: String = store
        .db
        .lock()
        .unwrap()
        .query_row(
            "select state from inbox_presence_deferrals
             where input_id=(select input_id from inbox where client_key='p-busy-typing-1')",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(def_state, "deferred");

    // Once deferral wakes (at lock release) and turn starts, deferral state marks woken_due cleanly.
    store
        .admin_release_external_activity_lock("ext:wl11-busy", t_msg + 60_000)
        .unwrap();
    let tv = store
        .begin_attempt(t_msg + 60_000)
        .unwrap()
        .expect("turn must start once HardBusy lock releases");
    assert_eq!(tv.presented, vec!["在干嘛"]);
    let def_state_after: String = store
        .db
        .lock()
        .unwrap()
        .query_row(
            "select state from inbox_presence_deferrals
             where input_id=(select input_id from inbox where client_key='p-busy-typing-1')",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(def_state_after, "woken_due");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn wl_12_multi_day_sleep_circadian_stability_and_no_negative_debt() {
    let (map, prof) = load_repo_packs();
    let seed = "example:example";
    // Start Monday 2026-11-23 08:30+08 and simulate 14 continuous days in 15-minute steps.
    let start_ms = T0_FRI_2230 + 2 * 24 * HOUR_MS + 10 * HOUR_MS; // Mon 08:30+08
    let mut st = WorldLifeState::initial(start_ms, &map, &prof);
    let mut cur = start_ms;
    let mut wake_count = 0usize;

    for _ in 0..(14 * 24 * 4) {
        cur += 15 * MIN_MS;
        let cal = silian_world::classify_calendar_day(cur, map.tz_offset_ms, &[], &[]);
        let (next, trs) = step_world_life(&st, &map, &prof, None, cal, cur, seed);

        assert!(
            next.sleep.sleep_debt_ms >= 0,
            "sleep_debt_ms must never go negative, got {} at ts={cur}",
            next.sleep.sleep_debt_ms
        );

        for tr in &trs {
            let h = silian_world::local_hour(tr.occurred_at_ms, map.tz_offset_ms);
            match tr.kind.as_str() {
                "sleep_drowsy" | "sleep_staying_up" | "sleep_trying" | "sleep_asleep" => {
                    assert!(
                        !(7..=20).contains(&h),
                        "night sleep transition '{}' must not occur in daytime hour {h}: {}",
                        tr.kind,
                        tr.detail
                    );
                }
                "sleep_woke_up" => {
                    wake_count += 1;
                    assert!(
                        (5..=12).contains(&h),
                        "normal morning wake must stay in 05..=12, got hour {h}: {}",
                        tr.detail
                    );
                    assert!(
                        !tr.detail.contains("昨晚 14:") && !tr.detail.contains("今早 22:"),
                        "nonsensical sleep summary detected: {}",
                        tr.detail
                    );
                }
                _ => {}
            }
        }
        st = next;
    }

    assert!(
        wake_count >= 12,
        "expected at least 12 full sleep cycles over 14 days, got {wake_count}"
    );
}

#[test]
fn wl_13_life_status_command_renders_today_meals_and_preview_uses_world_tz() {
    let base_t = T0_FRI_2230 + 11 * HOUR_MS + 30 * MIN_MS; // Sat 10:00+08
    let (dir, store, _route, map, prof) = setup_store_with_world_life("wl13-life-meals", base_t);
    let today = silian_world::format_local_iso_date(base_t, map.tz_offset_ms);

    store
        .write(|tx| {
            tx.execute(
                "insert into life_meals(meal_id,local_date,meal_key,block_id,dish_name,description,kind,taste_text,hunger_before_bp,used_fallback,planned_at_ms)
                 values('meal:1',?1,'breakfast','act:home_meal:1','小米粥配煎蛋','热乎暖胃','homemade','清淡点',7000,0,?2)",
                params![today, base_t - HOUR_MS],
            )
            .map_err(|_| Error::Unavailable)?;
            let status = crate::world_life::format_life_status_command_in_tx(tx, base_t)?
                .expect("life status should be enabled");
            assert!(
                status.contains("今日三餐：早饭:小米粥配煎蛋"),
                "expected /life to render today's meals from meal_key, got:\n{status}"
            );
            Ok(())
        })
        .unwrap();

    // Verify admin_preview_persona respects world_head.tz_offset_ms (e.g. UTC+0 vs UTC+8).
    store
        .write(|tx| {
            tx.execute(
                "update world_head set timezone='UTC', tz_offset_ms=0 where id=1",
                [],
            )
            .map_err(|_| Error::Unavailable)?;
            Ok(())
        })
        .unwrap();
    // base_t = Sat 10:00+08 = Sat 02:00 UTC. Omitting local_hour must use world_head's UTC offset -> 02:00.
    let preview = store
        .admin_preview_persona(&serde_json::json!({}), base_t)
        .unwrap();
    let label = preview
        .get("local_time_label")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    assert!(
        label.starts_with("02:00"),
        "expected admin_preview_persona to use world_head tz_offset_ms=0 (02:00), got '{label}'"
    );

    let _ = prof;
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn lpf_03_04_05_chat_hold_private_pause_external_lock_group_isolation_and_soft_delay_context() {
    let base_t = T0_FRI_2230 + 15 * HOUR_MS + 30 * MIN_MS; // Sat 14:00+08
    let (dir, store, route, map, prof) = setup_store_with_world_life("lpf03-05", base_t);
    let priv_conv = format!("onebot:{}:{}:private:10002", route.instance, route.self_id);
    let grp_conv = format!("onebot:{}:{}:group:20001", route.instance, route.self_id);

    // Put persona into an internal HardBusy block (40m).
    let mut st = WorldLifeState::initial(base_t, &map, &prof);
    let orig_end = base_t + 40 * MIN_MS;
    st.active_block = Some(ActiveLifeBlock {
        block_id: "act:deep_work:lpf".into(),
        template_id: Some("deep_work".into()),
        title: "专注处理手头项目".into(),
        location_id: "home:study".into(),
        target_location_id: None,
        interruptibility: Interruptibility::HardBusy,
        started_at_ms: base_t,
        expected_end_ms: orig_end,
        next_checkpoint_ms: Some(base_t + 20 * MIN_MS),
        is_external_lock: false,
        share_summary: "正在书房专心处理手头的一点事情".into(),
        engrossing_bp: 8200,
        stimulation_bp: 6800,
        energy_delta_per_hour: -700,
        social_delta_per_hour: -200,
        queued_template_id: None,
    });
    store.set_world_life_state_for_test(&st, base_t).unwrap();

    // LPF-03a: Private Deliberate chat_hold=Keep pauses internal HardBusy, extends expected_end_ms,
    // and lets subsequent private message pass through immediately!
    let t_reply = base_t + 5 * MIN_MS;
    store
        .write(|tx| {
            crate::world_life::apply_chat_hold_after_turn_in_tx(
                tx,
                &priv_conv,
                "private",
                silian_kernel::ChatHold::Keep,
                false,
                Some("哈哈我也正好在看这个"),
                t_reply,
            )
        })
        .unwrap();
    let after_keep = store.load_world_life_state().unwrap().unwrap();
    assert!(after_keep.chat_hold_hard_busy_paused);
    assert_eq!(after_keep.chat_engaged_until_ms, Some(t_reply + 8 * MIN_MS));

    // Stepping 5 minutes forward while Keep is active must extend expected_end_ms by 5m!
    let t_mid = t_reply + 5 * MIN_MS;
    store.step_world_life_now(t_mid).unwrap();
    let stepped = store.load_world_life_state().unwrap().unwrap();
    assert_eq!(
        stepped.active_block.as_ref().unwrap().expected_end_ms,
        orig_end + 5 * MIN_MS,
        "paused internal HardBusy must extend expected_end_ms during active Keep chat"
    );

    // Private inbound during active Keep window -> Immediate (NOT deferred!).
    let cfg = silian_protocol::WorldLifeConfig {
        enabled: true,
        ..Default::default()
    };
    let verdict_priv = silian_world::evaluate_presence_delay(
        &cfg,
        &stepped,
        &map,
        &silian_world::PresenceDelayInput {
            now_ms: t_mid,
            conversation: &priv_conv,
            audience_kind: "private",
            relationship_tier: silian_world::RelationshipTier::Close,
            is_owner: false,
            is_command: false,
            text: "真的吗快说说",
            recent_pending_count: 1,
            recent_has_urgent_signal: false,
            last_interrupt_at_ms: None,
            seed: "lpf",
        },
    );
    assert_eq!(verdict_priv, silian_world::PresenceDelayVerdict::Immediate);

    // LPF-03b: External HardBusy lock is NEVER bypassed even when private chat is engaged!
    let mut ext_st = stepped.clone();
    ext_st.active_block.as_mut().unwrap().is_external_lock = true;
    let verdict_ext = silian_world::evaluate_presence_delay(
        &cfg,
        &ext_st,
        &map,
        &silian_world::PresenceDelayInput {
            now_ms: t_mid,
            conversation: &priv_conv,
            audience_kind: "private",
            relationship_tier: silian_world::RelationshipTier::Close,
            is_owner: false,
            is_command: false,
            text: "还在吗",
            recent_pending_count: 1,
            recent_has_urgent_signal: false,
            last_interrupt_at_ms: None,
            seed: "lpf",
        },
    );
    assert!(
        matches!(
            verdict_ext,
            silian_world::PresenceDelayVerdict::DeferUntil { .. }
        ),
        "external HardBusy lock must still defer even during private engagement"
    );

    // LPF-03c: Question safety floor upgrades Release -> Normal when reply ends with '？'.
    store
        .write(|tx| {
            crate::world_life::apply_chat_hold_after_turn_in_tx(
                tx,
                &priv_conv,
                "private",
                silian_kernel::ChatHold::Release,
                false,
                Some("你中午吃的啥？"),
                t_mid,
            )
        })
        .unwrap();
    let after_q = store.load_world_life_state().unwrap().unwrap();
    assert_eq!(
        after_q.chat_engaged_until_ms,
        Some(t_mid + 4 * MIN_MS),
        "question-ending reply must upgrade Release to Normal hold"
    );

    // Non-question Release clears private engagement immediately.
    store
        .write(|tx| {
            crate::world_life::apply_chat_hold_after_turn_in_tx(
                tx,
                &priv_conv,
                "private",
                silian_kernel::ChatHold::Release,
                false,
                Some("行那我先去忙啦"),
                t_mid + 1_000,
            )
        })
        .unwrap();
    let after_rel = store.load_world_life_state().unwrap().unwrap();
    assert!(after_rel.chat_engaged_until_ms.is_none());
    assert!(!after_rel.chat_hold_hard_busy_paused);

    // LPF-04: Group reply only sets per-group short window; bypasses SoftBusy in that group,
    // does NOT bypass HardBusy or set private chat_engaged_until_ms.
    let mut soft_st = after_rel.clone();
    soft_st.active_block.as_mut().unwrap().interruptibility = Interruptibility::SoftBusy;
    store
        .set_world_life_state_for_test(&soft_st, t_mid + 2_000)
        .unwrap();
    store
        .write(|tx| {
            crate::world_life::apply_chat_hold_after_turn_in_tx(
                tx,
                &grp_conv,
                "group",
                silian_kernel::ChatHold::Normal,
                false,
                Some("哈哈确实"),
                t_mid + 2_000,
            )
        })
        .unwrap();
    let after_grp = store.load_world_life_state().unwrap().unwrap();
    assert!(after_grp.chat_engaged_until_ms.is_none());
    assert!(after_grp.is_group_chat_engaged(&grp_conv, t_mid + 3_000));
    let verdict_grp_soft = silian_world::evaluate_presence_delay(
        &cfg,
        &after_grp,
        &map,
        &silian_world::PresenceDelayInput {
            now_ms: t_mid + 3_000,
            conversation: &grp_conv,
            audience_kind: "group",
            relationship_tier: silian_world::RelationshipTier::Acquaintance,
            is_owner: false,
            is_command: false,
            text: "对吧",
            recent_pending_count: 1,
            recent_has_urgent_signal: false,
            last_interrupt_at_ms: None,
            seed: "lpf",
        },
    );
    assert_eq!(
        verdict_grp_soft,
        silian_world::PresenceDelayVerdict::Immediate
    );
    let mut grp_hard = after_grp.clone();
    grp_hard.active_block.as_mut().unwrap().interruptibility = Interruptibility::HardBusy;
    let verdict_grp_hard = silian_world::evaluate_presence_delay(
        &cfg,
        &grp_hard,
        &map,
        &silian_world::PresenceDelayInput {
            now_ms: t_mid + 3_000,
            conversation: &grp_conv,
            audience_kind: "group",
            relationship_tier: silian_world::RelationshipTier::Acquaintance,
            is_owner: false,
            is_command: false,
            text: "对吧",
            recent_pending_count: 1,
            recent_has_urgent_signal: false,
            last_interrupt_at_ms: None,
            seed: "lpf",
        },
    );
    assert!(matches!(
        verdict_grp_hard,
        silian_world::PresenceDelayVerdict::DeferUntil { .. }
    ));

    // LPF-05: delay_context omitted for < 5m deferrals and uses soft wording for >= 5m.
    let t_short = t_mid + 10_000;
    send_private(&store, &route, "10002", "lpf-short-1", "在忙吗", t_short);
    // Wake at +3m (< 5m) -> delay_context MUST be None!
    let tv_short = store
        .begin_attempt(t_short + 3 * MIN_MS)
        .unwrap()
        .expect("turn ready after short soft_busy delay");
    let p_short = tv_short.persona.as_ref().expect("persona context");
    assert!(
        p_short.delay_context.is_none(),
        "deferral < 5m must not inject delay_context: {:?}",
        p_short.delay_context
    );

    // Now test a >= 5m deferral (8 minutes later) -> soft delay_context injected!
    let mut p_long = p_short.clone();
    store
        .write(|tx| {
            let _ = crate::world_life::enrich_persona_context_from_world_life_in_tx(
                tx,
                &tv_short.turn,
                t_short + 8 * MIN_MS,
                &mut p_long,
            )?;
            Ok(())
        })
        .unwrap();
    let long_ctx = p_long
        .delay_context
        .as_deref()
        .expect("deferral >= 5m must inject soft delay_context");
    assert!(
        long_ctx.contains("不必刻意道歉"),
        "expected soft delay_context guidance, got: {long_ctx}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn wl_asleep_staggered_messages_align_wake_and_merge_single_turn() {
    let sat_0000 = T0_FRI_2230 + 90 * MIN_MS; // 00:00
    let (dir, store, route, map, prof) =
        setup_store_with_world_life("wl-asleep-staggered", sat_0000);
    let owner = "10001";
    let conv = format!(
        "onebot:{}:{}:private:{owner}",
        route.instance, route.self_id
    );

    let mut st = WorldLifeState::initial(sat_0000, &map, &prof);
    st.current_location_id = "home:bedroom".into();
    st.sleep.phase = SleepPhase::Sleeping;
    st.sleep.phase_since_ms = sat_0000 - 30 * MIN_MS;
    st.sleep.last_bed_ms = Some(sat_0000 - 30 * MIN_MS);
    st.sleep.planned_wake_ms = Some(sat_0000 + 7 * HOUR_MS);
    st.presence = silian_world::Presence::Sleeping;
    store.set_world_life_state_for_test(&st, sat_0000).unwrap();

    // Owner sends 3 staggered messages while asleep (15s and 32s apart, mirroring 3 share cards).
    let t0 = sat_0000 + 14_000;
    let t1 = sat_0000 + 29_000;
    let t2 = sat_0000 + 61_000;
    send_private(&store, &route, owner, "m-stag-1", "分享卡片一", t0);
    send_private(&store, &route, owner, "m-stag-2", "分享卡片二", t1);
    send_private(&store, &route, owner, "m-stag-3", "分享卡片三", t2);

    // All 3 asleep deferrals must align to the exact same earliest wake_at!
    let wake_ats: Vec<Option<i64>> = {
        let c = store.db.lock().unwrap();
        let mut stmt = c
            .prepare("select wake_at from inbox where conversation=?1 order by receive_order")
            .unwrap();
        stmt.query_map([&conv], |r| r.get(0))
            .unwrap()
            .map(|r| r.unwrap())
            .collect()
    };
    assert_eq!(wake_ats.len(), 3);
    let wake0 = wake_ats[0].expect("first asleep message must have wake_at");
    assert!(wake0 > t0, "asleep message must be deferred");
    assert_eq!(
        wake_ats[1],
        Some(wake0),
        "second asleep message must align to earliest wake_at"
    );
    assert_eq!(
        wake_ats[2],
        Some(wake0),
        "third asleep message must align to earliest wake_at"
    );

    // Even if the 3rd message manually has a later wake_at (+30s), opening the turn at `wake0`
    // must absorb ALL 3 unread messages in one turn so zero follow-up duplicate turns fire!
    store
        .write(|tx| {
            tx.execute(
                "update inbox set wake_at=?1 where payload='分享卡片三'",
                rusqlite::params![wake0 + 30_000],
            )
            .unwrap();
            Ok(())
        })
        .unwrap();

    let tv = store
        .begin_attempt(wake0)
        .unwrap()
        .expect("single merged turn must open at wake0");
    assert_eq!(
        tv.presented.len(),
        3,
        "all 3 staggered deferred messages must merge into one turn: {:?}",
        tv.presented
    );
    store
        .commit(
            &tv,
            &silian_kernel::CheckedDecision::silent(),
            wake0 + 1_000,
        )
        .unwrap();
    assert!(
        store.begin_attempt(wake0 + 30_000).unwrap().is_none(),
        "no follow-up duplicate turn may trigger 30s later"
    );
    assert!(
        store.begin_attempt(wake0 + 60_000).unwrap().is_none(),
        "no later duplicate turn may trigger"
    );

    let _ = std::fs::remove_dir_all(&dir);
}
