//! Pure-Rust persona-neutral native plugin `plugin-draw` (Phase C benchmark).
//!
//! Features:
//! - 100% externalized visual canon via `draw_profile.toml` (identity, style, negatives,
//!   forbidden terms, reference images, clothing defaults) — ZERO hardcoded persona names,
//!   appearance details, locations, or reference paths in Rust code.
//! - Neutral scene prompt composer with optional host sub-LLM completion (`host/llm/complete`,
//!   keys stay strictly in the Silian host process) and deterministic clothing / forbidden-term
//!   safeguards.
//! - MiniMax H3-Image synchronous transport (`/v1/images/generations` and reference-image
//!   `/v1/images/edits`) with **zero automatic retries** (non-idempotent paid API), strict
//!   magic-byte verification, max-size cap, and independent SQLite WAL `drawings.db` (0700/0600).
//! - API key loaded strictly from env var (`MINIMAX_API_KEY` by default); never stored in config,
//!   database, or logs.

use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use reqwest::blocking::Client;
use rusqlite::{Connection, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use silian_memory::sniff_image_format;
use silian_model::http_client::{HttpClientSpec, build_blocking_client};
use silian_plugin_api::{
    NativePlugin, PluginCommandRequest, PluginCommandResponse, PluginCommandSpec, PluginError,
    PluginHealth, PluginHost, PluginImageGenRequest, PluginLlmRequest, PluginManifest,
    PluginToolCallRequest, PluginToolCallResponse, PluginToolFact,
};
use silian_protocol::{OutboundSegment, SideEffectClass, ToolSpec};
use silian_world::{
    VisualAssetCandidate, VisualAssetCategory, VisualSelectionQuery, WorldLifeGroundingInput,
    build_world_life_scene_grounding, select_visual_references,
};
use std::{
    fs,
    io::Read,
    path::{Path, PathBuf},
    sync::{Mutex, RwLock},
    time::Duration,
};
use uuid::Uuid;

pub const PLUGIN_ID: &str = "plugin-draw";
const DEFAULT_API_URL: &str = "https://api.minimax.io/v1/images/generations";
const DEFAULT_EDIT_URL: &str = "https://api.minimax.io/v1/images/edits";
const DEFAULT_API_KEY_ENV: &str = "MINIMAX_API_KEY";
const MODEL_STANDARD: &str = "MiniMax-H3-Image";
const MODEL_HIGHSPEED: &str = "MiniMax-H3-Image-Highspeed";
const MAX_DOWNLOAD_BYTES: usize = 20 * 1024 * 1024;
const MAX_REFERENCE_BYTES: usize = 32 * 1024 * 1024;

const DEFAULT_SCENE_SYSTEM: &str = "\
你是画画功能的场景补全器。把输入场景整理成一段自然、连贯的中文画面描述。\n\
硬规则：\n\
- 必须保留输入里的地点、时间、动作、物件和情绪，不得替换；\n\
- 不得擅自新增未提及的固定地点、道具或其他作品角色；\n\
- 可以补充合理的镜头、光线、遮挡关系，但不能改变输入事实；\n\
- 不要写人物外貌、发色或瞳色；服装只补场景缺的，不覆盖场景已写的；\n\
- 只要画面里出现手，就写清楚每只手的位置、动作和方向，避免多指或与道具穿模；\n\
- 明确肢体、衣物与道具的前后遮挡关系；\n\
- 只输出一段中文画面描述，不要标题、解释或 markdown。";

/// Externalized visual canon loaded from `draw_profile.toml` (or inline JSON in tests).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct DrawProfile {
    pub profile_id: String,
    pub label: String,
    pub identity: String,
    pub style: String,
    pub default_aspect_ratio: String,
    pub default_area: String,
    pub default_clothing_bed: String,
    pub default_clothing_general: String,
    pub reference_images: Vec<String>,
    pub negatives: Vec<String>,
    pub forbidden_terms: Vec<String>,
    pub meta_forbidden_terms: Vec<String>,
    pub scene_system_prompt: Option<String>,
}

