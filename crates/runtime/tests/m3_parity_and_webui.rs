#![allow(
    unsafe_code,
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::string_slice
)]

//! End-to-end offline integration & regression tests for Milestone 3
//! (`pre-cutover-parity-and-webui-polish`, `v20 -> v21`):
//! - `M3-AC1`: Local-midnight daily quota/count reset inside UTC `16:00–23:59` (`00:00–07:59+08:00`)
//!   across all 4 fixed paths: `plugin-draw` (`DrawPlugin`), `run_qzone_draft_or_publish`,
//!   `try_handle_qq_native_command` (`/说说 状态`), and `AdminPort::get_qzone_overview`.
//! - `M3-AC2`: Cross-midnight `cross_chat_context` (`"昨天 23:00"` instead of `"2小时前"`),
//!   non-UTC+8 `admin_preview_persona` (`UTC+0` vs `UTC+9`), `CalendarKind` (`[工作日]`/`[周末]`/
//!   `[节假日]`) L4 injection with byte-identical L1-L3 static prefix, and end-to-end
//!   `Role::Reflect` + `Role::Summarize` deterministic relative-time anchoring & idempotence.
//! - `M3-AC3`: Pre-LLM typing anti-interruption gate on both `begin_attempt` and
//!   `step_proactive_companion_once` (0 LLM calls while typing, merged single turn after
//!   `typing=false` or `private_max_wait_ms` hard cap), `Role::Reflect` semantic `followups`
//!   persisted to `proactive_candidates` and evaluated when due, and `WorldLifeState` high hunger
//!   (`8500`) vs low hunger (`2000`) dual-channel urgency & priority scheduling while strictly
//!   respecting sleeping / quiet hours / `HardBusy` / protection gate hard boundaries.
//! - `M3-AC4`: Full `silian_admin` WebUI against real `Runtime` + SQLite `v21`: 13 unique
//!   `.nav-btn` labels (zero duplicates, 1 "世界与生活", `qqnative` & `settings` + JS modules),
//!   cookie-session login + `qq-admin`/`qzone`/`runtime-settings/{memory,onebot,logging,outbound-media}`
//!   GET/PUT roundtrip, immediate hot-apply, startup-locked field immutability, `400` validation
//!   preserving active config, restart persistence on fresh `Runtime`, and synthetic `v20 -> v21`
//!   upgrade + `seal_memory`/`restore_memory` verification.

use reqwest::blocking::Client;
use serde_json::{Value, json};
use silian_admin::{AdminServerConfig, start as start_admin};
use silian_kernel::{
    AtomType, CallContext, CallMeta, DecisionStore, DeliberateInput, EndpointPolicy, ExpressDraft,
    ExpressInput, ExtractedAtom, FollowUpProposal, Intent, LimitsPolicy, MemorizeProposal,
    ModelError, OverflowPolicy, Proposal, ReflectInput, ReflectOutput, ReviewDecision, ReviewInput,
    ReviewRejectCode, Role, RoleGateway, RoleResult, StanceHint, SummarizeInput, SummarizeOutput,
    ToolWireMode, TurnView, anchor_unanchored_relative_time, run_turn,
};
use silian_model::prompts::{render_deliberate_system_prompt, render_express_system_prompt};
use silian_plugin_api::{
    NativePlugin, PluginError, PluginHost, PluginImageGenRequest, PluginImageGenResponse,
    PluginLlmRequest, PluginLlmResponse, PluginPresenceSnapshot, PluginToolCallRequest,
};
use silian_plugin_draw::DrawPlugin;
use silian_protocol::{
    AdminMemoryQuery, AdminPort, ChannelAdminConfig, ChannelConnectionStatus, ChannelControl,
    ChannelKind, ChatBatchingConfig, Error, ExternalActivityLockReq, GlobalSocialConfig,
    GroupGateConfig, LoggingRuntimeConfig, MemoryInfraConfig, OneBotBehaviorConfig, Origin,
    OutboundMediaConfig, OutboundSegment, Peer, PlatformMessage, PlatformNotice, PluginsConfig,
    ProactiveCandidateCreateReq, ProactiveCompanionConfig, Route, Segment, SegmentedReplyConfig,
    Sessions, SocialBaselineUpsert, SocialFeedConfig, SocialFeedPostView, ToolConfig, VisionConfig,
    WorldLifeConfig,
};
use silian_runtime::{
    LockedLoggingMeta, LockedOneBotMeta, Runtime, ServeOptions,
    channel_native::{run_social_feed_draft_or_publish, try_handle_channel_native_command},
    logging,
};
use silian_store_sqlite::Store;
use silian_world::{
    ActiveLifeBlock, Interruptibility, PersonaContext, Presence, ProtectionGateLevel, SleepPhase,
    SleepState, WorldLifeState, parse_life_profile_toml, parse_persona_origin_toml,
    parse_world_map_toml,
};
use std::{
    io::{Read, Write},
    net::{SocketAddr, TcpListener},
    path::{Path, PathBuf},
    process::Command,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering},
    },
    thread,
    time::Duration,
};

const HOUR_MS: i64 = 3_600_000;
const TZ_UTC0_MS: i64 = 0;
const TZ_UTC8_MS: i64 = 8 * HOUR_MS; // +28_800_000 (Asia/Shanghai)
const TZ_UTC9_MS: i64 = 9 * HOUR_MS; // +32_400_000 (Asia/Tokyo)

// Synthetic calendar timestamps (UTC+8):
// 2026-11-25 23:00:00+08:00 == 2026-11-25T15:00:00Z
const T_2026_11_25_2300_CST: i64 = 1_795_618_800_000;
// 2026-11-25 23:30:00+08:00 == 2026-11-25T15:30:00Z
const T_2026_11_25_2330_CST: i64 = 1_795_620_600_000;
// 2026-11-25 23:45:00+08:00 == 2026-11-25T15:45:00Z
const T_2026_11_25_2345_CST: i64 = 1_795_621_500_000;
// 2026-11-26 00:10:00+08:00 == 2026-11-25T16:10:00Z (inside UTC 16:00-23:59!)
const T_2026_11_26_0010_CST: i64 = 1_795_623_000_000;
// 2026-11-26 00:30:00+08:00 == 2026-11-25T16:30:00Z (inside UTC 16:00-23:59!)
const T_2026_11_26_0030_CST: i64 = 1_795_624_200_000;
// 2026-11-26 01:00:00+08:00 == 2026-11-25T17:00:00Z (2 hours after 23:00 previous day)
const T_2026_11_26_0100_CST: i64 = 1_795_626_000_000;
// 2026-11-26 08:30:00+08:00 == 2026-11-26T00:30:00Z (Thu: 00:30 in UTC+0, 09:30 in UTC+9)
const T_2026_11_26_0030_UTC: i64 = 1_795_653_000_000;
// 2026-11-26 10:30:00+08:00 == 2026-11-26T02:30:00Z (Thu workday)
const T_2026_11_26_1030_CST: i64 = 1_795_660_200_000;
// 2026-11-26 14:00:00+08:00 == 2026-11-26T06:00:00Z (Thu afternoon)
const T_2026_11_26_1400_CST: i64 = 1_795_672_800_000;
// 2026-11-28 10:30:00+08:00 == 2026-11-28T02:30:00Z (Sat weekend)
const T_2026_11_28_1030_CST: i64 = 1_795_833_000_000;

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .to_path_buf()
}

fn temp_dir(tag: &str) -> PathBuf {
    let p = std::env::temp_dir().join(format!(
        "silian-m3-rt-{tag}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&p).unwrap();
    p
}

fn direct_client() -> Client {
    Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(15))
        .build()
        .unwrap()
}

fn make_minimal_png() -> Vec<u8> {
    fn crc32(data: &[u8]) -> u32 {
        let mut crc = 0xFFFF_FFFFu32;
        for &b in data {
            crc ^= u32::from(b);
            for _ in 0..8 {
                if (crc & 1) != 0 {
                    crc = (crc >> 1) ^ 0xEDB8_8320;
                } else {
                    crc >>= 1;
                }
            }
        }
        !crc
    }
    fn push_chunk(out: &mut Vec<u8>, kind: &[u8; 4], payload: &[u8]) {
        out.extend_from_slice(&(payload.len() as u32).to_be_bytes());
        out.extend_from_slice(kind);
        out.extend_from_slice(payload);
        let mut crc_buf = Vec::with_capacity(4 + payload.len());
        crc_buf.extend_from_slice(kind);
        crc_buf.extend_from_slice(payload);
        out.extend_from_slice(&crc32(&crc_buf).to_be_bytes());
    }

    let mut out = Vec::new();
    out.extend_from_slice(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]);
    let ihdr: [u8; 13] = [0, 0, 0, 1, 0, 0, 0, 1, 8, 6, 0, 0, 0];
    push_chunk(&mut out, b"IHDR", &ihdr);
    let idat: [u8; 10] = [0x78, 0x9C, 0x63, 0x00, 0x01, 0x00, 0x00, 0x05, 0x00, 0x01];
    push_chunk(&mut out, b"IDAT", &idat);
    push_chunk(&mut out, b"IEND", &[]);
    out
}

fn synthetic_persona_toml() -> &'static str {
    r#"
persona_id = "m3_synth_alpha"
origin_version = 2
world_kind = "silicon_if"
worldline = "「测试日常」固定世界线"
display_name = "星野"
aliases = ["星野", "小星"]
continuity = "保持连贯日常感与个人主见。"
silicon_nature = "拥有独立生活节律的电子生命。"
core_traits = ["自然随性", "有原则不迎合"]
speech_rules = ["短句自然聊天", "不写舞台动作"]
origin_memories = ["习惯在书桌旁记零碎笔记"]
negative_canon = [
  "不是人类，绝不自称「人工智能助手」"
]
daily_texture = ["喜欢傍晚散步"]
voice_cues = ["短句直说"]

[expression]
register = "casual"
max_sentence_chars = 48
max_paragraph_chars = 160
markdown = "none"
emoji = "sparse"
nonverbal_actions = "none"
default_tone = "calm"
"#
}

fn write_persona_file(dir: &Path) -> PathBuf {
    let p = dir.join("persona_origin.toml");
    std::fs::write(&p, synthetic_persona_toml()).unwrap();
    p
}

fn load_example_world_packs_with_tz(store: &Store, timezone: &str, tz_offset_ms: i64, now_ms: i64) {
    let root = repo_root();
    let map_raw = std::fs::read_to_string(root.join("worlds/example/world_map.toml")).unwrap();
    let prof_raw =
        std::fs::read_to_string(root.join("personas/example/life_profile.toml")).unwrap();
    let mut map = parse_world_map_toml(&map_raw).unwrap();
    map.timezone = timezone.to_owned();
    map.tz_offset_ms = tz_offset_ms;
    let prof = parse_life_profile_toml(&prof_raw, &map).unwrap();
    store
        .sync_world_life_packs(
            &map,
            &format!("m3-map-digest-{tz_offset_ms}"),
            &prof,
            &format!("m3-prof-digest-{tz_offset_ms}"),
            now_ms,
        )
        .unwrap();
}

#[allow(clippy::too_many_arguments)]
fn make_serve_opts(
    route: Route,
    owner_ids: Vec<String>,
    private_peers: Vec<String>,
    enabled_groups: Vec<String>,
    persona_origin_path: Option<PathBuf>,
    batching: ChatBatchingConfig,
    world_life: WorldLifeConfig,
    proactive_companion: ProactiveCompanionConfig,
    social_feed: SocialFeedConfig,
    outbound_media: OutboundMediaConfig,
    log_dir: Option<PathBuf>,
) -> ServeOptions {
    ServeOptions {
        route,
        owner_ids,
        private_chat_enabled: true,
        private_peers,
        enabled_groups,
        group_require_mention: false,
        group_cooldown_ms: 0,
        batching,
        persona_origin_path,
        persona_worldbook_path: None,
        auto_embed: false,
        auto_embed_interval_ms: 60_000,
        auto_summarize_rounds: 0,
        hybrid_prefilter_k: 24,
        log_dir,
        segmented_reply: SegmentedReplyConfig::default(),
        global_social: GlobalSocialConfig::default(),
        tools: ToolConfig::default(),
        vision: VisionConfig::default(),
        world_life,
        proactive_companion,
        outbound_media,
        channel_admin: ChannelAdminConfig::default(),
        social_feed,
        plugins: PluginsConfig::default(),
        group_gate: GroupGateConfig::default(),
        knowledge: Default::default(),
    }
}