impl Default for DrawProfile {
    fn default() -> Self {
        Self {
            profile_id: "neutral-default".into(),
            label: "Neutral Character".into(),
            identity: "以场景描述和参考图为准，保持画面人物一致性。".into(),
            style: "精致插画风格：干净线稿、柔和自然光影、细腻布料与环境质感。".into(),
            default_aspect_ratio: "3:4".into(),
            default_area: "2K".into(),
            default_clothing_bed: "舒适的浅色家居睡衣".into(),
            default_clothing_general: "与场景协调的日常服装".into(),
            reference_images: Vec::new(),
            negatives: vec![
                "不要文字、字幕、水印、logo或UI".into(),
                "不要多余肢体、畸形手指或错误关节".into(),
                "不要出现其他作品的角色特征".into(),
            ],
            forbidden_terms: Vec::new(),
            meta_forbidden_terms: vec![
                "平行时间线".into(),
                "IF线".into(),
                "如果天灾".into(),
                "假如".into(),
                "假设".into(),
            ],
            scene_system_prompt: None,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct DrawPluginSettings {
    pub data_dir: Option<String>,
    pub profile_path: Option<String>,
    pub profile: Option<DrawProfile>,
    pub api_url: String,
    pub edit_url: Option<String>,
    pub api_key_env: String,
    pub timeout_secs: u64,
    pub owner_only_default: bool,
    pub daily_limit: u32,
    pub cooldown_ms: i64,
    pub default_use_subllm: bool,
    pub default_use_reference: bool,
}

impl Default for DrawPluginSettings {
    fn default() -> Self {
        Self {
            data_dir: None,
            profile_path: None,
            profile: None,
            api_url: DEFAULT_API_URL.into(),
            edit_url: None,
            api_key_env: DEFAULT_API_KEY_ENV.into(),
            timeout_secs: 600,
            owner_only_default: true,
            daily_limit: 10,
            cooldown_ms: 15_000,
            default_use_subllm: true,
            default_use_reference: true,
        }
    }
}

impl DrawPluginSettings {
    fn validate(&self) -> Result<(), PluginError> {
        let env_k = self.api_key_env.trim();
        if env_k.is_empty()
            || !env_k
                .bytes()
                .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
        {
            return Err(PluginError::InvalidArgs(
                "api_key_env must be an uppercase env variable name".into(),
            ));
        }
        let url = self.api_url.trim();
        if !(url.starts_with("https://")
            || url.starts_with("http://127.0.0.1")
            || url.starts_with("http://[::1]"))
        {
            return Err(PluginError::InvalidArgs(
                "api_url must use https:// or loopback http://".into(),
            ));
        }
        if let Some(eu) = self
            .edit_url
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            && !(eu.starts_with("https://")
                || eu.starts_with("http://127.0.0.1")
                || eu.starts_with("http://[::1]"))
        {
            return Err(PluginError::InvalidArgs(
                "edit_url must use https:// or loopback http://".into(),
            ));
        }
        Ok(())
    }

    fn effective_edit_url(&self) -> String {
        if let Some(eu) = self
            .edit_url
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return eu.to_owned();
        }
        if self.api_url.contains("/images/generations") {
            self.api_url.replace("/images/generations", "/images/edits")
        } else {
            DEFAULT_EDIT_URL.to_owned()
        }
    }
}

struct DrawState {
    settings: DrawPluginSettings,
    profile: DrawProfile,
    profile_base_dir: Option<PathBuf>,
    data_dir: PathBuf,
}

/// Pure-Rust native `plugin-draw` implementation.
pub struct DrawPlugin {
    default_data_dir: PathBuf,
    state: RwLock<DrawState>,
    conn: Mutex<Option<Connection>>,
}

#[derive(Clone, Debug)]
struct DrawExecutionOutcome {
    draw_id: String,
    local_path: String,
    mime: String,
    model: String,
    used_reference: bool,
    aspect_ratio: String,
    area: String,
    scene_text: String,
}

impl DrawPlugin {
    pub fn new(default_data_dir: PathBuf) -> Self {
        let initial_dir = default_data_dir.clone();
        Self {
            default_data_dir,
            state: RwLock::new(DrawState {
                settings: DrawPluginSettings::default(),
                profile: DrawProfile::default(),
                profile_base_dir: None,
                data_dir: initial_dir,
            }),
            conn: Mutex::new(None),
        }
    }

    fn open_db(data_dir: &Path) -> Result<Connection, PluginError> {
        ensure_private_dir(data_dir)?;
        let drawings_dir = data_dir.join("drawings");
        ensure_private_dir(&drawings_dir)?;
        let db_path = data_dir.join("drawings.db");
        let conn = Connection::open(&db_path)
            .map_err(|e| PluginError::Execution(format!("open drawings.db failed: {e}")))?;
        conn.execute_batch(
            "PRAGMA journal_mode=WAL;
             PRAGMA synchronous=NORMAL;
             PRAGMA busy_timeout=3000;
             CREATE TABLE IF NOT EXISTS drawings (
                 draw_id TEXT PRIMARY KEY,
                 conversation TEXT NOT NULL,
                 actor TEXT NOT NULL,
                 prompt TEXT NOT NULL,
                 scene_text TEXT NOT NULL,
                 revised_prompt TEXT NOT NULL DEFAULT '',
                 model TEXT NOT NULL,
                 area TEXT NOT NULL,
                 aspect_ratio TEXT NOT NULL,
                 size TEXT NOT NULL DEFAULT '',
                 format TEXT NOT NULL DEFAULT '',
                 path TEXT NOT NULL DEFAULT '',
                 status TEXT NOT NULL CHECK(status IN ('ready','disabled','failed')),
                 error TEXT NOT NULL DEFAULT '',
                 used_reference INTEGER NOT NULL DEFAULT 0 CHECK(used_reference IN (0,1)),
                 created_at INTEGER NOT NULL
             );
             CREATE INDEX IF NOT EXISTS idx_drawings_time ON drawings(created_at DESC);
             CREATE INDEX IF NOT EXISTS idx_drawings_conv_time ON drawings(conversation, created_at DESC);",
        )
        .map_err(|e| PluginError::Execution(format!("init drawings.db schema failed: {e}")))?;
        secure_file(&db_path);
        Ok(conn)
    }

    fn with_db<F, T>(&self, f: F) -> Result<T, PluginError>
    where
        F: FnOnce(&Connection) -> Result<T, PluginError>,
    {
        let data_dir = self
            .state
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .data_dir
            .clone();
        let mut cg = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let conn = match cg.as_ref() {
            Some(c) => c,
            None => {
                let opened = Self::open_db(&data_dir)?;
                cg.insert(opened)
            }
        };
        f(conn)
    }

    fn check_quota_and_cooldown(
        &self,
        conversation: &str,
        now_ms: i64,
        tz_offset_ms: i64,
    ) -> Result<(), PluginError> {
        let (daily_limit, cooldown_ms) = {
            let st = self.state.read().unwrap_or_else(|e| e.into_inner());
            (st.settings.daily_limit, st.settings.cooldown_ms)
        };
        let day_start_ms = silian_world::local_day_start_ms(now_ms, tz_offset_ms);
        self.with_db(|conn| {
            let today_ready: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM drawings
                     WHERE status='ready' AND created_at >= ?1",
                    params![day_start_ms],
                    |r| r.get(0),
                )
                .map_err(db_err)?;
            if today_ready >= i64::from(daily_limit) {
                return Err(PluginError::Forbidden(format!(
                    "daily draw limit reached ({daily_limit})"
                )));
            }
            let last_ts: Option<i64> = conn
                .query_row(
                    "SELECT MAX(created_at) FROM drawings WHERE conversation=?1 AND status='ready'",
                    params![conversation],
                    |r| r.get(0),
                )
                .map_err(db_err)?;
            if let Some(prev) = last_ts
                && cooldown_ms > 0
                && now_ms.saturating_sub(prev) < cooldown_ms
            {
                return Err(PluginError::InvalidArgs(
                    "drawing cooldown active; please wait a moment".into(),
                ));
            }
            Ok(())
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn record_drawing(
        &self,
        draw_id: &str,
        conversation: &str,
        actor: &str,
        prompt: &str,
        scene_text: &str,
        revised_prompt: &str,
        model: &str,
        area: &str,
        aspect_ratio: &str,
        size: &str,
        format: &str,
        path: &str,
        status: &str,
        error: &str,
        used_reference: bool,
        created_at: i64,
    ) {
        let _ = self.with_db(|conn| {
            conn.execute(
                "INSERT OR REPLACE INTO drawings(
                    draw_id,conversation,actor,prompt,scene_text,revised_prompt,model,
                    area,aspect_ratio,size,format,path,status,error,used_reference,created_at
                 ) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16)",
                params![
                    draw_id,
                    conversation,
                    actor,
                    prompt,
                    scene_text,
                    revised_prompt,
                    model,
                    area,
                    aspect_ratio,
                    size,
                    format,
                    path,
                    status,
                    error,
                    i64::from(used_reference),
                    created_at,
                ],
            )
            .map_err(db_err)?;
            Ok(())
        });
    }

    #[allow(clippy::too_many_arguments)]
    fn execute_draw(
        &self,
        host: &dyn PluginHost,
        conversation: &str,
        actor: &str,
        is_owner: bool,
        now_ms: i64,
        tz_offset_ms: i64,
        raw_scene: &str,
        place: Option<&str>,
        mood: Option<&str>,
        aspect_ratio_arg: Option<&str>,
        area_arg: Option<&str>,
        highspeed: bool,
        framing: &str,
        use_reference_opt: Option<bool>,
        use_subllm_opt: Option<bool>,
    ) -> Result<DrawExecutionOutcome, PluginError> {
        let (settings, profile, profile_base_dir, data_dir) = {
            let st = self.state.read().unwrap_or_else(|e| e.into_inner());
            (
                st.settings.clone(),
                st.profile.clone(),
                st.profile_base_dir.clone(),
                st.data_dir.clone(),
            )
        };

        if settings.owner_only_default && !is_owner {
            return Err(PluginError::Forbidden(
                "drawing is restricted to owner by default".into(),
            ));
        }

        let clean_scene = collapse_whitespace(raw_scene);
        if clean_scene.is_empty() {
            return Err(PluginError::InvalidArgs("empty drawing scene".into()));
        }
        self.check_quota_and_cooldown(conversation, now_ms, tz_offset_ms)?;

        // Check forbidden terms on raw scene BEFORE spending any LLM or image API call.
        validate_scene_terms(&profile, &clean_scene)?;

        // 1. Ground live WorldLifeState (location, indoor/outdoor, weather, lighting band, activity).
        let presence_opt = host.get_presence(PLUGIN_ID, now_ms).ok();
        let grounding_input = presence_opt.as_ref().map(|p| WorldLifeGroundingInput {
            location_display_name: p
                .location_display_name
                .clone()
                .or_else(|| p.current_location.clone()),
            location_indoor: p.location_indoor,
            weather_label: p.weather_label.clone(),
            lighting_band: p.lighting_band.clone(),
            local_hour: p.local_hour,
            sleep_phase: p.sleep_phase.clone(),
            activity_summary: p
                .activity_summary
                .clone()
                .or_else(|| p.current_activity.clone()),
        });
        let world_grounding = grounding_input
            .as_ref()
            .and_then(|g| build_world_life_scene_grounding(g, &clean_scene, place));

        let use_subllm = use_subllm_opt.unwrap_or(settings.default_use_subllm);
        let mut scene_text = clean_scene.clone();
        if use_subllm {
            let sys = profile
                .scene_system_prompt
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or(DEFAULT_SCENE_SYSTEM);
            let mut user_lines = vec![format!("输入场景：{clean_scene}")];
            if let Some(p) = place.map(str::trim).filter(|s| !s.is_empty()) {
                user_lines.push(format!("地点提示：{p}"));
            }
            if let Some(m) = mood.map(str::trim).filter(|s| !s.is_empty()) {
                user_lines.push(format!("情绪提示：{m}"));
            }
            if let Some(ref wg) = world_grounding {
                user_lines.push(format!("当前生活状态参考（未冲突时自然融入）：{wg}"));
            }
            user_lines.push("请只输出一段中文画面描述，保留输入事实。".into());
            let llm_req = PluginLlmRequest {
                slot: Some("draw.scene_expand".into()),
                system_prompt: sys.to_owned(),
                user_prompt: user_lines.join("\n"),
                max_tokens: Some(400),
                contains_private_data: false,
            };
            if let Ok(resp) = host.llm_complete(PLUGIN_ID, &llm_req, now_ms) {
                let candidate = collapse_whitespace(&resp.text);
                if !candidate.is_empty() && validate_scene_terms(&profile, &candidate).is_ok() {
                    scene_text = candidate;
                }
            }
        }

        scene_text = ensure_clothing(&profile, &scene_text);
        validate_scene_terms(&profile, &scene_text)?;

        let aspect_ratio =
            normalize_aspect_ratio(aspect_ratio_arg.unwrap_or(&profile.default_aspect_ratio));
        let area = normalize_area(area_arg.unwrap_or(&profile.default_area));

        // 2. Smart structured visual reference selection (2-4 assets) with ordered Chinese captions.
        // Falls back to legacy `profile.reference_images` ONLY when the structured library is empty.
        let use_reference = use_reference_opt.unwrap_or(settings.default_use_reference);
        let mut ordered_caption_prompt = String::new();
        let mut effective_framing = framing.to_owned();
        let ref_uris: Vec<String> = if use_reference {
            let structured = host.list_visual_references(PLUGIN_ID).unwrap_or_default();
            if !structured.is_empty() {
                let mut path_map = std::collections::BTreeMap::new();
                let mut candidates = Vec::with_capacity(structured.len());
                for item in structured {
                    if let Some(cat) = VisualAssetCategory::parse(&item.category) {
                        path_map.insert(item.asset_id.clone(), item.file_path);
                        candidates.push(VisualAssetCandidate {
                            asset_id: item.asset_id,
                            category: cat,
                            variant: item.variant,
                            display_name: item.display_name,
                            caption_template: item.caption_template,
                            tags: item.tags,
                            priority: item.priority,
                            enabled: true,
                        });
                    }
                }
                let sel_query = VisualSelectionQuery {
                    raw_scene: clean_scene.clone(),
                    framing: framing.to_owned(),
                    place: place.map(str::to_owned),
                    indoor: grounding_input.as_ref().and_then(|g| g.location_indoor),
                    weather_label: grounding_input
                        .as_ref()
                        .and_then(|g| g.weather_label.clone()),
                    lighting_band: grounding_input
                        .as_ref()
                        .and_then(|g| g.lighting_band.clone()),
                    activity_summary: grounding_input
                        .as_ref()
                        .and_then(|g| g.activity_summary.clone()),
                };
                let sel = select_visual_references(&candidates, &sel_query);
                if framing == "auto" {
                    effective_framing = sel.inferred_framing.clone();
                }
                let mut selected_paths = Vec::with_capacity(sel.selected.len());
                for s in &sel.selected {
                    if let Some(fp) = path_map.get(&s.asset_id) {
                        selected_paths.push(fp.clone());
                    }
                }
                let loaded = load_reference_data_uris(&selected_paths, None);
                if !loaded.is_empty() {
                    ordered_caption_prompt = sel.ordered_caption_prompt;
                    loaded
                } else {
                    load_reference_data_uris(&profile.reference_images, profile_base_dir.as_deref())
                }
            } else {
                load_reference_data_uris(&profile.reference_images, profile_base_dir.as_deref())
            }
        } else {
            Vec::new()
        };
        let used_reference = !ref_uris.is_empty();

        let composed_prompt = compose_prompt_with_grounding(
            &profile,
            &scene_text,
            &aspect_ratio,
            &effective_framing,
            world_grounding.as_deref(),
            (!ordered_caption_prompt.is_empty()).then_some(ordered_caption_prompt.as_str()),
        );
        let fallback_model = if highspeed {
            MODEL_HIGHSPEED
        } else {
            MODEL_STANDARD
        };

        let draw_uuid = Uuid::new_v4().simple().to_string();
        let draw_id = format!("draw_{}", draw_uuid.get(..12).unwrap_or(&draw_uuid));

        // Primary path (v19): delegate image generation to host ProviderHub (`plugin.image_gen` slot)
        // so API keys, proxy policies, and SSRF checks stay strictly inside the Rust host.
        let host_img_req = PluginImageGenRequest {
            prompt: composed_prompt.clone(),
            aspect_ratio: aspect_ratio.clone(),
            area: area.clone(),
            highspeed,
            reference_data_uris: ref_uris.clone(),
            contains_private_data: false,
        };
        let (image_bytes, used_model, revised, size) = match host.image_generate(
            PLUGIN_ID,
            &host_img_req,
            now_ms,
        ) {
            Ok(res) => (res.image_bytes, res.model, res.revised_prompt, res.size),
            Err(PluginError::NotSupported(_)) => {
                // Legacy fallback: read API key from configured env var (kept for standalone plugin tests).
                let api_key = std::env::var(settings.api_key_env.trim())
                    .ok()
                    .map(|s| s.trim().to_owned())
                    .filter(|s| !s.is_empty());
                let Some(api_key) = api_key else {
                    self.record_drawing(
                        &draw_id,
                        conversation,
                        actor,
                        &composed_prompt,
                        &scene_text,
                        "",
                        fallback_model,
                        &area,
                        &aspect_ratio,
                        "",
                        "",
                        "",
                        "disabled",
                        "api_key_missing",
                        false,
                        now_ms,
                    );
                    return Err(PluginError::Forbidden(format!(
                        "drawing disabled: plugin.image_gen slot is unconfigured and env {} is not set",
                        settings.api_key_env
                    )));
                };

                let mut payload = json!({
                    "model": fallback_model,
                    "prompt": composed_prompt,
                    "aspect_ratio": aspect_ratio,
                    "area": area,
                    "n": 1,
                    "response_format": "url",
                });
                let target_url = if used_reference {
                    let imgs: Vec<Value> = ref_uris
                        .into_iter()
                        .map(|uri| json!({ "image_url": uri }))
                        .collect();
                    if let Some(obj) = payload.as_object_mut() {
                        obj.insert("images".into(), Value::Array(imgs));
                        obj.insert("size".into(), json!("auto"));
                    }
                    settings.effective_edit_url()
                } else {
                    settings.api_url.clone()
                };

                // Single synchronous HTTP call — ZERO automatic retries (non-idempotent paid endpoint).
                let timeout = Duration::from_secs(settings.timeout_secs.clamp(5, 900));
                let client = build_blocking_client(&HttpClientSpec::direct(timeout))
                    .map_err(|e| PluginError::Execution(format!("http client init failed: {e}")))?;

                let resp = match client
                    .post(&target_url)
                    .bearer_auth(&api_key)
                    .json(&payload)
                    .send()
                {
                    Ok(r) => r,
                    Err(e) => {
                        let err_code = if e.is_timeout() {
                            "timeout"
                        } else {
                            "transport_error"
                        };
                        self.record_drawing(
                            &draw_id,
                            conversation,
                            actor,
                            &composed_prompt,
                            &scene_text,
                            "",
                            fallback_model,
                            &area,
                            &aspect_ratio,
                            "",
                            "",
                            "",
                            "failed",
                            err_code,
                            used_reference,
                            now_ms,
                        );
                        return if e.is_timeout() {
                            Err(PluginError::Timeout(
                                "minimax draw request timed out".into(),
                            ))
                        } else {
                            Err(PluginError::Transport(format!(
                                "minimax request failed: {e}"
                            )))
                        };
                    }
                };

                const MAX_DRAW_RESPONSE_BYTES: usize = 16 * 1024 * 1024;
                let status_code = resp.status().as_u16();
                let mut raw_body = Vec::new();
                let read_res = std::io::Read::take(resp, (MAX_DRAW_RESPONSE_BYTES as u64) + 1)
                    .read_to_end(&mut raw_body);
                if read_res.is_err() || raw_body.len() > MAX_DRAW_RESPONSE_BYTES {
                    self.record_drawing(
                        &draw_id,
                        conversation,
                        actor,
                        &composed_prompt,
                        &scene_text,
                        "",
                        fallback_model,
                        &area,
                        &aspect_ratio,
                        "",
                        "",
                        "",
                        "failed",
                        "response_too_large",
                        used_reference,
                        now_ms,
                    );
                    return Err(PluginError::Transport(
                        "minimax response body exceeded safety limit".into(),
                    ));
                }
                let body: Value = serde_json::from_slice(&raw_body).unwrap_or_else(|_| json!({}));
                if status_code >= 400 {
                    let err_code = format!("http_{status_code}");
                    self.record_drawing(
                        &draw_id,
                        conversation,
                        actor,
                        &composed_prompt,
                        &scene_text,
                        "",
                        fallback_model,
                        &area,
                        &aspect_ratio,
                        "",
                        "",
                        "",
                        "failed",
                        &err_code,
                        used_reference,
                        now_ms,
                    );
                    return Err(PluginError::Execution(format!(
                        "minimax api error: {err_code}"
                    )));
                }

                let item = body
                    .get("data")
                    .and_then(Value::as_array)
                    .and_then(|arr| arr.first())
                    .cloned()
                    .unwrap_or_else(|| json!({}));

                if let Some(err_obj) = item.get("error").filter(|v| !v.is_null()) {
                    let msg = err_obj
                        .get("message")
                        .and_then(Value::as_str)
                        .unwrap_or("image_failed");
                    self.record_drawing(
                        &draw_id,
                        conversation,
                        actor,
                        &composed_prompt,
                        &scene_text,
                        "",
                        fallback_model,
                        &area,
                        &aspect_ratio,
                        "",
                        "",
                        "",
                        "failed",
                        msg,
                        used_reference,
                        now_ms,
                    );
                    return Err(PluginError::Execution(format!(
                        "minimax image error: {msg}"
                    )));
                }

                let bytes: Vec<u8> = if let Some(b64) = item
                    .get("b64_json")
                    .and_then(Value::as_str)
                    .filter(|s| !s.trim().is_empty())
                {
                    BASE64.decode(b64.trim()).map_err(|_| {
                        self.record_drawing(
                            &draw_id,
                            conversation,
                            actor,
                            &composed_prompt,
                            &scene_text,
                            "",
                            fallback_model,
                            &area,
                            &aspect_ratio,
                            "",
                            "",
                            "",
                            "failed",
                            "invalid_b64",
                            used_reference,
                            now_ms,
                        );
                        PluginError::Execution("invalid base64 image payload".into())
                    })?
                } else if let Some(url) = item
                    .get("url")
                    .and_then(Value::as_str)
                    .filter(|s| !s.trim().is_empty())
                {
                    download_image_bounded(&client, url).map_err(|err_code| {
                        self.record_drawing(
                            &draw_id,
                            conversation,
                            actor,
                            &composed_prompt,
                            &scene_text,
                            "",
                            fallback_model,
                            &area,
                            &aspect_ratio,
                            "",
                            "",
                            "",
                            "failed",
                            &err_code,
                            used_reference,
                            now_ms,
                        );
                        PluginError::Execution(format!(
                            "download generated image failed: {err_code}"
                        ))
                    })?
                } else {
                    self.record_drawing(
                        &draw_id,
                        conversation,
                        actor,
                        &composed_prompt,
                        &scene_text,
                        "",
                        fallback_model,
                        &area,
                        &aspect_ratio,
                        "",
                        "",
                        "",
                        "failed",
                        "no_image_url",
                        used_reference,
                        now_ms,
                    );
                    return Err(PluginError::Execution(
                        "minimax response missing image url".into(),
                    ));
                };

                let rev = item
                    .get("revised_prompt")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let sz = item
                    .get("size")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                (bytes, fallback_model.to_owned(), rev, sz)
            }
            Err(err) => {
                let err_code = match &err {
                    PluginError::Timeout(_) => "timeout",
                    PluginError::Forbidden(_) => "forbidden",
                    PluginError::Transport(_) => "transport_error",
                    _ => "host_image_gen_error",
                };
                self.record_drawing(
                    &draw_id,
                    conversation,
                    actor,
                    &composed_prompt,
                    &scene_text,
                    "",
                    fallback_model,
                    &area,
                    &aspect_ratio,
                    "",
                    "",
                    "",
                    "failed",
                    err_code,
                    used_reference,
                    now_ms,
                );
                return Err(err);
            }
        };

        let Some(img_fmt) = sniff_image_format(&image_bytes) else {
            self.record_drawing(
                &draw_id,
                conversation,
                actor,
                &composed_prompt,
                &scene_text,
                "",
                &used_model,
                &area,
                &aspect_ratio,
                "",
                "",
                "",
                "failed",
                "not_image",
                used_reference,
                now_ms,
            );
            return Err(PluginError::Execution(
                "downloaded payload is not a valid image".into(),
            ));
        };

        let drawings_dir = data_dir.join("drawings");
        ensure_private_dir(&drawings_dir)?;
        let out_path = drawings_dir.join(format!("{draw_id}.{}", img_fmt.ext()));
        fs::write(&out_path, &image_bytes)
            .map_err(|e| PluginError::Execution(format!("write drawing file failed: {e}")))?;
        secure_file(&out_path);
        let out_path_str = out_path.to_string_lossy().into_owned();

        self.record_drawing(
            &draw_id,
            conversation,
            actor,
            &composed_prompt,
            &scene_text,
            &revised,
            &used_model,
            &area,
            &aspect_ratio,
            &size,
            img_fmt.ext(),
            &out_path_str,
            "ready",
            "",
            used_reference,
            now_ms,
        );

        Ok(DrawExecutionOutcome {
            draw_id,
            local_path: out_path_str,
            mime: img_fmt.mime().to_owned(),
            model: used_model,
            used_reference,
            aspect_ratio,
            area,
            scene_text,
        })
    }

    fn recent_history(&self, limit: usize) -> Result<Vec<String>, PluginError> {
        let cap = i64::try_from(limit.clamp(1, 20)).unwrap_or(8);
        self.with_db(|conn| {
            let mut stmt = conn
                .prepare(
                    "SELECT draw_id, status, model, aspect_ratio, used_reference, error, scene_text
                     FROM drawings
                     ORDER BY created_at DESC
                     LIMIT ?1",
                )
                .map_err(db_err)?;
            let rows = stmt
                .query_map(params![cap], |r| {
                    let id: String = r.get(0)?;
                    let st: String = r.get(1)?;
                    let model: String = r.get(2)?;
                    let ratio: String = r.get(3)?;
                    let used_ref: i64 = r.get(4)?;
                    let err: String = r.get(5)?;
                    let scene: String = r.get(6)?;
                    let brief: String = scene.chars().take(30).collect();
                    let extra = if err.is_empty() {
                        if used_ref != 0 { "ref" } else { "gen" }.to_owned()
                    } else {
                        format!("err={err}")
                    };
                    Ok(format!("- {id} [{st}] {model} {ratio} ({extra}) {brief}"))
                })
                .map_err(db_err)?;
            let mut out = Vec::new();
            for row in rows {
                out.push(row.map_err(db_err)?);
            }
            Ok(out)
        })
    }
}

impl NativePlugin for DrawPlugin {
    fn manifest(&self) -> PluginManifest {
        PluginManifest {
            id: PLUGIN_ID.into(),
            version: "0.1.0".into(),
            display_name: "绘画生成（Native · MiniMax H3）".into(),
            description: "100% 人格中性纯 Rust MiniMax H3-Image 文生图与参考图编辑插件".into(),
            requires_feature: None,
        }
    }

    fn init(&self, settings_val: &Value) -> Result<(), PluginError> {
        let parsed: DrawPluginSettings = if settings_val.is_null() {
            DrawPluginSettings::default()
        } else {
            serde_json::from_value(settings_val.clone()).map_err(|e| {
                PluginError::InvalidArgs(format!("invalid plugin-draw settings: {e}"))
            })?
        };
        parsed.validate()?;

        let (profile, profile_base_dir) = if let Some(ref inline) = parsed.profile {
            (inline.clone(), None)
        } else if let Some(path_str) = parsed
            .profile_path
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let p = PathBuf::from(path_str);
            let raw = fs::read_to_string(&p)
                .map_err(|e| PluginError::InvalidArgs(format!("read draw_profile failed: {e}")))?;
            let prof: DrawProfile = toml::from_str(&raw)
                .map_err(|e| PluginError::InvalidArgs(format!("parse draw_profile failed: {e}")))?;
            (prof, p.parent().map(Path::to_path_buf))
        } else {
            (DrawProfile::default(), None)
        };

        let data_dir = parsed
            .data_dir
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| self.default_data_dir.clone());
        let conn = Self::open_db(&data_dir)?;

        {
            let mut st = self.state.write().unwrap_or_else(|e| e.into_inner());
            st.settings = parsed;
            st.profile = profile;
            st.profile_base_dir = profile_base_dir;
            st.data_dir = data_dir;
        }
        let mut cg = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        *cg = Some(conn);
        Ok(())
    }

    fn shutdown(&self) -> Result<(), PluginError> {
        let mut cg = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        *cg = None;
        Ok(())
    }

    fn health(&self) -> PluginHealth {
        PluginHealth::healthy()
    }

    fn tools(&self) -> Vec<ToolSpec> {
        vec![ToolSpec {
            name: "draw_image".into(),
            description: "根据场景描述生成一张插画（MiniMax H3-Image，支持外置画风配置与参考图编辑，不自动重试）".into(),
            parameters: json!({
                "type": "object",
                "required": ["scene"],
                "properties": {
                    "scene": { "type": "string", "description": "中文自然语言场景描述（包含动作、环境、时间与情绪）" },
                    "place": { "type": "string", "description": "可选：地点提示" },
                    "mood": { "type": "string", "description": "可选：情绪提示" },
                    "aspect_ratio": { "type": "string", "enum": ["3:4", "16:9", "1:1", "4:3", "9:16"] },
                    "area": { "type": "string", "enum": ["1K", "2K", "4K"] },
                    "highspeed": { "type": "boolean", "description": "是否使用 Highspeed 模型" },
                    "framing": { "type": "string", "enum": ["auto", "close", "full"] },
                    "use_reference": { "type": "boolean", "description": "是否启用外置参考图编辑" },
                    "use_subllm": { "type": "boolean", "description": "是否调用宿主场景补全器" }
                }
            }),
            side_effect: SideEffectClass::ExternalWrite,
            allow_private_input: false,
            requires_feature: None,
            mcp_server: Some(PLUGIN_ID.into()),
        }]
    }