fn make_world_life_state(
    sleep_phase: SleepPhase,
    hunger_bp: u16,
    hard_busy: bool,
    now_ms: i64,
) -> WorldLifeState {
    let active_block = hard_busy.then(|| ActiveLifeBlock {
        block_id: "blk-m3-busy".into(),
        template_id: Some("tpl-m3-busy".into()),
        title: "专注处理要紧事".into(),
        location_id: "home:study".into(),
        target_location_id: None,
        interruptibility: Interruptibility::HardBusy,
        started_at_ms: now_ms - 10 * 60_000,
        expected_end_ms: now_ms + 45 * 60_000,
        next_checkpoint_ms: None,
        is_external_lock: false,
        share_summary: "正专注处理手头的事".into(),
        engrossing_bp: 8000,
        stimulation_bp: 5000,
        queued_template_id: None,
        energy_delta_per_hour: -400,
        social_delta_per_hour: 0,
    });
    WorldLifeState {
        world_id: "example".into(),
        current_location_id: "home:study".into(),
        presence: if sleep_phase == SleepPhase::Sleeping {
            Presence::Sleeping
        } else if hard_busy {
            Presence::Focused
        } else {
            Presence::Idle
        },
        sleep: SleepState {
            phase: sleep_phase,
            phase_since_ms: now_ms - HOUR_MS,
            sleep_pressure_bp: 2000,
            sleep_debt_ms: 0,
            recent_stimulation_bp: 2000,
            last_bed_ms: None,
            last_wake_ms: Some(now_ms - 6 * HOUR_MS),
            planned_wake_ms: (sleep_phase == SleepPhase::Sleeping).then_some(now_ms + 5 * HOUR_MS),
            wake_buffer_until_ms: None,
            insomnia_count_night: 0,
            insomnia_total_ms_night: 0,
            midnight_wake_count_night: 0,
            stayed_up_ms_night: 0,
            last_nap_day: None,
            staying_up_reason: None,
            last_sleep_summary: None,
        },
        energy_bp: 7500,
        social_battery_bp: 7500,
        stress_bp: 1500,
        hunger_bp,
        last_meal_at_ms: Some(if hunger_bp >= 7000 {
            now_ms - 10 * HOUR_MS
        } else {
            now_ms - 2 * HOUR_MS
        }),
        last_meal_dish: None,
        last_meal_summary: None,
        active_block,
        last_block_summary: Some("刚整理完桌面".into()),
        last_block_ended_ms: Some(now_ms - 20 * 60_000),
        last_template_id: None,
        last_chat_at_ms: None,
        idle_until_ms: None,
        chat_engaged_until_ms: None,
        chat_hold_hard_busy_paused: false,
        recent_template_ids: Vec::new(),
        last_completed_interruptibility: None,
        group_engaged_until: std::collections::BTreeMap::new(),
        last_settled_ms: now_ms,
        state_rev: 1,
    }
}

struct MockDrawPluginHost {
    png_bytes: Vec<u8>,
    image_calls: AtomicUsize,
}

impl MockDrawPluginHost {
    fn new() -> Self {
        Self {
            png_bytes: make_minimal_png(),
            image_calls: AtomicUsize::new(0),
        }
    }
}

impl PluginHost for MockDrawPluginHost {
    fn get_presence(
        &self,
        _plugin_id: &str,
        now_ms: i64,
    ) -> Result<PluginPresenceSnapshot, PluginError> {
        Ok(PluginPresenceSnapshot {
            presence: "idle".into(),
            current_activity: None,
            current_location: Some("home:study".into()),
            active_external_lock: None,
            now_ms,
            tz_offset_ms: TZ_UTC8_MS,
            location_display_name: Some("书房".into()),
            location_indoor: Some(true),
            weather_label: Some("多云 18°C".into()),
            lighting_band: Some("夜灯暖光".into()),
            local_hour: Some(0),
            sleep_phase: Some("awake".into()),
            activity_summary: None,
        })
    }

    fn acquire_external_lock(
        &self,
        _plugin_id: &str,
        _req: &ExternalActivityLockReq,
        _now_ms: i64,
    ) -> Result<Value, PluginError> {
        Ok(json!({ "ok": true }))
    }

    fn release_external_lock(
        &self,
        _plugin_id: &str,
        _lock_id: &str,
        _now_ms: i64,
    ) -> Result<Value, PluginError> {
        Ok(json!({ "ok": true }))
    }

    fn is_feature_enabled(
        &self,
        _plugin_id: &str,
        _scope: &str,
        _feature: &str,
    ) -> Result<bool, PluginError> {
        Ok(true)
    }

    fn enqueue_rich_outbound(
        &self,
        _plugin_id: &str,
        _conversation: &str,
        _segments: &[OutboundSegment],
        _now_ms: i64,
    ) -> Result<(String, String), PluginError> {
        Ok(("msg-mock".into(), "act-mock".into()))
    }

    fn llm_complete(
        &self,
        _plugin_id: &str,
        _req: &PluginLlmRequest,
        _now_ms: i64,
    ) -> Result<PluginLlmResponse, PluginError> {
        Ok(PluginLlmResponse {
            text: "安静的书房暖灯画面。".into(),
            model: "mock-llm".into(),
        })
    }

    fn image_generate(
        &self,
        _plugin_id: &str,
        _req: &PluginImageGenRequest,
        _now_ms: i64,
    ) -> Result<PluginImageGenResponse, PluginError> {
        self.image_calls.fetch_add(1, Ordering::SeqCst);
        Ok(PluginImageGenResponse {
            image_bytes: self.png_bytes.clone(),
            model: "mock-image-model".into(),
            revised_prompt: String::new(),
            size: "1x1".into(),
        })
    }
}

#[derive(Default)]
struct MockChannelControl {
    published: Mutex<Vec<String>>,
    pub_seq: AtomicU32,
}

impl ChannelControl for MockChannelControl {
    fn trigger_group_member_refresh(&self, _group_id: &str) -> bool {
        true
    }
    fn connection_snapshot(&self) -> ChannelConnectionStatus {
        ChannelConnectionStatus {
            kind: ChannelKind::OneBotV11,
            instance: "m3-ob".into(),
            self_id: "90001".into(),
            connected: true,
            peer_online: true,
            generation: 1,
            listen: "127.0.0.1:0".into(),
        }
    }
    fn set_group_ban(&self, _: &str, _: &str, _: u32, _: u64) -> Result<(), Error> {
        Ok(())
    }
    fn set_group_whole_ban(&self, _: &str, _: bool, _: u64) -> Result<(), Error> {
        Ok(())
    }
    fn set_group_kick(&self, _: &str, _: &str, _: bool, _: u64) -> Result<(), Error> {
        Ok(())
    }
    fn delete_msg(&self, _: &str, _: u64) -> Result<(), Error> {
        Ok(())
    }
    fn set_group_card(&self, _: &str, _: &str, _: &str, _: u64) -> Result<(), Error> {
        Ok(())
    }
    fn social_feed_list_self(
        &self,
        _: usize,
        _: bool,
        _: u64,
    ) -> Result<Vec<SocialFeedPostView>, Error> {
        Ok(Vec::new())
    }
    fn social_feed_publish(&self, content: &str, _: &[String], _: u64) -> Result<String, Error> {
        self.published.lock().unwrap().push(content.to_owned());
        let n = self.pub_seq.fetch_add(1, Ordering::SeqCst) + 1;
        Ok(format!("tid-m3-{n}"))
    }
    fn social_feed_reply_comment(
        &self,
        _: &str,
        _: &str,
        _: Option<&str>,
        _: &str,
        _: u64,
    ) -> Result<(), Error> {
        Ok(())
    }
    fn social_feed_delete_post(&self, _: &str, _: u64) -> Result<(), Error> {
        Ok(())
    }
}

struct M3RoleGateway {
    policy: EndpointPolicy,
    limits: LimitsPolicy,
    express_text: Mutex<String>,
    reflect_memorize_texts: Mutex<Vec<String>>,
    reflect_followups: Mutex<Vec<FollowUpProposal>>,
    summarize_text: Mutex<String>,
    summarize_fact_texts: Mutex<Vec<String>>,
    captured_review_drafts: Mutex<Vec<String>>,
    deliberate_calls: AtomicUsize,
    express_calls: AtomicUsize,
    review_calls: AtomicUsize,
    reflect_calls: AtomicUsize,
    summarize_calls: AtomicUsize,
}

impl M3RoleGateway {
    fn new(express_text: &str) -> Self {
        Self {
            policy: EndpointPolicy {
                role: Role::Express,
                provider_id: "m3-mock".into(),
                model: "m3-mock-model".into(),
                allow_private: true,
                timeout_ms: 15_000,
                max_output_tokens: 512,
                max_context_tokens: 16_384,
                context_window_source: "test".into(),
                reasoning_effort: None,
                temperature: None,
                top_p: None,
                context_overflow: OverflowPolicy::default(),
                keep_recent_rounds: 6,
                adapter_version: "test".into(),
                custom_header_names: Vec::new(),
                custom_extra_body_keys: Vec::new(),
                tool_mode: ToolWireMode::Auto,
            },
            limits: LimitsPolicy::default(),
            express_text: Mutex::new(express_text.to_owned()),
            reflect_memorize_texts: Mutex::new(Vec::new()),
            reflect_followups: Mutex::new(Vec::new()),
            summarize_text: Mutex::new("summary".into()),
            summarize_fact_texts: Mutex::new(Vec::new()),
            captured_review_drafts: Mutex::new(Vec::new()),
            deliberate_calls: AtomicUsize::new(0),
            express_calls: AtomicUsize::new(0),
            review_calls: AtomicUsize::new(0),
            reflect_calls: AtomicUsize::new(0),
            summarize_calls: AtomicUsize::new(0),
        }
    }

    fn total_calls(&self) -> usize {
        self.deliberate_calls.load(Ordering::SeqCst)
            + self.express_calls.load(Ordering::SeqCst)
            + self.review_calls.load(Ordering::SeqCst)
            + self.reflect_calls.load(Ordering::SeqCst)
            + self.summarize_calls.load(Ordering::SeqCst)
    }
}

impl RoleGateway for M3RoleGateway {
    fn limits(&self) -> &LimitsPolicy {
        &self.limits
    }

    fn policy(&self, _role: Role) -> &EndpointPolicy {
        &self.policy
    }

    fn deliberate_system_prompt(&self, input: &DeliberateInput) -> Option<String> {
        Some(render_deliberate_system_prompt(input))
    }

    fn express_system_prompt(&self, input: &ExpressInput) -> Option<String> {
        Some(render_express_system_prompt(input))
    }

    fn deliberate(
        &self,
        _ctx: &CallContext,
        _input: &DeliberateInput,
    ) -> Result<RoleResult<Proposal>, ModelError> {
        self.deliberate_calls.fetch_add(1, Ordering::SeqCst);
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
        _ctx: &CallContext,
        _input: &ExpressInput,
    ) -> Result<RoleResult<ExpressDraft>, ModelError> {
        self.express_calls.fetch_add(1, Ordering::SeqCst);
        let text = self.express_text.lock().unwrap().clone();
        Ok(RoleResult {
            value: ExpressDraft { text },
            meta: CallMeta::default(),
        })
    }

    fn review(
        &self,
        _ctx: &CallContext,
        input: &ReviewInput,
    ) -> Result<RoleResult<ReviewDecision>, ModelError> {
        self.review_calls.fetch_add(1, Ordering::SeqCst);
        self.captured_review_drafts
            .lock()
            .unwrap()
            .push(input.draft.clone());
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
        _ctx: &CallContext,
        input: &ReflectInput,
    ) -> Result<RoleResult<ReflectOutput>, ModelError> {
        self.reflect_calls.fetch_add(1, Ordering::SeqCst);
        let eid = input
            .evidence
            .first()
            .map(|e| e.id.clone())
            .unwrap_or_default();
        let mem_texts = self.reflect_memorize_texts.lock().unwrap().clone();
        let memorize: Vec<MemorizeProposal> = if eid.is_empty() {
            Vec::new()
        } else {
            mem_texts
                .into_iter()
                .map(|text| MemorizeProposal {
                    text,
                    atom_type: AtomType::Episodic,
                    importance_bp: 7000,
                    valid_until_ms: None,
                    disclosure_level: None,
                    profile_category: None,
                    subject_speaker: None,
                    evidence_ids: vec![eid.clone()],
                })
                .collect()
        };
        let mut followups = self.reflect_followups.lock().unwrap().clone();
        if !eid.is_empty() {
            for f in &mut followups {
                if f.evidence_ids.is_empty() {
                    f.evidence_ids.push(eid.clone());
                }
            }
        }
        Ok(RoleResult {
            value: ReflectOutput {
                memorize,
                followups,
                ..ReflectOutput::default()
            },
            meta: CallMeta::default(),
        })
    }