    fn call_tool(
        &self,
        host: &dyn PluginHost,
        req: &PluginToolCallRequest,
    ) -> Result<PluginToolCallResponse, PluginError> {
        if req.tool_name != "draw_image" {
            return Err(PluginError::NotSupported(format!(
                "unknown plugin-draw tool: {}",
                req.tool_name
            )));
        }
        let args = &req.arguments;
        let scene = args
            .get("scene")
            .and_then(Value::as_str)
            .ok_or_else(|| PluginError::InvalidArgs("missing scene".into()))?;
        let place = args.get("place").and_then(Value::as_str);
        let mood = args.get("mood").and_then(Value::as_str);
        let ratio = args.get("aspect_ratio").and_then(Value::as_str);
        let area = args.get("area").and_then(Value::as_str);
        let highspeed = args
            .get("highspeed")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let framing = args
            .get("framing")
            .and_then(Value::as_str)
            .unwrap_or("auto");
        let use_reference = args.get("use_reference").and_then(Value::as_bool);
        let use_subllm = args.get("use_subllm").and_then(Value::as_bool);

        let outcome = self.execute_draw(
            host,
            &req.conversation,
            &req.actor,
            req.is_owner,
            req.now_ms,
            req.tz_offset_ms,
            scene,
            place,
            mood,
            ratio,
            area,
            highspeed,
            framing,
            use_reference,
            use_subllm,
        )?;

        let mode_label = if outcome.used_reference {
            "参考图编辑"
        } else {
            "文生图"
        };
        let text = format!(
            "画好了（{}，{}，{}，{}，{}）。",
            outcome.draw_id, outcome.model, mode_label, outcome.aspect_ratio, outcome.area
        );
        Ok(PluginToolCallResponse {
            is_error: false,
            text: text.clone(),
            disclosable_facts: vec![PluginToolFact {
                text,
                url: None,
                label: Some(PLUGIN_ID.into()),
            }],
            outbound_segments: vec![OutboundSegment::Image {
                local_path: outcome.local_path,
                mime: outcome.mime,
                alt_text: Some(outcome.scene_text.chars().take(40).collect()),
            }],
            result_hosts: Vec::new(),
        })
    }

    fn commands(&self) -> Vec<PluginCommandSpec> {
        vec![
            PluginCommandSpec {
                name: "/画图".into(),
                aliases: vec!["/draw".into(), "/画画".into()],
                description:
                    "生成插画：/画图 [--ratio 16:9] [--fast] [--noref] [--close] <场景描述>".into(),
                owner_only: false,
                private_only: false,
                group_only: false,
                requires_feature: None,
            },
            PluginCommandSpec {
                name: "/画图历史".into(),
                aliases: vec!["/draw-history".into()],
                description: "查看最近画图记录与状态".into(),
                owner_only: true,
                private_only: false,
                group_only: false,
                requires_feature: None,
            },
        ]
    }

    fn handle_command(
        &self,
        host: &dyn PluginHost,
        req: &PluginCommandRequest,
    ) -> Result<PluginCommandResponse, PluginError> {
        if req.command == "/画图历史" {
            let lines = self.recent_history(10)?;
            if lines.is_empty() {
                return Ok(PluginCommandResponse::text("还没有画图记录。"));
            }
            return Ok(PluginCommandResponse::text(format!(
                "最近画图记录：\n{}",
                lines.join("\n")
            )));
        }

        let mut ratio: Option<String> = None;
        let mut highspeed = false;
        let mut use_ref: Option<bool> = None;
        let mut framing = "auto";
        let mut scene_parts = Vec::new();
        let tokens: Vec<&str> = req.args.split_whitespace().collect();
        let mut idx = 0usize;
        while let Some(&tok) = tokens.get(idx) {
            match tok {
                "--ratio" => {
                    if let Some(&val) = tokens.get(idx + 1) {
                        ratio = Some(val.to_owned());
                        idx += 2;
                    } else {
                        scene_parts.push(tok);
                        idx += 1;
                    }
                }
                "--fast" => {
                    highspeed = true;
                    idx += 1;
                }
                "--noref" => {
                    use_ref = Some(false);
                    idx += 1;
                }
                "--close" => {
                    framing = "close";
                    idx += 1;
                }
                "--full" => {
                    framing = "full";
                    idx += 1;
                }
                other => {
                    scene_parts.push(other);
                    idx += 1;
                }
            }
        }
        let scene = scene_parts.join(" ");
        if scene.trim().is_empty() {
            return Ok(PluginCommandResponse::text(
                "用法：/画图 [--ratio 3:4|16:9|1:1] [--fast] [--noref] [--close] <场景描述>",
            ));
        }

        let outcome = self.execute_draw(
            host,
            &req.conversation,
            &req.actor,
            req.is_owner,
            req.now_ms,
            req.tz_offset_ms,
            &scene,
            None,
            None,
            ratio.as_deref(),
            None,
            highspeed,
            framing,
            use_ref,
            None,
        )?;
        Ok(PluginCommandResponse::segments(vec![
            OutboundSegment::Image {
                local_path: outcome.local_path,
                mime: outcome.mime,
                alt_text: Some(outcome.draw_id),
            },
        ]))
    }
}