    fn summarize(
        &self,
        _ctx: &CallContext,
        input: &SummarizeInput,
    ) -> Result<RoleResult<SummarizeOutput>, ModelError> {
        self.summarize_calls.fetch_add(1, Ordering::SeqCst);
        let ev_ids: Vec<String> = input.sources.iter().map(|s| s.id.clone()).collect();
        let fact_texts = self.summarize_fact_texts.lock().unwrap().clone();
        let key_facts: Vec<ExtractedAtom> = fact_texts
            .into_iter()
            .map(|text| ExtractedAtom {
                text,
                atom_type: AtomType::Episodic,
                importance_bp: 7000,
                valid_until_ms: None,
                entities: Vec::new(),
                disclosure_level: None,
                profile_category: None,
            })
            .collect();
        Ok(RoleResult {
            value: SummarizeOutput {
                text: self.summarize_text.lock().unwrap().clone(),
                evidence_ids: ev_ids,
                key_facts,
                topics: vec!["插件与复查".into()],
            },
            meta: CallMeta::default(),
        })
    }
}

fn write_mock_providers_toml(path: &Path, llm_addr: SocketAddr) {
    let mut s = String::from(
        "format = 2\n\n[limits]\nturn_timeout_ms = 30000\nmax_calls_per_turn = 10\nmax_calls_per_run = 100\n",
    );
    for role in ["deliberate", "express", "review", "reflect", "summarize"] {
        s.push_str(&format!(
            "\n[providers.{role}]\nendpoint = \"http://{llm_addr}/v1/chat/completions\"\nmodel = \"gpt-4o-mini\"\napi_key = \"sk-m3-test-{role}-0123456789\"\ntimeout_ms = 5000\nmax_output_tokens = 256\nallow_private = true\nmax_context_tokens = 0\n"
        ));
    }
    std::fs::write(path, s).unwrap();
}

fn start_mock_llm_server() -> (SocketAddr, Arc<AtomicBool>, thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let addr = listener.local_addr().unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let flag = stop.clone();
    let handle = thread::spawn(move || {
        while !flag.load(Ordering::Relaxed) {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                    let mut buf = vec![0u8; 32 * 1024];
                    let n = stream.read(&mut buf).unwrap_or(0);
                    let req_str = String::from_utf8_lossy(&buf[..n]);
                    let content = if req_str.contains("role-templates-p7-v1:review") {
                        r#"{"allow":true}"#
                    } else {
                        r#"{"text":"窗外风很轻，整理完桌面准备泡杯茶。"}"#
                    };
                    let body = json!({
                        "id": "chatcmpl-m3-mock",
                        "object": "chat.completion",
                        "created": 1_795_620_000,
                        "model": "gpt-4o-mini",
                        "choices": [{
                            "index": 0,
                            "message": { "role": "assistant", "content": content },
                            "finish_reason": "stop"
                        }],
                        "usage": { "prompt_tokens": 12, "completion_tokens": 16, "total_tokens": 28 }
                    })
                    .to_string();
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = stream.write_all(resp.as_bytes());
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(8));
                }
                Err(_) => break,
            }
        }
    });
    (addr, stop, handle)
}