fn collapse_whitespace(raw: &str) -> String {
    raw.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn normalize_aspect_ratio(raw: &str) -> String {
    match raw.trim() {
        "16:9" => "16:9".into(),
        "1:1" => "1:1".into(),
        "4:3" => "4:3".into(),
        "9:16" => "9:16".into(),
        _ => "3:4".into(),
    }
}

fn normalize_area(raw: &str) -> String {
    match raw.trim().to_ascii_uppercase().as_str() {
        "1K" => "1K".into(),
        "4K" => "4K".into(),
        _ => "2K".into(),
    }
}

pub fn validate_scene_terms(profile: &DrawProfile, scene_text: &str) -> Result<(), PluginError> {
    for term in &profile.forbidden_terms {
        let t = term.trim();
        if !t.is_empty() && scene_text.contains(t) {
            return Err(PluginError::InvalidArgs(format!("forbidden:{t}")));
        }
    }
    for term in &profile.meta_forbidden_terms {
        let t = term.trim();
        if !t.is_empty() && scene_text.contains(t) {
            return Err(PluginError::InvalidArgs(format!("meta:{t}")));
        }
    }
    Ok(())
}

pub fn ensure_clothing(profile: &DrawProfile, scene_text: &str) -> String {
    let trimmed = scene_text.trim();
    const CLOTHING_MARKERS: &[&str] = &[
        "穿",
        "衣",
        "裙",
        "睡衣",
        "外套",
        "衬衫",
        "毛衣",
        "家居服",
        "卫衣",
        "裤",
    ];
    if CLOTHING_MARKERS.iter().any(|m| trimmed.contains(m)) {
        return trimmed.to_owned();
    }
    const BED_MARKERS: &[&str] = &["床", "被窝", "睡", "躺", "枕头"];
    let base = trimmed.trim_end_matches('。');
    if BED_MARKERS.iter().any(|m| trimmed.contains(m)) {
        format!("{base}，穿着{}。", profile.default_clothing_bed)
    } else {
        format!("{base}，穿着{}。", profile.default_clothing_general)
    }
}

pub fn compose_prompt(
    profile: &DrawProfile,
    scene_text: &str,
    ratio: &str,
    framing: &str,
) -> String {
    compose_prompt_with_grounding(profile, scene_text, ratio, framing, None, None)
}

pub fn compose_prompt_with_grounding(
    profile: &DrawProfile,
    scene_text: &str,
    ratio: &str,
    framing: &str,
    world_grounding: Option<&str>,
    ordered_caption_prompt: Option<&str>,
) -> String {
    let ratio_note = match ratio {
        "3:4" => "竖构图 3:4".to_owned(),
        "16:9" => "横构图 16:9".to_owned(),
        "1:1" => "方构图 1:1".to_owned(),
        other => format!("构图 {other}"),
    };
    let bed_scene = ["床", "被窝", "睡", "躺", "枕头"]
        .iter()
        .any(|m| scene_text.contains(m));
    let framing_line = if framing == "close" {
        "构图：头肩到半身近景，面部清晰，人物为主体，浅景深。"
    } else if framing == "full" {
        "构图：全身到环境景别，人物姿态与环境空间关系自然舒展，面部清晰。"
    } else if bed_scene {
        "构图：半身/中景，人物在床上，手和道具关系清楚，面部清晰，浅景深。"
    } else {
        "构图：按场景自然决定景别，人物出现时面部清晰，不额外添加未提及的固定道具，浅景深。"
    };
    let mut negatives = profile.negatives.join("；");
    if ["被子", "被窝", "衣物", "衣服", "裙"]
        .iter()
        .any(|m| scene_text.contains(m))
    {
        if !negatives.is_empty() {
            negatives.push('；');
        }
        negatives.push_str("不要手或手臂穿过布料，不要物体互相穿模");
    }
    let mut parts = vec![
        format!("画风：{} 画面比例：{}。", profile.style.trim(), ratio_note),
        format!("角色设定：{}", profile.identity.trim()),
    ];
    if let Some(captions) = ordered_caption_prompt
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        parts.push(captions.to_owned());
    }
    parts.push(format!("场景：{scene_text}"));
    if let Some(wg) = world_grounding.map(str::trim).filter(|s| !s.is_empty()) {
        parts.push(format!("环境与当下状态接地：{wg}。"));
    }
    parts.push(framing_line.to_owned());
    parts.push(
        "手部与肢体：五指完整、手腕和前臂方向明确；明确手、衣物与道具的前后遮挡关系。".into(),
    );
    parts.push("光线：按场景描述的时间、光源和明暗自然布光。".into());
    parts.push(format!("排除：{negatives}。"));
    parts.join("\n\n")
}

fn load_reference_data_uris(paths: &[String], base_dir: Option<&Path>) -> Vec<String> {
    let mut out = Vec::new();
    for raw in paths {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        let p = Path::new(trimmed);
        let resolved = if p.is_absolute() {
            p.to_path_buf()
        } else if let Some(base) = base_dir {
            base.join(p)
        } else {
            p.to_path_buf()
        };
        let Ok(bytes) = fs::read(&resolved) else {
            continue;
        };
        if bytes.is_empty() || bytes.len() > MAX_REFERENCE_BYTES {
            continue;
        }
        let Some(fmt) = sniff_image_format(&bytes) else {
            continue;
        };
        out.push(format!(
            "data:{};base64,{}",
            fmt.mime(),
            BASE64.encode(&bytes)
        ));
    }
    out
}

fn download_image_bounded(client: &Client, url: &str) -> Result<Vec<u8>, String> {
    if !(url.starts_with("https://")
        || url.starts_with("http://127.0.0.1")
        || url.starts_with("http://[::1]"))
    {
        return Err("unsafe_download_url".into());
    }
    let resp = client
        .get(url)
        .header("User-Agent", "SilianDraw/0.1")
        .send()
        .map_err(|_| "download_failed".to_owned())?;
    if !resp.status().is_success() {
        return Err(format!("download_http_{}", resp.status().as_u16()));
    }
    let mut buf = Vec::new();
    let mut limited = resp.take((MAX_DOWNLOAD_BYTES + 1) as u64);
    limited
        .read_to_end(&mut buf)
        .map_err(|_| "download_read_failed".to_owned())?;
    if buf.len() > MAX_DOWNLOAD_BYTES {
        return Err("image_too_large".into());
    }
    Ok(buf)
}