fn query_sqlite_scalar(db_path: &Path, sql: &str) -> String {
    let out = Command::new("python3")
        .arg("-c")
        .arg("import sqlite3, sys; c=sqlite3.connect(sys.argv[1]); print(c.execute(sys.argv[2]).fetchone()[0])")
        .arg(db_path)
        .arg(sql)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "sqlite query failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

// ================================================================================================
// M3-AC1: Local-Midnight Daily Quota/Counter Reset in UTC 16:00–23:59 (Local 00:00–07:59+08:00)
// ================================================================================================

#[test]
fn m3_ac1_local_midnight_reset_in_utc_16_to_23_window() {
    let dir = temp_dir("ac1");

    // --- Path 1: `plugin-draw` (`DrawPlugin::check_quota_and_cooldown`) ---
    let draw_data_dir = dir.join("draw-data");
    let draw_plugin = DrawPlugin::new(draw_data_dir.clone());
    draw_plugin
        .init(&json!({
            "data_dir": draw_data_dir.to_string_lossy(),
            "daily_limit": 1,
            "cooldown_ms": 0,
            "default_use_subllm": false,
            "default_use_reference": false
        }))
        .unwrap();
    let draw_host = MockDrawPluginHost::new();
    let mk_draw_req = |now_ms: i64| PluginToolCallRequest {
        tool_name: "draw_image".into(),
        arguments: json!({ "scene": "书桌台灯下的素描本" }),
        conversation: "onebot:m3ac1:90001:private:10001".into(),
        audience_kind: "private".into(),
        actor: "onebot:m3ac1:90001:user:10001".into(),
        person_id: "person:onebot:m3ac1:90001:user:10001".into(),
        is_owner: true,
        now_ms,
        tz_offset_ms: TZ_UTC8_MS,
        timeout_ms: 10_000,
    };

    // 1a. Exhaust quota at 2026-11-25 23:30+08:00 (2026-11-25T15:30Z).
    let d1 = draw_plugin
        .call_tool(&draw_host, &mk_draw_req(T_2026_11_25_2330_CST))
        .unwrap();
    assert!(!d1.is_error, "first draw at 23:30+08:00 should succeed");
    let d2_err = draw_plugin
        .call_tool(&draw_host, &mk_draw_req(T_2026_11_25_2345_CST))
        .unwrap_err();
    assert!(
        matches!(d2_err, PluginError::Forbidden(ref msg) if msg.contains("daily draw limit reached")),
        "second draw same local day at 23:45+08:00 must hit daily quota: {d2_err:?}"
    );

    // 1b. Next local day at 2026-11-26 00:10+08:00 (2026-11-25T16:10Z — UTC 16:00-23:59 window!).
    //     Local midnight reset MUST clear yesterday's count so this draw succeeds.
    let d3 = draw_plugin
        .call_tool(&draw_host, &mk_draw_req(T_2026_11_26_0010_CST))
        .unwrap();
    assert!(
        !d3.is_error,
        "draw at 00:10+08:00 (UTC 16:10) must succeed after local-midnight reset"
    );

    // 1c. Same local day at 2026-11-26 00:30+08:00 (2026-11-25T16:30Z):
    //     the 00:10+08:00 draw MUST still count toward today -> daily quota exhausted!
    let d4_err = draw_plugin
        .call_tool(&draw_host, &mk_draw_req(T_2026_11_26_0030_CST))
        .unwrap_err();
    assert!(
        matches!(d4_err, PluginError::Forbidden(ref msg) if msg.contains("daily draw limit reached")),
        "draw at 00:30+08:00 must count the 00:10+08:00 draw on same local day: {d4_err:?}"
    );
    assert_eq!(draw_host.image_calls.load(Ordering::SeqCst), 2);
    draw_plugin.shutdown().unwrap();

    // --- Paths 2, 3, 4: `run_qzone_draft_or_publish`, `/说说 状态`, `AdminPort::get_qzone_overview` ---
    let rt_dir = dir.join("runtime");
    let route = Route {
        instance: "m3ac1".into(),
        self_id: "90001".into(),
    };
    let owner_uid = "10001";
    let qz_cfg = SocialFeedConfig {
        enabled: true,
        dry_run: false,
        auto_publish_enabled: true,
        daily_publish_limit: 1,
        min_publish_interval_ms: 1_800_000,
        ..SocialFeedConfig::default()
    };
    let opts = make_serve_opts(
        route.clone(),
        vec![owner_uid.into()],
        vec![owner_uid.into()],
        Vec::new(),
        Some(write_persona_file(&dir)),
        ChatBatchingConfig::default(),
        WorldLifeConfig::default(),
        ProactiveCompanionConfig::default(),
        qz_cfg,
        OutboundMediaConfig::default(),
        None,
    );
    let runtime = Runtime::open_serve_v19(
        &rt_dir,
        None,
        Some(opts),
        MemoryInfraConfig::default(),
        None,
        None,
    )
    .unwrap();
    let store = runtime.store();
    assert_eq!(store.world_tz_offset_ms(), TZ_UTC8_MS);

    let mock_ctrl = Arc::new(MockChannelControl::default());
    runtime.attach_channel_control(mock_ctrl.clone());
    let ctrl_slot: Arc<Mutex<Option<Arc<dyn ChannelControl>>>> =
        Arc::new(Mutex::new(Some(mock_ctrl.clone())));
    let gw = M3RoleGateway::new("今晚的夜风挺舒服，早点休息。");

    let mk_status_view = || -> TurnView {
        TurnView {
            turn: "t-m3ac1".into(),
            input: "i-m3ac1".into(),
            audience: route.conversation_id(&Peer::Private(owner_uid.into())).0,
            kind: "private".into(),
            attempt: 1,
            revision: 1,
            valid_until: None,
            term: 1,
            members: vec![route.actor_id(owner_uid).0],
            audience_version: 1,
            bound_person: None,
            presented: vec!["/说说 状态".into()],
            presented_messages: Vec::new(),
            presented_evidence: Vec::new(),
            public_facts: Vec::new(),
            candidate_facts: Vec::new(),
            private_context: Vec::new(),
            replies: 0,
            protected_sources: Vec::new(),
            sources: Vec::new(),
            recall_rooms: Vec::new(),
            history_rounds: Vec::new(),
            relation_persons: Vec::new(),
            relation_recent_context: Vec::new(),
            existing_relations: Vec::new(),
            tone: "warm".into(),
            summary_plan: None,
            search_plan: None,
            recall_prefilter: None,
            proactive_reason_key: None,
            trigger_kind: "inbound".into(),
            group_thread_context: Vec::new(),
            persona: None,
            speakers: Vec::new(),
            adversarial_flags: Vec::new(),
            persona_guard_snippets: Vec::new(),
            agentic_recall_max_steps: 0,
            agentic_memorize_enabled: false,
            cross_chat_context: Vec::new(),
            working_memory: Vec::new(),
            search_enabled: false,
            primary_actor: route.actor_id(owner_uid).0,
            primary_person: format!("person:{}", route.actor_id(owner_uid).0),
            direct_addressed_actors: Vec::new(),
            private_memory_guard_texts: Vec::new(),
            pending_media: Vec::new(),
            closing_candidate: false,
            tz_offset_ms: TZ_UTC8_MS,
            current_group_name: None,
            shared_groups: Vec::new(),
        }
    };

    // 2a. Exhaust QZone daily budget at 2026-11-25 23:00+08:00 (so +35m later at 23:35+08:00
    //     passes the 30-min min_publish_interval_ms and hits daily_budget_reached, and
    //     next-day 00:10+08:00 is 70m later!).
    runtime.advance_clock(T_2026_11_25_2300_CST).unwrap();
    let pub_yest = run_social_feed_draft_or_publish(
        store,
        &ctrl_slot,
        &gw,
        "晚间随记",
        "auto",
        false,
        T_2026_11_25_2300_CST,
    )
    .unwrap();
    assert_eq!(pub_yest["status"], "published");

    // 2b. Verify exhaustion at 2026-11-25 23:35+08:00 across all 3 social feed paths.
    let t_yest_2335 = T_2026_11_25_2330_CST + 5 * 60_000;
    runtime.advance_clock(t_yest_2335).unwrap();
    let pub_exhausted = run_social_feed_draft_or_publish(
        store,
        &ctrl_slot,
        &gw,
        "再发一条",
        "auto",
        false,
        t_yest_2335,
    )
    .unwrap();
    assert_eq!(pub_exhausted["status"], "budget_exhausted");

    let cmd_yest =
        try_handle_channel_native_command(store, &ctrl_slot, &gw, &mk_status_view(), t_yest_2335)
            .unwrap();
    assert!(
        cmd_yest
            .reply()
            .is_some_and(|r| r.contains("今日已发 1/1 条")),
        "expected 1/1 on 2026-11-25 23:35+08:00, got: {:?}",
        cmd_yest.reply()
    );

    let ov_yest = AdminPort::get_social_feed_overview(&runtime).unwrap();
    assert_eq!(ov_yest["today_published"], 1);

    // 2c. Advance business clock to 2026-11-26 00:30+08:00 (2026-11-25T16:30Z — inside UTC 16:00-23:59!).
    //     All 3 social feed paths MUST report today == 0 after local midnight reset!
    runtime.advance_clock(T_2026_11_26_0030_CST).unwrap();
    let ov_new_day = AdminPort::get_social_feed_overview(&runtime).unwrap();
    assert_eq!(
        ov_new_day["today_published"], 0,
        "get_social_feed_overview must reset to 0 at 00:30+08:00 (16:30Z)"
    );

    let cmd_new_day = try_handle_channel_native_command(
        store,
        &ctrl_slot,
        &gw,
        &mk_status_view(),
        T_2026_11_26_0030_CST,
    )
    .unwrap();
    assert!(
        cmd_new_day
            .reply()
            .is_some_and(|r| r.contains("今日已发 0/1 条")),
        "/说说 状态 must reset to 0/1 at 00:30+08:00 (16:30Z), got: {:?}",
        cmd_new_day.reply()
    );

    // 2d. Publish at 2026-11-26 00:10+08:00 (16:10Z) -> succeeds (passes daily budget check on new local day).
    let pub_today = run_social_feed_draft_or_publish(
        store,
        &ctrl_slot,
        &gw,
        "零点过后的随记",
        "auto",
        false,
        T_2026_11_26_0010_CST,
    )
    .unwrap();
    assert_eq!(
        pub_today["status"], "published",
        "run_social_feed_draft_or_publish must pass budget check at 00:10+08:00 (16:10Z)"
    );

    // 2e. Re-check at 2026-11-26 00:30+08:00 (and +35m at 00:45+08:00 for budget check past 30m cooldown):
    //     the 00:10+08:00 post MUST count as today == 1 across all 3 paths!
    let ov_after_post = AdminPort::get_social_feed_overview(&runtime).unwrap();
    assert_eq!(ov_after_post["today_published"], 1);

    let cmd_after_post = try_handle_channel_native_command(
        store,
        &ctrl_slot,
        &gw,
        &mk_status_view(),
        T_2026_11_26_0030_CST,
    )
    .unwrap();
    assert!(
        cmd_after_post
            .reply()
            .is_some_and(|r| r.contains("今日已发 1/1 条")),
        "/说说 状态 must count 00:10+08:00 post at 00:30+08:00: {:?}",
        cmd_after_post.reply()
    );

    let pub_today_second = run_social_feed_draft_or_publish(
        store,
        &ctrl_slot,
        &gw,
        "今日第二条应超额",
        "auto",
        false,
        T_2026_11_26_0010_CST + 35 * 60_000,
    )
    .unwrap();
    assert_eq!(pub_today_second["status"], "budget_exhausted");
    assert_eq!(mock_ctrl.published.lock().unwrap().len(), 2);

    drop(runtime);
    let _ = std::fs::remove_dir_all(&dir);
}

// ================================================================================================
// M3-AC2: Cross-Midnight `cross_chat_context`, Non-UTC+8 Preview + `CalendarKind` L4 Prefix,
//         and End-to-End `Reflect` / `Summarize` Deterministic Relative-Time Anchoring
// ================================================================================================

#[test]
fn m3_ac2_cross_chat_midnight_calendar_kind_and_relative_time_anchoring() {
    let dir = temp_dir("ac2");
    let store = Store::open(&dir).unwrap();
    let route = Route {
        instance: "m3ac2".into(),
        self_id: "90002".into(),
    };
    let origin = Origin {
        route: route.clone(),
        generation: 1,
    };
    let user_uid = "10001";
    let group_id = "20001";

    let profile = parse_persona_origin_toml(synthetic_persona_toml()).unwrap();
    store
        .sync_persona_from_files(&profile, "m3-ac2-persona", &[], T_2026_11_25_2300_CST)
        .unwrap();
    store
        .configure_onebot_route_with_access(
            route.clone(),
            &[user_uid.into()],
            true,
            &[user_uid.into()],
            &[group_id.into()],
            false,
            0,
            ChatBatchingConfig {
                private_debounce_ms: 0,
                group_batch_window_ms: 0,
                ..ChatBatchingConfig::default()
            },
        )
        .unwrap();
    store
        .sync_global_social_from_config(
            &GlobalSocialConfig {
                group_to_private_enabled: true,
                max_group_to_private_items: 6,
                group_to_private_window_ms: 6 * HOUR_MS,
                ..GlobalSocialConfig::default()
            },
            T_2026_11_25_2300_CST,
        )
        .unwrap();
    store
        .on_connection_ready(&origin, T_2026_11_25_2300_CST)
        .unwrap();
    store
        .sync_group_members(
            &origin,
            group_id,
            &[user_uid.into(), route.self_id.clone()],
            T_2026_11_25_2300_CST,
        )
        .unwrap();
    // Ensure world timezone is UTC+8 for cross-midnight test.
    load_example_world_packs_with_tz(&store, "Asia/Shanghai", TZ_UTC8_MS, T_2026_11_25_2300_CST);
    store
        .sync_world_life_from_config(
            &WorldLifeConfig {
                enabled: false,
                ..WorldLifeConfig::default()
            },
            T_2026_11_25_2300_CST,
        )
        .unwrap();

    // --- Part A: Cross-midnight private+group `cross_chat_context` (23:00 -> next day 01:00, 2h gap) ---
    store
        .receive_platform(
            &origin,
            PlatformMessage {
                peer: Peer::Group(group_id.into()),
                sender: user_uid.into(),
                sender_nick: Some("Owner".into()),
                sender_card: None,
                sender_role: None,
                message_id: "ac2-grp-2300".into(),
                occurred_ms: T_2026_11_25_2300_CST,
                segments: vec![Segment::Text("群里刚聊完新插件部署流程".into())],
            },
            T_2026_11_25_2300_CST,
        )
        .unwrap();
    let grp_view = store
        .begin_attempt(T_2026_11_25_2300_CST + 1_000)
        .unwrap()
        .expect("group turn must open");
    let gw = M3RoleGateway::new("收到，部署挺顺利的。");
    run_turn(&store, &gw, &grp_view, || Ok(T_2026_11_25_2300_CST + 2_000)).unwrap();

    // Send private message 2 hours later at 2026-11-26 01:00+08:00 (cross-midnight!).
    store
        .receive_platform(
            &origin,
            PlatformMessage {
                peer: Peer::Private(user_uid.into()),
                sender: user_uid.into(),
                sender_nick: Some("Owner".into()),
                sender_card: None,
                sender_role: None,
                message_id: "ac2-dm-0100".into(),
                occurred_ms: T_2026_11_26_0100_CST,
                segments: vec![Segment::Text("刚才群里聊的部署你觉得稳吗".into())],
            },
            T_2026_11_26_0100_CST,
        )
        .unwrap();
    let dm_view = store
        .begin_attempt(T_2026_11_26_0100_CST + 1_000)
        .unwrap()
        .expect("private turn must open");
    assert!(
        !dm_view.cross_chat_context.is_empty(),
        "expected cross_chat_context from group {group_id}"
    );
    let grp_snippet = dm_view
        .cross_chat_context
        .iter()
        .find(|s| s.text.contains("群里刚聊完新插件部署流程"))
        .expect("expected 23:00 group message in cross_chat_context");
    assert_eq!(
        grp_snippet.age_hint.as_deref(),
        Some("昨天 23:00"),
        "cross-midnight 2h gap must display '昨天 23:00', NOT '2小时前'"
    );
    assert_ne!(grp_snippet.age_hint.as_deref(), Some("2小时前"));
    // Commit private turn cleanly before moving on.
    run_turn(&store, &gw, &dm_view, || Ok(T_2026_11_26_0100_CST + 2_000)).unwrap();

    // --- Part B: `admin_preview_persona` non-UTC+8 (`UTC+0` vs `UTC+9`) + `CalendarKind` L4 ---
    // UTC+0 at 2026-11-26T00:30:00Z -> local hour 00:00
    load_example_world_packs_with_tz(&store, "UTC", TZ_UTC0_MS, T_2026_11_26_0030_UTC);
    assert_eq!(store.world_tz_offset_ms(), TZ_UTC0_MS);
    let pv_utc0 = store
        .admin_preview_persona(
            &json!({ "audience_kind": "private" }),
            T_2026_11_26_0030_UTC,
        )
        .unwrap();
    let label_utc0 = pv_utc0["local_time_label"].as_str().unwrap();
    assert!(
        label_utc0.contains("00:00"),
        "UTC+0 preview at 00:30Z must resolve to hour 00:00, got: {label_utc0}"
    );
    assert_eq!(pv_utc0["calendar_kind_label"], "工作日");

    // UTC+9 at same UTC instant 2026-11-26T00:30:00Z -> local hour 09:00
    load_example_world_packs_with_tz(&store, "Asia/Tokyo", TZ_UTC9_MS, T_2026_11_26_0030_UTC);
    assert_eq!(store.world_tz_offset_ms(), TZ_UTC9_MS);
    let pv_utc9 = store
        .admin_preview_persona(
            &json!({ "audience_kind": "private" }),
            T_2026_11_26_0030_UTC,
        )
        .unwrap();
    let label_utc9 = pv_utc9["local_time_label"].as_str().unwrap();
    assert!(
        label_utc9.contains("09:00"),
        "UTC+9 preview at 00:30Z must resolve to hour 09:00, got: {label_utc9}"
    );
    assert_eq!(pv_utc9["calendar_kind_label"], "工作日");

    // Restore UTC+8 and verify `[工作日]` / `[周末]` / `[节假日]` in L4 while L1-L3 stays byte-identical.
    load_example_world_packs_with_tz(&store, "Asia/Shanghai", TZ_UTC8_MS, T_2026_11_26_1030_CST);
    let pv_work_val = store
        .admin_preview_persona(
            &json!({ "audience_kind": "private" }),
            T_2026_11_26_1030_CST,
        )
        .unwrap();
    let pv_weekend_val = store
        .admin_preview_persona(
            &json!({ "audience_kind": "private" }),
            T_2026_11_28_1030_CST,
        )
        .unwrap();

    // Mark 2026-11-26 as a configured holiday in world_life external_anchor.holiday_dates.
    let mut holiday_wl = WorldLifeConfig {
        enabled: false,
        ..WorldLifeConfig::default()
    };
    holiday_wl.external_anchor.holiday_dates = vec!["2026-11-26".into()];
    store
        .sync_world_life_from_config(&holiday_wl, T_2026_11_26_1030_CST)
        .unwrap();
    let pv_holiday_val = store
        .admin_preview_persona(
            &json!({ "audience_kind": "private" }),
            T_2026_11_26_1030_CST,
        )
        .unwrap();

    assert_eq!(pv_work_val["calendar_kind_label"], "工作日");
    assert_eq!(pv_weekend_val["calendar_kind_label"], "周末");
    assert_eq!(pv_holiday_val["calendar_kind_label"], "节假日");

    let p_work: PersonaContext = serde_json::from_value(pv_work_val).unwrap();
    let p_weekend: PersonaContext = serde_json::from_value(pv_weekend_val).unwrap();
    let p_holiday: PersonaContext = serde_json::from_value(pv_holiday_val).unwrap();

    let mk_express = |p: PersonaContext| ExpressInput {
        act: "answer".into(),
        intent_kind: "answer".into(),
        presented: vec!["今天安排".into()],
        presented_messages: Vec::new(),
        group_thread_context: Vec::new(),
        target_speaker_id: None,
        stance_hint: StanceHint::Normal,
        retry_guidance: None,
        facts: Vec::new(),
        audience_kind: "private".into(),
        current_group_name: None,
        shared_groups: Vec::new(),
        tone: "warm".into(),
        current_local_time: None,
        persona: Some(p),
        speakers: Vec::new(),
        adversarial_flags: Vec::new(),
        cross_chat_context: Vec::new(),
        working_memory: Vec::new(),
        history: Vec::new(),
    };

    let s_work = render_express_system_prompt(&mk_express(p_work));
    let s_weekend = render_express_system_prompt(&mk_express(p_weekend));
    let s_holiday = render_express_system_prompt(&mk_express(p_holiday));

    assert!(s_work.contains("[工作日]"), "L4 missing [工作日]: {s_work}");
    assert!(
        s_weekend.contains("[周末]"),
        "L4 missing [周末]: {s_weekend}"
    );
    assert!(
        s_holiday.contains("[节假日]"),
        "L4 missing [节假日]: {s_holiday}"
    );

    let split_work = s_work.find("\n\n## Current Situation").unwrap();
    let split_weekend = s_weekend.find("\n\n## Current Situation").unwrap();
    let split_holiday = s_holiday.find("\n\n## Current Situation").unwrap();
    assert_eq!(
        &s_work[..split_work],
        &s_weekend[..split_weekend],
        "L1-L3 static prefix must remain byte-identical between workday and weekend"
    );
    assert_eq!(
        &s_work[..split_work],
        &s_holiday[..split_holiday],
        "L1-L3 static prefix must remain byte-identical between workday and holiday"
    );

    // --- Part C: End-to-end `Role::Reflect` & `Role::Summarize` relative-time anchoring & idempotence ---
    let anchor_gw = M3RoleGateway::new("好，记下了。");
    *anchor_gw.reflect_memorize_texts.lock().unwrap() = vec!["昨晚修好了插件，明天复查".into()];
    *anchor_gw.summarize_text.lock().unwrap() = "昨晚修好了插件，明天复查".into();
    *anchor_gw.summarize_fact_texts.lock().unwrap() =
        vec!["昨晚修好了插件".into(), "明天复查".into()];

    store
        .receive_platform(
            &origin,
            PlatformMessage {
                peer: Peer::Private(user_uid.into()),
                sender: user_uid.into(),
                sender_nick: Some("Owner".into()),
                sender_card: None,
                sender_role: None,
                message_id: "ac2-rel-1".into(),
                occurred_ms: T_2026_11_26_1030_CST,
                segments: vec![Segment::Text("昨晚把插件修好了，明天要去复查".into())],
            },
            T_2026_11_26_1030_CST,
        )
        .unwrap();
    let rel_view = store
        .begin_attempt(T_2026_11_26_1030_CST + 1_000)
        .unwrap()
        .expect("reflect turn must open");
    run_turn(&store, &anchor_gw, &rel_view, || {
        Ok(T_2026_11_26_1030_CST + 2_000)
    })
    .unwrap();
    assert_eq!(anchor_gw.reflect_calls.load(Ordering::SeqCst), 1);

    let sources_after_reflect = store
        .admin_memory_sources(&AdminMemoryQuery {
            limit: Some(50),
            ..AdminMemoryQuery::default()
        })
        .unwrap();
    let items_after_reflect = sources_after_reflect["sources"].as_array().unwrap();
    let reflect_atom_text = items_after_reflect
        .iter()
        .find_map(|item| {
            let txt = item["text"].as_str()?;
            if txt.contains("修好了插件") && txt.contains("复查") {
                Some(txt.to_owned())
            } else {
                None
            }
        })
        .expect("Reflect memorize atom must be persisted");
    assert_eq!(
        reflect_atom_text, "昨晚(2026-11-25)修好了插件，明天(2026-11-27)复查",
        "Reflect output must deterministically anchor relative time tokens"
    );
    // Idempotence check on Reflect output.
    let idem_reflect =
        anchor_unanchored_relative_time(&reflect_atom_text, T_2026_11_26_1030_CST, TZ_UTC8_MS);
    assert_eq!(idem_reflect.rewrites, 0);
    assert_eq!(idem_reflect.text, reflect_atom_text);

    // Collect two private message IDs for `/记忆 摘要 <id1> <id2>` to trigger Role::Summarize end-to-end.
    let private_conv = route.conversation_id(&Peer::Private(user_uid.into())).0;
    let msg_ids: Vec<String> = items_after_reflect
        .iter()
        .filter(|item| {
            item["kind"].as_str() == Some("message")
                && item["room"].as_str() == Some(private_conv.as_str())
        })
        .filter_map(|item| item["id"].as_str().map(str::to_owned))
        .collect();
    assert!(
        msg_ids.len() >= 2,
        "expected >=2 private message sources to summarize, got: {msg_ids:?}"
    );
    let sum_cmd = format!("/记忆 摘要 {} {}", msg_ids[0], msg_ids[1]);
    store
        .receive_platform(
            &origin,
            PlatformMessage {
                peer: Peer::Private(user_uid.into()),
                sender: user_uid.into(),
                sender_nick: Some("Owner".into()),
                sender_card: None,
                sender_role: None,
                message_id: "ac2-sum-cmd".into(),
                occurred_ms: T_2026_11_26_1030_CST + 5_000,
                segments: vec![Segment::Text(sum_cmd)],
            },
            T_2026_11_26_1030_CST + 5_000,
        )
        .unwrap();
    let sum_view = store
        .begin_attempt(T_2026_11_26_1030_CST + 6_000)
        .unwrap()
        .expect("summarize turn must open");
    assert!(
        sum_view.summary_plan.is_some(),
        "expected summary_plan for /记忆 摘要"
    );
    let sum_commit = run_turn(&store, &anchor_gw, &sum_view, || {
        Ok(T_2026_11_26_1030_CST + 7_000)
    })
    .unwrap();
    assert_eq!(anchor_gw.summarize_calls.load(Ordering::SeqCst), 1);

    let sum_body = store
        .read_event_body(sum_commit.message.as_deref().unwrap())
        .unwrap();
    assert!(
        sum_body.contains("昨晚(2026-11-25)修好了插件，明天(2026-11-27)复查"),
        "Summarize output reply must carry anchored relative time: {sum_body}"
    );
    let summaries_val = store
        .admin_memory_summaries(Some(&private_conv), 10)
        .unwrap();
    let sum_blob = serde_json::to_string(&summaries_val).unwrap();
    assert!(
        sum_blob.contains("昨晚(2026-11-25)修好了插件，明天(2026-11-27)复查"),
        "persisted summary row must be anchored: {sum_blob}"
    );
    let sources_after_sum = store
        .admin_memory_sources(&AdminMemoryQuery {
            limit: Some(50),
            ..AdminMemoryQuery::default()
        })
        .unwrap();
    let all_texts: Vec<String> = sources_after_sum["sources"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|i| i["text"].as_str().map(str::to_owned))
        .collect();
    assert!(
        all_texts.iter().any(|t| t == "昨晚(2026-11-25)修好了插件"),
        "Summarize key_fact '昨晚修好了插件' must be anchored: {all_texts:?}"
    );
    assert!(
        all_texts.iter().any(|t| t == "明天(2026-11-27)复查"),
        "Summarize key_fact '明天复查' must be anchored: {all_texts:?}"
    );

    // Idempotence check on Summarize anchored outputs.
    let idem_sum = anchor_unanchored_relative_time(
        "昨晚(2026-11-25)修好了插件，明天(2026-11-27)复查",
        T_2026_11_26_1030_CST,
        TZ_UTC8_MS,
    );
    assert_eq!(idem_sum.rewrites, 0);

    drop(store);
    let _ = std::fs::remove_dir_all(&dir);
}

// ================================================================================================
// M3-AC3: Pre-LLM Typing Gate, `Reflect` Semantic Follow-Up, and Hunger Urgency + Hard Gates
// ================================================================================================

#[test]
fn m3_ac3_pre_llm_typing_gate_reflect_semantic_followup_and_hunger_urgency() {
    let dir = temp_dir("ac3");
    let store = Store::open(&dir).unwrap();
    let route = Route {
        instance: "m3ac3".into(),
        self_id: "90003".into(),
    };
    let origin = Origin {
        route: route.clone(),
        generation: 1,
    };
    let peer_uid = "10001";
    let peer_person_id = format!("person:{}", route.actor_id(peer_uid).0);

    let profile = parse_persona_origin_toml(synthetic_persona_toml()).unwrap();
    store
        .sync_persona_from_files(&profile, "m3-ac3-persona", &[], T_2026_11_26_1400_CST)
        .unwrap();
    load_example_world_packs_with_tz(&store, "Asia/Shanghai", TZ_UTC8_MS, T_2026_11_26_1400_CST);
    store
        .configure_onebot_route_with_access(
            route.clone(),
            &["10000".into()],
            true,
            &[peer_uid.into()],
            Vec::<String>::new().as_slice(),
            false,
            0,
            ChatBatchingConfig {
                private_debounce_ms: 2_000,
                private_typing_extend_ms: 4_000,
                private_max_wait_ms: 9_000,
                ..ChatBatchingConfig::default()
            },
        )
        .unwrap();
    store
        .on_connection_ready(&origin, T_2026_11_26_1400_CST)
        .unwrap();
    store
        .admin_upsert_social_baseline(
            &SocialBaselineUpsert {
                person_id: peer_person_id.clone(),
                audience: None,
                group_scope: None,
                familiarity: 7200,
                trust: 7500,
                warmth: 7000,
                tension: 0,
            },
            T_2026_11_26_1400_CST,
        )
        .unwrap();
    // Disable WorldLife presence deferral during Part A to isolate typing + debounce gate cleanly.
    store
        .sync_world_life_from_config(
            &WorldLifeConfig {
                enabled: false,
                ..WorldLifeConfig::default()
            },
            T_2026_11_26_1400_CST,
        )
        .unwrap();
    store
        .admin_update_proactive_companion_config(
            &ProactiveCompanionConfig {
                enabled: true,
                mode: "send".into(),
                allowed_private_peers: vec![peer_uid.into()],
                quiet_start_hour: 23,
                quiet_end_hour: 7,
                min_interval_ms: 2 * HOUR_MS,
                daily_budget: 5,
                max_unreplied_streak: 2,
                backoff_base_ms: 6 * HOUR_MS,
                recent_chat_cooldown_ms: 15 * 60_000,
                checkin_idle_threshold_ms: 10 * HOUR_MS,
                ..ProactiveCompanionConfig::default()
            },
            T_2026_11_26_1400_CST,
        )
        .unwrap();

    // --- Part A: Pre-LLM typing gate on BOTH `step_proactive_companion_once` and `begin_attempt` ---
    let t0 = T_2026_11_26_1400_CST;
    store
        .handle_platform_notice(
            &origin,
            PlatformNotice::InputStatus {
                peer: Peer::Private(peer_uid.into()),
                user_id: peer_uid.into(),
                typing: true,
                occurred_ms: t0,
            },
            t0,
        )
        .unwrap();

    // A1. Proactive candidate due while peer is typing -> deferred BEFORE entering LLM (0 gateway calls!).
    let typing_cand = store
        .admin_create_proactive_candidate(
            &ProactiveCandidateCreateReq {
                peer_id: peer_uid.into(),
                trigger_kind: "life_spillover".into(),
                topic: "泡茶随口分享".into(),
                context_fact: "刚泡了一壶热乌龙".into(),
                due_at_ms: t0,
                expires_at_ms: t0 + 2 * HOUR_MS,
                source_ref: None,
            },
            t0,
        )
        .unwrap();
    let typing_cand_id = typing_cand["candidate_id"].as_str().unwrap().to_owned();

    let zero_gw = M3RoleGateway::new("刚泡了一壶热乌龙～");
    let pro_defer = store
        .step_proactive_companion_once(&zero_gw, t0 + 500)
        .unwrap();
    assert_eq!(pro_defer.state.as_deref(), Some("deferred"));
    assert_eq!(pro_defer.reason.as_deref(), Some("peer_typing"));
    assert_eq!(
        zero_gw.total_calls(),
        0,
        "proactive typing gate must defer BEFORE any LLM call"
    );
    // Cancel this candidate cleanly before moving on to private burst test.
    store
        .admin_cancel_proactive_candidate(&typing_cand_id, t0 + 600)
        .unwrap();

    // A2. Private burst while typing=true -> `begin_attempt` defers BEFORE LLM;
    //     when `typing=false` arrives, entire burst merges into 1 LLM turn!
    store
        .receive_platform(
            &origin,
            PlatformMessage {
                peer: Peer::Private(peer_uid.into()),
                sender: peer_uid.into(),
                sender_nick: Some("Friend".into()),
                sender_card: None,
                sender_role: None,
                message_id: "ac3-burst-1".into(),
                occurred_ms: t0 + 1_000,
                segments: vec![Segment::Text("我刚到家".into())],
            },
            t0 + 1_000,
        )
        .unwrap();
    store
        .receive_platform(
            &origin,
            PlatformMessage {
                peer: Peer::Private(peer_uid.into()),
                sender: peer_uid.into(),
                sender_nick: Some("Friend".into()),
                sender_card: None,
                sender_role: None,
                message_id: "ac3-burst-2".into(),
                occurred_ms: t0 + 2_000,
                segments: vec![Segment::Text("顺便给你带了点心".into())],
            },
            t0 + 2_000,
        )
        .unwrap();
    // Refresh typing=true at t0 + 2_500 -> active through t0 + 6_500.
    store
        .handle_platform_notice(
            &origin,
            PlatformNotice::InputStatus {
                peer: Peer::Private(peer_uid.into()),
                user_id: peer_uid.into(),
                typing: true,
                occurred_ms: t0 + 2_500,
            },
            t0 + 2_500,
        )
        .unwrap();
    // At t0 + 4_500 (> debounce after msg2, < hard cap t0 + 10_000) while typing=true -> MUST defer!
    assert!(
        store.begin_attempt(t0 + 4_500).unwrap().is_none(),
        "begin_attempt must defer while typing=true and below private_max_wait_ms"
    );
    assert_eq!(zero_gw.total_calls(), 0);

    // Peer finishes typing (`typing = false`) -> entire burst merges into 1 LLM turn!
    store
        .handle_platform_notice(
            &origin,
            PlatformNotice::InputStatus {
                peer: Peer::Private(peer_uid.into()),
                user_id: peer_uid.into(),
                typing: false,
                occurred_ms: t0 + 4_800,
            },
            t0 + 4_800,
        )
        .unwrap();
    let merged_view = store
        .begin_attempt(t0 + 6_600)
        .unwrap()
        .expect("merged turn must open after typing stops");
    assert_eq!(
        merged_view.presented,
        vec!["我刚到家", "顺便给你带了点心"],
        "burst must merge into a single turn"
    );
    let burst_gw = M3RoleGateway::new("辛苦啦，先歇会儿。");
    run_turn(&store, &burst_gw, &merged_view, || Ok(t0 + 6_700)).unwrap();
    assert_eq!(burst_gw.deliberate_calls.load(Ordering::SeqCst), 1);
    assert_eq!(burst_gw.express_calls.load(Ordering::SeqCst), 1);

    // A3. Hard cap (`private_max_wait_ms = 9_000`) release even if `typing = true` never stops!
    let t_cap_start = t0 + 20_000;
    store
        .handle_platform_notice(
            &origin,
            PlatformNotice::InputStatus {
                peer: Peer::Private(peer_uid.into()),
                user_id: peer_uid.into(),
                typing: true,
                occurred_ms: t_cap_start,
            },
            t_cap_start,
        )
        .unwrap();
    store
        .receive_platform(
            &origin,
            PlatformMessage {
                peer: Peer::Private(peer_uid.into()),
                sender: peer_uid.into(),
                sender_nick: Some("Friend".into()),
                sender_card: None,
                sender_role: None,
                message_id: "ac3-cap-1".into(),
                occurred_ms: t_cap_start,
                segments: vec![Segment::Text("还有一件事想说".into())],
            },
            t_cap_start,
        )
        .unwrap();
    store
        .handle_platform_notice(
            &origin,
            PlatformNotice::InputStatus {
                peer: Peer::Private(peer_uid.into()),
                user_id: peer_uid.into(),
                typing: true,
                occurred_ms: t_cap_start + 6_000,
            },
            t_cap_start + 6_000,
        )
        .unwrap();
    assert!(
        store.begin_attempt(t_cap_start + 7_000).unwrap().is_none(),
        "still below private_max_wait_ms hard cap"
    );
    let cap_view = store
        .begin_attempt(t_cap_start + 9_100)
        .unwrap()
        .expect("hard cap private_max_wait_ms must release turn even if typing=true");
    assert_eq!(cap_view.presented, vec!["还有一件事想说"]);
    run_turn(&store, &burst_gw, &cap_view, || Ok(t_cap_start + 9_200)).unwrap();
    // Clear typing state for Part B.
    store
        .handle_platform_notice(
            &origin,
            PlatformNotice::InputStatus {
                peer: Peer::Private(peer_uid.into()),
                user_id: peer_uid.into(),
                typing: false,
                occurred_ms: t_cap_start + 9_300,
            },
            t_cap_start + 9_300,
        )
        .unwrap();

    // --- Part B: Non-fixed-keyword private chat appointment extracted by `Role::Reflect` `followups` ---
    let t_rfu = t0 + 60_000;
    store
        .receive_platform(
            &origin,
            PlatformMessage {
                peer: Peer::Private(peer_uid.into()),
                sender: peer_uid.into(),
                sender_nick: Some("Friend".into()),
                sender_card: None,
                sender_role: None,
                message_id: "ac3-rfu-1".into(),
                occurred_ms: t_rfu,
                segments: vec![Segment::Text("我下周三要去医院复查".into())],
            },
            t_rfu,
        )
        .unwrap();
    // Confirm deterministic regex did NOT match "我下周三要去医院复查".
    let ov_before_rfu = store.admin_proactive_companion_overview(t_rfu).unwrap();
    let pending_followups_before = ov_before_rfu["candidates"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|c| c["trigger_kind"] == "follow_up" && c["state"] == "pending")
        .count();
    assert_eq!(
        pending_followups_before, 0,
        "non-fixed-keyword phrase should rely on Reflect semantic extraction"
    );

    let rfu_view = store
        .begin_attempt(t_rfu + 3_000)
        .unwrap()
        .expect("reflect followup turn must open");
    let rfu_gw = M3RoleGateway::new("好呀，到时候记得带好检查单。");
    *rfu_gw.reflect_followups.lock().unwrap() = vec![FollowUpProposal {
        topic: "医院复查".into(),
        context_fact: "对方今天说下周三要去医院复查，可以晚点顺口问问情况".into(),
        due_in_hours: None,
        target_date: Some("2026-12-02".into()),
        target_hour: Some(18),
        evidence_ids: Vec::new(), // populated from input.evidence[0].id in gateway
    }];
    run_turn(&store, &rfu_gw, &rfu_view, || Ok(t_rfu + 3_100)).unwrap();

    let ov_after_rfu = store
        .admin_proactive_companion_overview(t_rfu + 4_000)
        .unwrap();
    let rfu_cand = ov_after_rfu["candidates"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["trigger_kind"] == "follow_up" && c["topic"] == "医院复查")
        .expect("Reflect followup must be persisted into proactive_candidates");
    assert_eq!(rfu_cand["state"], "pending");
    assert!(
        rfu_cand["context_fact"]
            .as_str()
            .unwrap()
            .contains("今天(2026-11-26)"),
        "Reflect followup context_fact should be anchored: {}",
        rfu_cand["context_fact"]
    );
    let rfu_due_ms = rfu_cand["due_at_ms"].as_i64().unwrap();
    let rfu_cand_id = rfu_cand["candidate_id"].as_str().unwrap().to_owned();

    // Evaluate when due (2026-12-02 18:00+08:00) -> candidate is queued by proactive engine!
    let eval_gw = M3RoleGateway::new("复查还顺利吗？");
    let rfu_step = store
        .step_proactive_companion_once(&eval_gw, rfu_due_ms)
        .unwrap();
    assert_eq!(rfu_step.candidate_id.as_deref(), Some(rfu_cand_id.as_str()));
    assert_eq!(rfu_step.state.as_deref(), Some("queued"));

    // --- Part C: High hunger (`hunger_bp = 8500`) vs low hunger (`hunger_bp = 2000`) & hard gates ---
    // Use a fresh Store so proactive peer state & last_chat timestamps are clean at 14:00 -> 22:00 (+8h).
    let dir_c = temp_dir("ac3-hunger");
    let store_c = Store::open(&dir_c).unwrap();
    store_c
        .sync_persona_from_files(&profile, "m3-ac3-persona", &[], T_2026_11_26_1400_CST)
        .unwrap();
    load_example_world_packs_with_tz(&store_c, "Asia/Shanghai", TZ_UTC8_MS, T_2026_11_26_1400_CST);
    store_c
        .sync_world_life_from_config(
            &WorldLifeConfig {
                enabled: true,
                ..WorldLifeConfig::default()
            },
            T_2026_11_26_1400_CST,
        )
        .unwrap();
    store_c
        .configure_onebot_route_with_access(
            route.clone(),
            &["10000".into()],
            true,
            &[peer_uid.into()],
            Vec::<String>::new().as_slice(),
            false,
            0,
            ChatBatchingConfig {
                private_debounce_ms: 0,
                ..ChatBatchingConfig::default()
            },
        )
        .unwrap();
    store_c
        .on_connection_ready(&origin, T_2026_11_26_1400_CST)
        .unwrap();
    store_c
        .admin_upsert_social_baseline(
            &SocialBaselineUpsert {
                person_id: peer_person_id.clone(),
                audience: None,
                group_scope: None,
                familiarity: 7200,
                trust: 7500,
                warmth: 7000,
                tension: 0,
            },
            T_2026_11_26_1400_CST,
        )
        .unwrap();
    store_c
        .admin_update_proactive_companion_config(
            &ProactiveCompanionConfig {
                enabled: true,
                mode: "send".into(),
                allowed_private_peers: vec![peer_uid.into()],
                quiet_start_hour: 23,
                quiet_end_hour: 7,
                min_interval_ms: 2 * HOUR_MS,
                daily_budget: 5,
                max_unreplied_streak: 2,
                backoff_base_ms: 6 * HOUR_MS,
                recent_chat_cooldown_ms: 15 * 60_000,
                checkin_idle_threshold_ms: 10 * HOUR_MS,
                ..ProactiveCompanionConfig::default()
            },
            T_2026_11_26_1400_CST,
        )
        .unwrap();
    // Establish initial private conversation at 14:00+08:00 so `last_inbound_at_ms = 14:00`.
    store_c
        .receive_platform(
            &origin,
            PlatformMessage {
                peer: Peer::Private(peer_uid.into()),
                sender: peer_uid.into(),
                sender_nick: Some("Friend".into()),
                sender_card: None,
                sender_role: None,
                message_id: "ac3-c-init".into(),
                occurred_ms: T_2026_11_26_1400_CST,
                segments: vec![Segment::Text("下午好".into())],
            },
            T_2026_11_26_1400_CST,
        )
        .unwrap();
    let init_view = store_c
        .begin_attempt(T_2026_11_26_1400_CST + 100)
        .unwrap()
        .unwrap();
    run_turn(&store_c, &burst_gw, &init_view, || {
        Ok(T_2026_11_26_1400_CST + 200)
    })
    .unwrap();

    // Scan at 22:00+08:00 (8 hours idle, outside quiet hours 23:00-07:00):
    let t_scan = T_2026_11_26_1400_CST + 8 * HOUR_MS;
    // C1. Low hunger (2000): 8h < 10h base idle threshold -> 0 candidates created!
    let wl_low = make_world_life_state(SleepPhase::Awake, 2000, false, t_scan);
    store_c
        .set_world_life_state_for_test(&wl_low, t_scan)
        .unwrap();
    assert_eq!(
        store_c.scan_proactive_sources(t_scan).unwrap(),
        0,
        "low hunger (2000) at 8h idle must create 0 candidates"
    );

    // C2. High hunger (8500): generates BOTH hunger `life_spillover` AND shortened `idle_checkin`!
    let wl_high = make_world_life_state(SleepPhase::Awake, 8500, false, t_scan);
    store_c
        .set_world_life_state_for_test(&wl_high, t_scan)
        .unwrap();
    assert_eq!(
        store_c.scan_proactive_sources(t_scan).unwrap(),
        2,
        "high hunger (8500) at 8h idle must generate hunger spillover AND shortened idle_checkin"
    );

    // Also add an earlier-due ambient `idle_checkin` so priority MUST still pick `physiology:hunger`!
    store_c
        .admin_create_proactive_candidate(
            &ProactiveCandidateCreateReq {
                peer_id: peer_uid.into(),
                trigger_kind: "idle_checkin".into(),
                topic: "更早到期的闲置破冰".into(),
                context_fact: "很久没聊了".into(),
                due_at_ms: t_scan - 120_000,
                expires_at_ms: t_scan + 4 * HOUR_MS,
                source_ref: None,
            },
            t_scan,
        )
        .unwrap();
    let hunger_gw = M3RoleGateway::new("肚子有点饿了，晚上想吃点热乎的。");
    let step_win = store_c
        .step_proactive_companion_once(&hunger_gw, t_scan)
        .unwrap();
    assert_eq!(step_win.state.as_deref(), Some("queued"));
    let ov_after_win = store_c.admin_proactive_companion_overview(t_scan).unwrap();
    let picked = ov_after_win["candidates"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["candidate_id"].as_str() == step_win.candidate_id.as_deref())
        .unwrap();
    assert_eq!(
        picked["source_ref"].as_str(),
        Some("physiology:hunger"),
        "hunger spillover must win priority scheduling over earlier idle_checkin"
    );

    // C3. Hard gates MUST still strictly block even at extreme hunger (`hunger_bp = 9500`)!
    // Use a separate clean peer/store check for each of the 4 hard gates (zero inflight contention):
    let check_hard_gate = |tag: &str,
                           wl: WorldLifeState,
                           eval_ts: i64,
                           gate: Option<ProtectionGateLevel>,
                           expected_reasons: &[&str]| {
        let d = temp_dir(&format!("ac3-gate-{tag}"));
        let s = Store::open(&d).unwrap();
        s.sync_persona_from_files(&profile, "m3-ac3-persona", &[], T_2026_11_26_1400_CST)
            .unwrap();
        load_example_world_packs_with_tz(&s, "Asia/Shanghai", TZ_UTC8_MS, eval_ts);
        s.sync_world_life_from_config(
            &WorldLifeConfig {
                enabled: true,
                ..WorldLifeConfig::default()
            },
            eval_ts,
        )
        .unwrap();
        s.configure_onebot_route_with_access(
            route.clone(),
            &["10000".into()],
            true,
            &[peer_uid.into()],
            Vec::<String>::new().as_slice(),
            false,
            0,
            ChatBatchingConfig::default(),
        )
        .unwrap();
        s.on_connection_ready(&origin, eval_ts).unwrap();
        s.admin_upsert_social_baseline(
            &SocialBaselineUpsert {
                person_id: peer_person_id.clone(),
                audience: None,
                group_scope: None,
                familiarity: 7200,
                trust: 7500,
                warmth: 7000,
                tension: 0,
            },
            eval_ts,
        )
        .unwrap();
        s.admin_update_proactive_companion_config(
            &ProactiveCompanionConfig {
                enabled: true,
                mode: "send".into(),
                allowed_private_peers: vec![peer_uid.into()],
                quiet_start_hour: 23,
                quiet_end_hour: 7,
                min_interval_ms: 2 * HOUR_MS,
                daily_budget: 5,
                ..ProactiveCompanionConfig::default()
            },
            eval_ts,
        )
        .unwrap();
        s.set_world_life_state_for_test(&wl, eval_ts).unwrap();
        if let Some(level) = gate {
            s.set_protection_gate(&peer_person_id, level, "test hard gate", eval_ts)
                .unwrap();
        }
        s.admin_create_proactive_candidate(
            &ProactiveCandidateCreateReq {
                peer_id: peer_uid.into(),
                trigger_kind: "life_spillover".into(),
                topic: "饿到不行".into(),
                context_fact: "很饿".into(),
                due_at_ms: eval_ts,
                expires_at_ms: eval_ts + 8 * HOUR_MS,
                source_ref: Some("physiology:hunger".into()),
            },
            eval_ts,
        )
        .unwrap();
        let g = M3RoleGateway::new("不应该发出");
        let res = s.step_proactive_companion_once(&g, eval_ts).unwrap();
        assert_eq!(
            g.total_calls(),
            0,
            "hard gate '{tag}' must block BEFORE LLM (0 calls), got state={:?} reason={:?}",
            res.state,
            res.reason
        );
        assert!(
            res.reason
                .as_deref()
                .is_some_and(|r| expected_reasons.contains(&r)),
            "hard gate '{tag}' unexpected outcome: state={:?}, reason={:?}",
            res.state,
            res.reason
        );
        drop(s);
        let _ = std::fs::remove_dir_all(&d);
    };

    // Gate 1: Sleeping
    check_hard_gate(
        "sleeping",
        make_world_life_state(SleepPhase::Sleeping, 9500, false, t_scan),
        t_scan,
        None,
        &["asleep"],
    );
    // Gate 2: Quiet hours (23:30+08:00)
    let t_quiet = T_2026_11_25_2330_CST;
    check_hard_gate(
        "quiet_hours",
        make_world_life_state(SleepPhase::Awake, 9500, false, t_quiet),
        t_quiet,
        None,
        &["quiet_hours"],
    );
    // Gate 3: HardBusy
    check_hard_gate(
        "hard_busy",
        make_world_life_state(SleepPhase::Awake, 9500, true, t_scan),
        t_scan,
        None,
        &["hard_busy"],
    );
    // Gate 4: Protection gate (Warning)
    check_hard_gate(
        "protection_gate",
        make_world_life_state(SleepPhase::Awake, 9500, false, t_scan),
        t_scan,
        Some(ProtectionGateLevel::Warning),
        &["protection_gate_active"],
    );

    drop(store_c);
    drop(store);
    let _ = std::fs::remove_dir_all(&dir_c);
    let _ = std::fs::remove_dir_all(&dir);
}

// ================================================================================================
// M3-AC4: WebUI 13 Unique Tabs, QQNative + v21 Runtime Settings Roundtrip, Lock & Restart + v20->v21
// ================================================================================================

#[test]
fn m3_ac4_webui_zero_duplicate_tabs_qq_native_and_v21_runtime_settings_roundtrip() {
    let dir = temp_dir("ac4");
    let rt_dir = dir.join("rt");
    let locked_root = dir.join("locked-outbound-root");
    let locked_log_dir = dir.join("locked-logs");
    std::fs::create_dir_all(&locked_root).unwrap();
    std::fs::create_dir_all(&locked_log_dir).unwrap();
    let locked_root_str = locked_root.to_string_lossy().into_owned();
    let locked_log_str = locked_log_dir.to_string_lossy().into_owned();

    // Save global logging state so we leave process-global atomics clean after this test.
    let (orig_log_level, orig_wire_debug) = logging::current_runtime_logging();
    logging::update_runtime_logging("info", false);

    let (llm_addr, llm_stop, llm_handle) = start_mock_llm_server();
    let providers_path = dir.join("providers.toml");
    write_mock_providers_toml(&providers_path, llm_addr);

    let route = Route {
        instance: "m3ac4".into(),
        self_id: "90004".into(),
    };
    let mk_opts = || {
        make_serve_opts(
            route.clone(),
            vec!["10001".into()],
            vec!["10001".into()],
            vec!["20001".into()],
            Some(write_persona_file(&dir)),
            ChatBatchingConfig::default(),
            WorldLifeConfig::default(),
            ProactiveCompanionConfig::default(),
            SocialFeedConfig::default(),
            OutboundMediaConfig {
                allowed_outbound_roots: vec![locked_root_str.clone()],
                ..OutboundMediaConfig::default()
            },
            Some(locked_log_dir.clone()),
        )
    };

    let rt_tokio = tokio::runtime::Runtime::new().unwrap();
    let runtime = Arc::new(
        Runtime::open_serve_v19(
            &rt_dir,
            Some(&providers_path),
            Some(mk_opts()),
            MemoryInfraConfig::default(),
            None,
            None,
        )
        .unwrap(),
    );
    runtime.set_runtime_settings_locked_meta(
        Some(LockedOneBotMeta {
            instance: "m3ac4".into(),
            listen: "127.0.0.1:18080".into(),
            path: "/onebot/v11/ws".into(),
            self_id: "90004".into(),
            token_env: "SILIAN_ONEBOT_TOKEN_M3".into(),
            owner_ids: vec!["10001".into()],
            client_role: "Universal".into(),
            action_timeout_ms: 20_000,
            max_pending_frames: 64,
            max_frame_bytes: 262_144,
        }),
        Some(LockedLoggingMeta {
            dir: Some(locked_log_str.clone()),
            max_file_bytes: 20 * 1024 * 1024,
            max_files: 7,
        }),
    );

    let admin_token = "m3-ac4-admin-token-0123456789abcd";
    let admin = rt_tokio
        .block_on(start_admin(
            AdminServerConfig {
                listen: "127.0.0.1:0".parse().unwrap(),
                token: admin_token.to_owned(),
            },
            runtime.clone(),
        ))
        .unwrap();
    let base_url = format!("http://{}", admin.local_addr);
    let client = direct_client();

    // --- Part A: Embedded Vue 3 SPA shell, 13 unique nav routes & built JS/CSS assets ---
    let index_resp = client.get(format!("{base_url}/")).send().unwrap();
    assert_eq!(index_resp.status(), 200);
    let index_html = index_resp.text().unwrap();
    assert!(index_html.contains("<div id=\"app\"></div>"));

    let mut js_bundle = String::new();
    let mut saw_css = false;
    for rel in silian_admin::EMBEDDED_ASSET_PATHS {
        if !rel.starts_with("assets/") {
            continue;
        }
        let asset_path = format!("/{rel}");
        let resp = client
            .get(format!("{base_url}{asset_path}"))
            .send()
            .unwrap();
        assert_eq!(resp.status(), 200, "asset {asset_path} must return 200");
        let ct = resp
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_owned();
        let body = resp.text().unwrap();
        assert!(!body.trim().is_empty());
        if rel.ends_with(".js") {
            assert!(
                ct.contains("javascript"),
                "asset {asset_path} must return JS content-type, got: {ct}"
            );
            js_bundle.push_str(&body);
        } else if rel.ends_with(".css") {
            assert!(
                ct.contains("text/css"),
                "asset {asset_path} must return CSS"
            );
            saw_css = true;
        }
    }
    assert!(saw_css, "expected built CSS asset in Vue 3 SPA");
    assert!(js_bundle.contains("通道与动态"));
    assert!(js_bundle.contains("系统运行参数"));
    assert!(js_bundle.contains("世界与生活"));
    assert!(js_bundle.contains("/api/admin/channel-admin"));
    assert!(js_bundle.contains("/api/admin/runtime-settings"));

    // --- Part B: Cookie-session login + ChannelAdmin & SocialFeed API roundtrip ---
    let login_resp = client
        .post(format!("{base_url}/api/admin/auth/login"))
        .json(&json!({ "token": admin_token }))
        .send()
        .unwrap();
    assert_eq!(login_resp.status(), 200);
    let session_cookie = login_resp
        .headers()
        .get("set-cookie")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.split(';').next())
        .expect("login must issue session cookie")
        .to_owned();

    // ChannelAdmin roundtrip
    let qa_get1: Value = client
        .get(format!("{base_url}/api/admin/channel-admin"))
        .header("Cookie", &session_cookie)
        .send()
        .unwrap()
        .json()
        .unwrap();
    let initial_proactive = qa_get1["config"]["proactive_moderation_enabled"]
        .as_bool()
        .unwrap();

    let qa_put = client
        .put(format!("{base_url}/api/admin/channel-admin/config"))
        .header("Cookie", &session_cookie)
        .header("Origin", &base_url)
        .json(&ChannelAdminConfig {
            permission_awareness_enabled: true,
            proactive_moderation_enabled: !initial_proactive,
            mute_window_ms: 600_000,
            max_mutes_per_window: 4,
            default_mute_seconds: 300,
            max_mute_seconds: 3600,
        })
        .send()
        .unwrap();
    assert_eq!(qa_put.status(), 200);
    let qa_get2: Value = client
        .get(format!("{base_url}/api/admin/channel-admin"))
        .header("Cookie", &session_cookie)
        .send()
        .unwrap()
        .json()
        .unwrap();
    assert_eq!(
        qa_get2["config"]["proactive_moderation_enabled"],
        !initial_proactive
    );
    assert_eq!(qa_get2["config"]["default_mute_seconds"], 300);
    assert_eq!(qa_get2["updated_by"], "admin");

    let qa_audits_resp = client
        .get(format!(
            "{base_url}/api/admin/channel-admin/audits?limit=10"
        ))
        .header("Cookie", &session_cookie)
        .send()
        .unwrap();
    assert_eq!(qa_audits_resp.status(), 200);

    // SocialFeed roundtrip
    let qz_put = client
        .put(format!("{base_url}/api/admin/social-feed/config"))
        .header("Cookie", &session_cookie)
        .header("Origin", &base_url)
        .json(&SocialFeedConfig {
            enabled: true,
            dry_run: true,
            inject_recent_posts: true,
            inject_recent_posts_limit: 5,
            auto_publish_enabled: false,
            publish_hours: vec![12, 21],
            daily_publish_limit: 3,
            min_publish_interval_ms: 3_600_000,
            require_review: true,
            llm_manage_enabled: true,
            action_timeout_ms: 15_000,
        })
        .send()
        .unwrap();
    assert_eq!(qz_put.status(), 200);
    let qz_get: Value = client
        .get(format!("{base_url}/api/admin/social-feed"))
        .header("Cookie", &session_cookie)
        .send()
        .unwrap()
        .json()
        .unwrap();
    assert_eq!(qz_get["config"]["enabled"], true);
    assert_eq!(qz_get["config"]["daily_publish_limit"], 3);

    let qz_preview_resp = client
        .post(format!("{base_url}/api/admin/social-feed/preview"))
        .header("Cookie", &session_cookie)
        .header("Origin", &base_url)
        .json(&json!({ "topic": "傍晚微风" }))
        .send()
        .unwrap();
    assert_eq!(qz_preview_resp.status(), 200);
    let qz_preview: Value = qz_preview_resp.json().unwrap();
    assert_eq!(qz_preview["status"], "dry_run");
    assert!(!qz_preview["draft"].as_str().unwrap_or("").is_empty());

    let qz_audits: Value = client
        .get(format!("{base_url}/api/admin/social-feed/audits?limit=10"))
        .header("Cookie", &session_cookie)
        .send()
        .unwrap()
        .json()
        .unwrap();
    assert!(
        !qz_audits["audits"].as_array().unwrap().is_empty(),
        "social_feed preview should create an audit record"
    );

    // --- Part C: `runtime-settings` GET/PUT, hot-apply, startup-locked protection, 400 validation ---
    let rs_init: Value = client
        .get(format!("{base_url}/api/admin/runtime-settings"))
        .header("Cookie", &session_cookie)
        .send()
        .unwrap()
        .json()
        .unwrap();
    assert_eq!(rs_init["onebot"]["locked"]["listen"], "127.0.0.1:18080");
    assert_eq!(
        rs_init["onebot"]["locked"]["token_env"],
        "SILIAN_ONEBOT_TOKEN_M3"
    );
    assert_eq!(rs_init["logging"]["locked"]["dir"], locked_log_str);
    assert_eq!(
        rs_init["outbound_media"]["locked"]["allowed_outbound_roots"][0],
        locked_root_str
    );

    // C1. Valid PUT /memory
    let target_mem = MemoryInfraConfig {
        hybrid_prefilter_k: 42,
        auto_embed: true,
        decay_enabled: false,
        ..MemoryInfraConfig::default()
    };
    let mem_put = client
        .put(format!("{base_url}/api/admin/runtime-settings/memory"))
        .header("Cookie", &session_cookie)
        .header("Origin", &base_url)
        .json(&target_mem)
        .send()
        .unwrap();
    assert_eq!(mem_put.status(), 200);
    assert_eq!(runtime.store().memory_config().hybrid_prefilter_k, 42);
    assert!(runtime.store().memory_config().auto_embed);
    assert!(!runtime.store().memory_config().decay_enabled);

    // C2. Valid PUT /onebot (including attempted tampering of startup-locked fields!)
    let mut ob_payload = serde_json::to_value(OneBotBehaviorConfig {
        private_chat_enabled: true,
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
    })
    .unwrap();
    ob_payload["listen"] = json!("0.0.0.0:9999");
    ob_payload["token_env"] = json!("TAMPERED_ENV");
    ob_payload["owner_ids"] = json!(["999999"]);
    let ob_put = client
        .put(format!("{base_url}/api/admin/runtime-settings/onebot"))
        .header("Cookie", &session_cookie)
        .header("Origin", &base_url)
        .json(&ob_payload)
        .send()
        .unwrap();
    assert_eq!(ob_put.status(), 200);
    let live_ob = runtime.store().current_onebot_behavior_config().unwrap();
    assert_eq!(live_ob.private_debounce_ms, 1_800);
    assert_eq!(live_ob.private_typing_extend_ms, 4_200);
    assert!(live_ob.group_require_mention);
    assert_eq!(live_ob.group_cooldown_ms, 4_500);

    // C3. Valid PUT /logging (including attempted tampering of locked `dir`!)
    let log_put = client
        .put(format!("{base_url}/api/admin/runtime-settings/logging"))
        .header("Cookie", &session_cookie)
        .header("Origin", &base_url)
        .json(&json!({
            "level": "debug",
            "wire_debug": true,
            "dir": "/tmp/evil-log-dir"
        }))
        .send()
        .unwrap();
    assert_eq!(log_put.status(), 200);
    assert_eq!(
        logging::current_runtime_logging(),
        ("debug".to_owned(), true)
    );

    // C4. Valid PUT /outbound-media (including attempted tampering of locked `allowed_outbound_roots`!)
    let om_put = client
        .put(format!(
            "{base_url}/api/admin/runtime-settings/outbound-media"
        ))
        .header("Cookie", &session_cookie)
        .header("Origin", &base_url)
        .json(&json!({
            "enabled": false,
            "max_image_bytes": 2_097_152,
            "max_audio_bytes": 1_048_576,
            "max_segments_per_message": 4,
            "allow_remote_http_url": true,
            "allowed_remote_hosts": ["cdn.example.com"],
            "allowed_outbound_roots": ["/etc", "/"]
        }))
        .send()
        .unwrap();
    assert_eq!(om_put.status(), 200);
    let live_om = runtime.plugin_manager().outbound_media_config();
    assert!(!live_om.enabled);
    assert_eq!(live_om.max_image_bytes, 2_097_152);
    assert_eq!(live_om.max_segments_per_message, 4);
    assert!(live_om.allow_remote_http_url);
    assert_eq!(live_om.allowed_remote_hosts, vec!["cdn.example.com"]);
    assert_eq!(
        live_om.allowed_outbound_roots,
        vec![locked_root_str.clone()],
        "startup-locked allowed_outbound_roots MUST NEVER be overwritten via Admin API"
    );

    // Verify locked metadata remained intact on GET /api/admin/runtime-settings
    let rs_after: Value = client
        .get(format!("{base_url}/api/admin/runtime-settings"))
        .header("Cookie", &session_cookie)
        .send()
        .unwrap()
        .json()
        .unwrap();
    assert_eq!(rs_after["onebot"]["locked"]["listen"], "127.0.0.1:18080");
    assert_eq!(
        rs_after["onebot"]["locked"]["token_env"],
        "SILIAN_ONEBOT_TOKEN_M3"
    );
    assert_eq!(rs_after["onebot"]["locked"]["owner_ids"], json!(["10001"]));
    assert_eq!(rs_after["logging"]["locked"]["dir"], locked_log_str);
    assert_eq!(
        rs_after["outbound_media"]["locked"]["allowed_outbound_roots"],
        json!([locked_root_str])
    );

    // C5. Invalid parameters MUST return 400 and preserve previous active config!
    let mut bad_mem = target_mem;
    bad_mem.hybrid_prefilter_k = 0;
    assert_eq!(
        client
            .put(format!("{base_url}/api/admin/runtime-settings/memory"))
            .header("Cookie", &session_cookie)
            .header("Origin", &base_url)
            .json(&bad_mem)
            .send()
            .unwrap()
            .status(),
        400
    );
    assert_eq!(runtime.store().memory_config().hybrid_prefilter_k, 42);

    assert_eq!(
        client
            .put(format!("{base_url}/api/admin/runtime-settings/onebot"))
            .header("Cookie", &session_cookie)
            .header("Origin", &base_url)
            .json(&json!({ "group_cooldown_ms": -10 }))
            .send()
            .unwrap()
            .status(),
        400
    );
    assert_eq!(
        runtime
            .store()
            .current_onebot_behavior_config()
            .unwrap()
            .group_cooldown_ms,
        4_500
    );

    assert_eq!(
        client
            .put(format!("{base_url}/api/admin/runtime-settings/logging"))
            .header("Cookie", &session_cookie)
            .header("Origin", &base_url)
            .json(&json!({ "level": "noisy", "wire_debug": false }))
            .send()
            .unwrap()
            .status(),
        400
    );
    assert_eq!(
        logging::current_runtime_logging(),
        ("debug".to_owned(), true)
    );

    assert_eq!(
        client
            .put(format!(
                "{base_url}/api/admin/runtime-settings/outbound-media"
            ))
            .header("Cookie", &session_cookie)
            .header("Origin", &base_url)
            .json(&json!({ "max_image_bytes": 128 }))
            .send()
            .unwrap()
            .status(),
        400
    );
    assert_eq!(
        runtime
            .plugin_manager()
            .outbound_media_config()
            .max_image_bytes,
        2_097_152
    );

    // --- Part D: Restart persistence (reopen same v21 DB in a fresh Runtime) ---
    drop(admin);
    rt_tokio.shutdown_timeout(Duration::from_secs(2));
    drop(runtime);
    // Reset process-global logging atomics to simulate fresh startup defaults.
    logging::update_runtime_logging("info", false);
    assert_eq!(
        logging::current_runtime_logging(),
        ("info".to_owned(), false)
    );

    let runtime_reopened = Runtime::open_serve_v19(
        &rt_dir,
        None,
        Some(mk_opts()),
        MemoryInfraConfig::default(),
        None,
        None,
    )
    .unwrap();
    assert_eq!(
        runtime_reopened.store().memory_config().hybrid_prefilter_k,
        42,
        "memory admin override must persist across restart"
    );
    assert!(runtime_reopened.store().memory_config().auto_embed);
    assert!(!runtime_reopened.store().memory_config().decay_enabled);

    let reopened_ob = runtime_reopened
        .store()
        .current_onebot_behavior_config()
        .unwrap();
    assert_eq!(reopened_ob.private_debounce_ms, 1_800);
    assert_eq!(reopened_ob.private_typing_extend_ms, 4_200);
    assert!(reopened_ob.group_require_mention);
    assert_eq!(reopened_ob.group_cooldown_ms, 4_500);

    assert_eq!(
        logging::current_runtime_logging(),
        ("debug".to_owned(), true),
        "logging admin override must restore & hot-apply on restart"
    );

    let reopened_om = runtime_reopened.plugin_manager().outbound_media_config();
    assert!(!reopened_om.enabled);
    assert_eq!(reopened_om.max_image_bytes, 2_097_152);
    assert_eq!(reopened_om.max_segments_per_message, 4);
    assert_eq!(reopened_om.allowed_remote_hosts, vec!["cdn.example.com"]);
    assert_eq!(
        reopened_om.allowed_outbound_roots,
        vec![locked_root_str.clone()]
    );
    drop(runtime_reopened);

    // --- Part E: Synthetic `v20 -> v21` upgrade migration + `history`/`seal_memory`/`restore_memory` ---
    let v20_backup = dir.join("v20-backup");
    let v20_live = dir.join("v20-live");
    std::fs::create_dir_all(&v20_backup).unwrap();
    std::fs::create_dir_all(&v20_live).unwrap();
    let sql_dir = repo_root().join("crates/store-sqlite/src");
    let py_build_v20 = Command::new("python3")
        .arg("-c")
        .arg(
            "import hashlib, json, pathlib, sqlite3, sys; \
             sql_dir = pathlib.Path(sys.argv[1]); \
             db_path = pathlib.Path(sys.argv[2]); \
             conn = sqlite3.connect(db_path); \
             files = ['schema.sql'] + [f'v{i}.sql' for i in range(2, 21)]; \
             [conn.executescript((sql_dir / f).read_text(encoding='utf-8')) for f in files]; \
             proj = {}; \
             [proj.__setitem__(t, {str(r[0]): list(r[1:]) for r in rows}) for t in ('actors', 'conversations', 'members', 'revisions') for rows in [conn.execute(f'SELECT rowid, * FROM \"{t}\"').fetchall()] if rows]; \
             payload = json.dumps({'format': 1, 'baseline': proj}, separators=(',', ':')); \
             prev = conn.execute('SELECT digest FROM watermark WHERE id=1').fetchone()[0]; \
             digest = hashlib.sha256(prev + payload.encode('utf-8')).digest(); \
             conn.execute('INSERT INTO journal(seq, payload, digest) VALUES(1, ?, ?)', (payload, digest)); \
             conn.execute('UPDATE watermark SET seq=1, digest=? WHERE id=1', (digest,)); \
             conn.commit(); \
             assert conn.execute('PRAGMA user_version').fetchone()[0] == 20; \
             conn.close()",
        )
        .arg(&sql_dir)
        .arg(v20_backup.join("silian.db"))
        .output()
        .unwrap();
    assert!(
        py_build_v20.status.success(),
        "building synthetic v20 db failed: {}",
        String::from_utf8_lossy(&py_build_v20.stderr)
    );
    std::fs::copy(v20_backup.join("silian.db"), v20_live.join("silian.db")).unwrap();

    // Open v20 DB -> upgrades cleanly to v21!
    let upgraded_store = Store::open(&v20_live).unwrap();
    let ver_str = query_sqlite_scalar(&v20_live.join("silian.db"), "PRAGMA user_version");
    assert_eq!(
        ver_str,
        silian_protocol::CURRENT_SCHEMA_VERSION.to_string(),
        "v20 DB must upgrade to CURRENT_SCHEMA_VERSION"
    );

    // Persist an admin runtime_settings row tracked by v21 history triggers.
    let log_cfg_json = serde_json::to_string(&LoggingRuntimeConfig {
        level: "warn".into(),
        wire_debug: true,
    })
    .unwrap();
    upgraded_store
        .save_runtime_settings_admin("logging", &log_cfg_json, T_2026_11_26_1030_CST)
        .unwrap();
    drop(upgraded_store);

    // Seal & restore from the pre-upgrade v20 backup + sealed journal tail -> replays v20->v21 & runtime_settings!
    let tail_path = dir.join("v21-tail.json");
    let seal_path = dir.join("v21-seal.json");
    let seal = Store::seal_memory(&v20_live, Some(&tail_path)).unwrap();
    std::fs::write(&seal_path, seal).unwrap();

    let restored_dir = dir.join("v21-restored");
    Store::restore_memory(&restored_dir, &v20_backup, &tail_path, &seal_path).unwrap();
    let restored_ver = query_sqlite_scalar(&restored_dir.join("silian.db"), "PRAGMA user_version");
    assert_eq!(
        restored_ver,
        silian_protocol::CURRENT_SCHEMA_VERSION.to_string()
    );
    let restored_store = Store::open(&restored_dir).unwrap();
    let restored_row = restored_store
        .load_runtime_settings_section("logging")
        .unwrap()
        .expect("runtime_settings row must survive v20->v21 restore replay");
    assert_eq!(restored_row.updated_by, "admin");
    assert_eq!(restored_row.config_json, log_cfg_json);
    drop(restored_store);

    // Cleanup & restore original logging atomics
    logging::update_runtime_logging(&orig_log_level, orig_wire_debug);
    llm_stop.store(true, Ordering::SeqCst);
    let _ = llm_handle.join();
    let _ = std::fs::remove_dir_all(&dir);
}