fn ensure_private_dir(path: &Path) -> Result<(), PluginError> {
    fs::create_dir_all(path)
        .map_err(|e| PluginError::Execution(format!("create dir failed: {e}")))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o700));
    }
    Ok(())
}

fn secure_file(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
    }
}

fn db_err(e: rusqlite::Error) -> PluginError {
    PluginError::Execution(format!("drawings.db error: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prompt_composer_and_clothing_safeguard_are_persona_neutral() {
        let prof = DrawProfile {
            profile_id: "sample".into(),
            label: "Sample".into(),
            identity: "短发、暖色围巾，面部特征以参考图为准。".into(),
            style: "柔和手绘水彩插画。".into(),
            forbidden_terms: vec!["违禁词样例".into()],
            ..DrawProfile::default()
        };
        assert!(validate_scene_terms(&prof, "包含违禁词样例的画面").is_err());
        assert!(validate_scene_terms(&prof, "假如平行时间线").is_err());
        let clothed = ensure_clothing(&prof, "深夜在窗边看雨");
        assert!(clothed.contains(&prof.default_clothing_general));
        let bed = ensure_clothing(&prof, "躺在被窝里听歌");
        assert!(bed.contains(&prof.default_clothing_bed));
        let prompt = compose_prompt(&prof, &clothed, "16:9", "auto");
        assert!(prompt.contains("横构图 16:9"));
        assert!(prompt.contains("柔和手绘水彩插画"));

        let grounded = compose_prompt_with_grounding(
            &prof,
            &clothed,
            "3:4",
            "close",
            Some("当前地点：城东书屋（室内）；当前光线：夜间室内暖灯"),
            Some("参考图对应关系：图1是脸部表情表；图2是居家披发三视图。"),
        );
        assert!(grounded.contains("参考图对应关系：图1是脸部表情表"));
        assert!(grounded.contains("环境与当下状态接地：当前地点：城东书屋（室内）"));
    }

    #[test]
    fn m3_p1_draw_daily_quota_resets_at_local_midnight_not_utc_midnight() {
        let dir = std::env::temp_dir().join(format!("silian-draw-tz-{}", Uuid::new_v4()));
        let plugin = DrawPlugin::new(dir.clone());
        plugin
            .init(&json!({
                "data_dir": dir.to_string_lossy(),
                "daily_limit": 1,
                "cooldown_ms": 0,
            }))
            .unwrap();

        let tz_sh = silian_world::SHANGHAI_OFFSET_MS;
        // 2026-11-25 23:30:00+08:00 (UTC 15:30Z)
        let t_prev: i64 = 1_795_620_600_000;
        // 2026-11-26 00:10:00+08:00 (UTC 16:10Z)
        let t_today_early: i64 = 1_795_623_000_000;
        // 2026-11-26 00:30:00+08:00 (UTC 16:30Z)
        let t_today_check: i64 = 1_795_624_200_000;

        plugin.record_drawing(
            "d-prev",
            "conv-1",
            "u-1",
            "p",
            "s",
            "",
            "m",
            "2K",
            "3:4",
            "",
            "png",
            "/tmp/a.png",
            "ready",
            "",
            false,
            t_prev,
        );

        // At 00:30+08 (same UTC day 16:30Z, NEW local day!), yesterday's 23:30+08 draw MUST NOT block quota.
        assert!(
            plugin
                .check_quota_and_cooldown("conv-1", t_today_check, tz_sh)
                .is_ok()
        );
        // Under UTC+0, both 15:30Z and 16:30Z are the SAME day -> MUST block quota!
        assert!(
            plugin
                .check_quota_and_cooldown("conv-1", t_today_check, 0)
                .is_err()
        );

        // A draw at 00:10+08 DOES count toward today's quota at 00:30+08.
        plugin.record_drawing(
            "d-today",
            "conv-1",
            "u-1",
            "p",
            "s",
            "",
            "m",
            "2K",
            "3:4",
            "",
            "png",
            "/tmp/b.png",
            "ready",
            "",
            false,
            t_today_early,
        );
        assert!(
            plugin
                .check_quota_and_cooldown("conv-1", t_today_check, tz_sh)
                .is_err()
        );

        let _ = fs::remove_dir_all(&dir);
    }
}
