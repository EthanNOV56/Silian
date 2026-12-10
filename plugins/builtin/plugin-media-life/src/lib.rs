//! Pure-Rust persona-neutral native plugin `plugin-media-life`.
//!
//! Compliance & Terms-of-Service posture:
//! - Fetches user-supplied public page metadata in guest-first mode, stops immediately on
//!   anti-bot/verification challenges (no CAPTCHA/challenge bypass), and expects operators
//!   to respect upstream platform Terms of Service.
//!
//! Architecture:
//! - Guest-first public/mobile-H5 media ingestion (Bilibili, NetEase Cloud Music, Xiaohongshu,
//!   and generic OpenGraph web pages) plus app-friendly structured direct ingest (`MediaIngestPayload`)
//!   and an optional private/loopback isolated collector slot (`external_resolver_url`).
//! - Zero server-side login/QR scraping by default; opt-in legacy read-only `cookie_file`
//!   (`allow_legacy_cookie_file = true`) with full token-level secret scrubbing.
//! - Anti-ban HTTP guard: per-platform rate limit, positive/negative cache, circuit breaker
//!   cooldown on 403/412/461/471/captcha/-352, zero auto-retries, and strict SSRF guard.
//! - Full-track NetEase audio listening, Bilibili short-video direct `video_url` (with keyframe &
//!   pure-Rust `image` crate `videoshot` sprite fallbacks), Xiaohongshu multi-image vision Pass A,
//!   and Pass B structural alignment with `content_hash` caching in independent SQLite WAL `media_life.db`.

pub mod http_guard;
pub mod media_proc;
pub mod parser;
pub mod pipeline;
pub mod sources;
pub mod store;
pub mod types;

use crate::{
    http_guard::{
        AntiBanHttpClient, decrypt_credential, encrypt_credential, load_legacy_cookies,
        parse_netease_cookie_input, resolve_netease_cookie, scrub_secrets,
    },
    media_proc::has_ffmpeg,
    parser::{
        effective_now_ms, epoch_ms_to_iso_utc, format_clock, format_media_time_tag,
        parse_media_reference_with_expander, parse_media_timestamp_ms, truncate_chars,
    },
    pipeline::{
        AnnotateOptions, HostLlmBackend, LlmBackend, annotate_item_with_backend, read_env_trimmed,
    },
    sources::{FetchContext, fetch_upstream_media, search_netease},
    store::MediaLifeStore,
    types::{
        MediaAnnotationRecord, MediaIngestPayload, MediaItemRecord, MediaLifeSettings,
        MediaSourceKind, NeteaseSearchHit,
    },
};
use serde_json::{Value, json};
use silian_plugin_api::{
    NativePlugin, PluginCommandRequest, PluginCommandResponse, PluginCommandSpec,
    PluginContextHookRequest, PluginContextHookResponse, PluginError, PluginHealth, PluginHost,
    PluginManifest, PluginToolCallRequest, PluginToolCallResponse, PluginToolFact,
};
use silian_protocol::{SideEffectClass, ToolSpec};
use std::{
    path::PathBuf,
    sync::{Arc, RwLock},
};

pub use types::{PLUGIN_ID, PLUGIN_VERSION, PROMPT_VERSION};

struct PluginInner {
    data_dir: PathBuf,
    settings: MediaLifeSettings,
    http: Arc<AntiBanHttpClient>,
    store: Arc<MediaLifeStore>,
}

impl PluginInner {
    /// Resolve effective platform cookies:
    /// - Bilibili & Xiaohongshu stay 100% guest-only unless `allow_legacy_cookie_file = true`.
    /// - NetEase Cloud Music supports dedicated zero-disk-scan VIP credentials
    ///   (encrypted DB binding / `cookies.txt` / `cookies.json` / `SILIAN_NETEASE_COOKIE`).
    fn effective_cookies(&self) -> (std::collections::BTreeMap<String, String>, &'static str) {
        let mut cookies = load_legacy_cookies(
            self.settings.allow_legacy_cookie_file,
            &self.settings.cookie_file,
        );
        let encrypted_db_cookie = self
            .store
            .get_credential("netease")
            .ok()
            .flatten()
            .and_then(|env| {
                decrypt_credential(&self.data_dir, &self.settings.credential_key_env, &env).ok()
            });
        let legacy_ne = cookies.get("netease").cloned();
        let (ne_cookie, ne_source) =
            resolve_netease_cookie(&self.settings, encrypted_db_cookie, legacy_ne.as_deref());
        if !ne_cookie.is_empty() {
            cookies.insert("netease".into(), ne_cookie);
        }
        (cookies, ne_source)
    }
}

/// Pure-Rust native `plugin-media-life` implementation.
pub struct MediaLifePlugin {
    default_data_dir: PathBuf,
    inner: RwLock<Option<Arc<PluginInner>>>,
}

impl MediaLifePlugin {
    pub fn new(default_data_dir: PathBuf) -> Self {
        Self {
            default_data_dir,
            inner: RwLock::new(None),
        }
    }

    fn require_inner(&self) -> Result<Arc<PluginInner>, PluginError> {
        let g = self.inner.read().unwrap_or_else(|e| e.into_inner());
        g.clone()
            .ok_or_else(|| PluginError::Execution("plugin-media-life not initialized".into()))
    }

    /// Direct domain entry point for inspecting/ingesting a media item (reusable without `PluginHost`).
    pub fn inspect_payload(
        &self,
        payload: &MediaIngestPayload,
        now_ms: i64,
    ) -> Result<(MediaItemRecord, bool), PluginError> {
        let inner = self.require_inner()?;
        let (cookies, _) = inner.effective_cookies();
        let extra_secrets = vec![
            read_env_trimmed(&inner.settings.audio_api_key_env),
            read_env_trimmed(&inner.settings.video_api_key_env),
        ];

        let meta = if payload.should_skip_upstream() {
            types::ParsedMedia {
                title: payload.title_override.trim().to_owned(),
                creator: payload.creator_override.trim().to_owned(),
                duration_seconds: payload.duration_seconds_override.unwrap_or(0),
                transcript: payload.transcript_override.trim().to_owned(),
                segments: Vec::new(),
                mode: "client_ingest".into(),
                url: payload.orig_url.trim().to_owned(),
                cover_url: payload.cover_url_override.trim().to_owned(),
                media_url: payload.media_url_override.trim().to_owned(),
                image_urls: payload.image_urls_override.clone(),
                audio_coverage: if payload.source == "netease"
                    && !payload.media_url_override.trim().is_empty()
                {
                    "full".into()
                } else {
                    String::new()
                },
                fetch_status: "ok_client_ingest".into(),
                fetched: false,
            }
        } else {
            let fetch_ctx = FetchContext {
                http: &inner.http,
                settings: &inner.settings,
                cookies: &cookies,
            };
            let hint = if !payload.share_title_hint.is_empty()
                && !payload.share_text_hint.is_empty()
                && payload.share_title_hint != payload.share_text_hint
            {
                format!("{}\n{}", payload.share_title_hint, payload.share_text_hint)
            } else if !payload.share_title_hint.is_empty() {
                payload.share_title_hint.clone()
            } else {
                payload.share_text_hint.clone()
            };
            fetch_upstream_media(
                &fetch_ctx,
                &payload.source,
                &payload.item_id,
                &payload.orig_url,
                &hint,
            )
        };

        let raw_title = if !payload.title_override.trim().is_empty() {
            payload.title_override.trim().to_owned()
        } else if !meta.title.trim().is_empty() {
            meta.title.clone()
        } else if !payload.share_title_hint.trim().is_empty() {
            payload.share_title_hint.trim().to_owned()
        } else {
            format!("{}:{}", payload.source, payload.item_id)
        };
        let title = truncate_chars(&scrub_secrets(&raw_title, &cookies, &extra_secrets), 200);
        let creator = truncate_chars(
            &scrub_secrets(
                if !payload.creator_override.trim().is_empty() {
                    payload.creator_override.trim()
                } else {
                    &meta.creator
                },
                &cookies,
                &extra_secrets,
            ),
            120,
        );
        let transcript = truncate_chars(
            &scrub_secrets(
                if !payload.transcript_override.trim().is_empty() {
                    payload.transcript_override.trim()
                } else {
                    &meta.transcript
                },
                &cookies,
                &extra_secrets,
            ),
            4000,
        );
        let duration_seconds = payload
            .duration_seconds_override
            .unwrap_or(meta.duration_seconds);
        let bounded_segs: Vec<_> = meta.segments.into_iter().take(400).collect();
        let segments_json = scrub_secrets(
            &serde_json::to_string(&bounded_segs).unwrap_or_else(|_| "[]".into()),
            &cookies,
            &extra_secrets,
        );
        let url = scrub_secrets(
            if !meta.url.trim().is_empty() {
                &meta.url
            } else {
                &payload.orig_url
            },
            &cookies,
            &extra_secrets,
        );
        let cover_url = scrub_secrets(
            if !payload.cover_url_override.trim().is_empty() {
                payload.cover_url_override.trim()
            } else {
                &meta.cover_url
            },
            &cookies,
            &extra_secrets,
        );
        let media_url = scrub_secrets(
            if !payload.media_url_override.trim().is_empty() {
                payload.media_url_override.trim()
            } else {
                &meta.media_url
            },
            &cookies,
            &extra_secrets,
        );
        let final_images: Vec<String> = if !payload.image_urls_override.is_empty() {
            payload.image_urls_override.clone()
        } else {
            meta.image_urls
        }
        .into_iter()
        .take(inner.settings.max_note_images.clamp(1, 6))
        .map(|u| scrub_secrets(&u, &cookies, &extra_secrets))
        .collect();
        let images_json = serde_json::to_string(&final_images).unwrap_or_else(|_| "[]".into());
        let kind = MediaSourceKind::parse(&payload.source)
            .map_or("web", |k| k.media_kind())
            .to_owned();
        let updated_at = epoch_ms_to_iso_utc(effective_now_ms(now_ms));

        let rec = MediaItemRecord {
            source: payload.source.clone(),
            item_id: payload.item_id.clone(),
            kind,
            title,
            creator,
            duration_seconds,
            transcript,
            segments_json,
            mode: meta.mode,
            url,
            cover_url,
            media_url,
            images_json,
            audio_coverage: meta.audio_coverage,
            fetch_status: meta.fetch_status,
            updated_at,
        };
        inner.store.upsert_item(&rec)?;
        Ok((rec, meta.fetched))
    }

    /// Direct domain entry point for parsing any URL/share text/card and inspecting it.
    pub fn inspect_reference_str(
        &self,
        raw_ref: &str,
        now_ms: i64,
    ) -> Result<(MediaItemRecord, bool), PluginError> {
        let inner = self.require_inner()?;
        let parsed = parse_media_reference_with_expander(raw_ref, |u| inner.http.expand_short_url(u))
            .ok_or_else(|| {
                PluginError::InvalidArgs(
                    "无法识别媒体来源或 ID（支持 B站 BV/av/b23.tv、网易云/163cn.tv、小红书/xhslink 或通用网页链接）。".into(),
                )
            })?;
        let payload = MediaIngestPayload {
            source: parsed.source,
            item_id: parsed.item_id,
            orig_url: parsed.resolved_url,
            share_title_hint: parsed.share_title_hint,
            share_text_hint: parsed.share_text_hint,
            ..MediaIngestPayload::default()
        };
        self.inspect_payload(&payload, now_ms)
    }

    /// Direct domain entry point for two-pass annotation using any `LlmBackend`
    /// (works both inside Silian via `HostLlmBackend` and standalone via `DirectOpenAiBackend`).
    pub fn annotate_with_backend(
        &self,
        source: &str,
        item_id: &str,
        backend: &dyn LlmBackend,
        host_opt: Option<&dyn PluginHost>,
        opts: &AnnotateOptions<'_>,
    ) -> Result<(MediaAnnotationRecord, bool), PluginError> {
        let inner = self.require_inner()?;
        let item = match inner.store.get_item(source, item_id)? {
            Some(existing) => existing,
            None => {
                let payload = MediaIngestPayload {
                    source: source.to_owned(),
                    item_id: item_id.to_owned(),
                    media_url_override: opts.media_url.to_owned(),
                    ..MediaIngestPayload::default()
                };
                self.inspect_payload(&payload, opts.now_ms)?.0
            }
        };
        let (cookies, _) = inner.effective_cookies();
        annotate_item_with_backend(
            &inner.store,
            &inner.http,
            &inner.settings,
            &cookies,
            &item,
            backend,
            host_opt.map(|h| (PLUGIN_ID, h)),
            opts,
        )
    }

    pub fn search_netease_songs(
        &self,
        query: &str,
        limit: usize,
    ) -> Result<Vec<NeteaseSearchHit>, PluginError> {
        let inner = self.require_inner()?;
        let (cookies, _) = inner.effective_cookies();
        let ctx = FetchContext {
            http: &inner.http,
            settings: &inner.settings,
            cookies: &cookies,
        };
        Ok(search_netease(&ctx, query, limit))
    }

    fn execute_tool_inner(
        &self,
        host: &dyn PluginHost,
        tool_name: &str,
        arguments: &Value,
        now_ms: i64,
        tz_offset_ms: i64,
    ) -> Result<PluginToolCallResponse, PluginError> {
        let inner = self.require_inner()?;
        let arg_str = |k: &str| -> String {
            arguments
                .get(k)
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_owned()
        };

        match tool_name {
            "media_inspect" => {
                let mut source = arg_str("source").to_ascii_lowercase();
                let mut item_id = arg_str("item_id");
                let raw_ref = arg_str("url_or_ref");
                let mut resolved_url = String::new();
                let mut share_title_hint = String::new();
                let mut share_text_hint = String::new();

                if !raw_ref.is_empty()
                    && let Some(parsed) = parse_media_reference_with_expander(&raw_ref, |u| {
                        inner.http.expand_short_url(u)
                    })
                {
                    if source.is_empty() {
                        source = parsed.source;
                    }
                    if item_id.is_empty() {
                        item_id = parsed.item_id;
                    }
                    resolved_url = parsed.resolved_url;
                    share_title_hint = parsed.share_title_hint;
                    share_text_hint = parsed.share_text_hint;
                }
                if resolved_url.is_empty()
                    && (raw_ref.starts_with("http://") || raw_ref.starts_with("https://"))
                {
                    resolved_url = raw_ref;
                }
                let Some(norm_kind) = MediaSourceKind::parse(&source) else {
                    return Ok(PluginToolCallResponse {
                        is_error: true,
                        text: "无法识别媒体来源或 ID（支持 B站 BV/av/b23.tv、网易云/163cn.tv、小红书/xhslink 或通用网页链接）。".into(),
                        ..PluginToolCallResponse::default()
                    });
                };
                if item_id.is_empty() {
                    return Ok(PluginToolCallResponse {
                        is_error: true,
                        text: "无法识别媒体来源或 ID（支持 B站 BV/av/b23.tv、网易云/163cn.tv、小红书/xhslink 或通用网页链接）。".into(),
                        ..PluginToolCallResponse::default()
                    });
                }
                let image_urls_override: Vec<String> = arguments
                    .get("image_urls")
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .filter_map(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(str::to_owned)
                            .collect()
                    })
                    .unwrap_or_default();
                let duration_seconds_override = arguments
                    .get("duration_seconds")
                    .and_then(Value::as_u64)
                    .map(|d| d.min(u32::MAX as u64) as u32);
                let direct_only = arguments
                    .get("direct_only")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);

                let payload = MediaIngestPayload {
                    source: norm_kind.as_str().to_owned(),
                    item_id,
                    orig_url: resolved_url,
                    title_override: arg_str("title"),
                    creator_override: arg_str("creator"),
                    transcript_override: arg_str("transcript"),
                    cover_url_override: arg_str("cover_url"),
                    media_url_override: arg_str("media_url"),
                    image_urls_override,
                    duration_seconds_override,
                    share_title_hint,
                    share_text_hint,
                    direct_only,
                };
                let (item, fetched) = self.inspect_payload(&payload, now_ms)?;
                let dur_str = if item.duration_seconds > 0 {
                    format!("，时长 {}", format_clock(item.duration_seconds))
                } else {
                    String::new()
                };
                let src_state = if fetched {
                    "实时抓取"
                } else if item.mode == "client_ingest" {
                    "客户端直投"
                } else {
                    "本地登记"
                };
                let extra_hint = if !item.audio_coverage.is_empty() && item.source == "netease" {
                    format!("，音频：{}", item.audio_coverage)
                } else {
                    String::new()
                };
                let txt = format!(
                    "已记录[{src_state}] [{}] 《{}》（作者：{}{dur_str}{extra_hint}，ID：{}）。",
                    item.source,
                    item.title,
                    if item.creator.is_empty() {
                        "未知"
                    } else {
                        &item.creator
                    },
                    item.item_id
                );
                Ok(PluginToolCallResponse {
                    is_error: false,
                    text: txt.clone(),
                    disclosable_facts: vec![PluginToolFact {
                        text: txt,
                        url: None,
                        label: Some(PLUGIN_ID.into()),
                    }],
                    outbound_segments: Vec::new(),
                    result_hosts: Vec::new(),
                })
            }

            "media_annotate" => {
                let source_raw = arg_str("source");
                let item_id = arg_str("item_id");
                let Some(norm_kind) = MediaSourceKind::parse(&source_raw) else {
                    return Ok(PluginToolCallResponse {
                        is_error: true,
                        text: "source 和 item_id 必填。".into(),
                        ..PluginToolCallResponse::default()
                    });
                };
                if item_id.is_empty() {
                    return Ok(PluginToolCallResponse {
                        is_error: true,
                        text: "source 和 item_id 必填。".into(),
                        ..PluginToolCallResponse::default()
                    });
                }
                let pass_a_hint = arg_str("pass_a_hint");
                let force = arguments
                    .get("force")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let audio_path = arg_str("audio_path");
                let video_path = arg_str("video_path");
                let media_url = arg_str("media_url");
                let share_peer_id = arg_str("share_peer_id");

                let backend = HostLlmBackend {
                    plugin_id: PLUGIN_ID,
                    host,
                    settings: &inner.settings,
                    now_ms,
                };
                let opts = AnnotateOptions {
                    pass_a_hint: &pass_a_hint,
                    force,
                    now_ms,
                    audio_path: &audio_path,
                    video_path: &video_path,
                    media_url: &media_url,
                    share_peer_id: &share_peer_id,
                };
                let (ann, from_cache) = self.annotate_with_backend(
                    norm_kind.as_str(),
                    &item_id,
                    &backend,
                    Some(host),
                    &opts,
                )?;
                let tag = if from_cache {
                    "缓存命中"
                } else {
                    "新生成"
                };
                let share_suffix = if ann.proactive_enqueued {
                    "（已投递主动分享候选）"
                } else {
                    ""
                };
                let txt = format!("[{tag}] {}{share_suffix}", ann.feeling_note);
                Ok(PluginToolCallResponse {
                    is_error: false,
                    text: txt.clone(),
                    disclosable_facts: vec![PluginToolFact {
                        text: txt,
                        url: None,
                        label: Some(format!("media_annotate:{tag}")),
                    }],
                    outbound_segments: Vec::new(),
                    result_hosts: Vec::new(),
                })
            }

            "media_recent" => {
                let limit = arguments
                    .get("limit")
                    .and_then(Value::as_u64)
                    .unwrap_or(5)
                    .clamp(1, 10) as usize;
                let rows = inner.store.list_recent(limit)?;
                if rows.is_empty() {
                    return Ok(PluginToolCallResponse {
                        is_error: false,
                        text: "近期还没有媒体消费记录。".into(),
                        ..PluginToolCallResponse::default()
                    });
                }
                let lines: Vec<String> = rows
                    .into_iter()
                    .map(|r| {
                        let ts_tag = format_media_time_tag(&r.updated_at, now_ms, tz_offset_ms);
                        let prefix = if ts_tag.is_empty() {
                            format!("[{}]", r.source)
                        } else {
                            format!("[{} · {ts_tag}]", r.source)
                        };
                        format!("- {prefix} 《{}》 {}", r.title, r.feeling_note)
                            .trim()
                            .to_owned()
                    })
                    .collect();
                let txt = lines.join("\n");
                Ok(PluginToolCallResponse {
                    is_error: false,
                    text: txt.clone(),
                    disclosable_facts: vec![PluginToolFact {
                        text: txt,
                        url: None,
                        label: Some(PLUGIN_ID.into()),
                    }],
                    outbound_segments: Vec::new(),
                    result_hosts: Vec::new(),
                })
            }

            "media_search" => {
                let query = arg_str("query");
                if query.is_empty() {
                    return Ok(PluginToolCallResponse {
                        is_error: true,
                        text: "搜索关键词不能为空。".into(),
                        ..PluginToolCallResponse::default()
                    });
                }
                let limit = arguments
                    .get("limit")
                    .and_then(Value::as_u64)
                    .unwrap_or(5)
                    .clamp(1, 10) as usize;
                let songs = self.search_netease_songs(&query, limit)?;
                if songs.is_empty() {
                    return Ok(PluginToolCallResponse {
                        is_error: false,
                        text: format!("未在网易云找到与「{query}」相关的曲目。"),
                        ..PluginToolCallResponse::default()
                    });
                }
                let lines: Vec<String> = songs
                    .into_iter()
                    .enumerate()
                    .map(|(idx, s)| {
                        format!(
                            "{}. 《{}》 - {} (netease:{})",
                            idx + 1,
                            s.title,
                            if s.creator.is_empty() {
                                "未知"
                            } else {
                                &s.creator
                            },
                            s.item_id
                        )
                    })
                    .collect();
                let txt = lines.join("\n");
                Ok(PluginToolCallResponse {
                    is_error: false,
                    text: txt.clone(),
                    disclosable_facts: vec![PluginToolFact {
                        text: txt,
                        url: None,
                        label: Some(PLUGIN_ID.into()),
                    }],
                    outbound_segments: Vec::new(),
                    result_hosts: Vec::new(),
                })
            }

            other => Err(PluginError::NotSupported(format!(
                "unknown plugin-media-life tool: {other}"
            ))),
        }
    }
}

impl NativePlugin for MediaLifePlugin {
    fn manifest(&self) -> PluginManifest {
        PluginManifest {
            id: PLUGIN_ID.into(),
            version: PLUGIN_VERSION.into(),
            display_name: "Media Life".into(),
            description:
                "纯 Rust 原生媒体消费与多模态两段式听观感标注插件（免登优先 + 客户端直投）".into(),
            requires_feature: None,
        }
    }

    fn init(&self, settings_val: &Value) -> Result<(), PluginError> {
        let settings: MediaLifeSettings = if settings_val.is_null() {
            MediaLifeSettings::default()
        } else {
            serde_json::from_value(settings_val.clone()).map_err(|e| {
                PluginError::InvalidArgs(format!("invalid plugin-media-life settings: {e}"))
            })?
        };
        if let Some(resolver) = settings
            .external_resolver_url
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            http_guard::validate_external_resolver_url(resolver)
                .map_err(PluginError::InvalidArgs)?;
        }
        let data_dir = settings
            .data_dir
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| self.default_data_dir.clone());
        let http =
            Arc::new(AntiBanHttpClient::from_settings(&settings).map_err(PluginError::Execution)?);
        let store = Arc::new(MediaLifeStore::open(&data_dir)?);
        let mut g = self.inner.write().unwrap_or_else(|e| e.into_inner());
        *g = Some(Arc::new(PluginInner {
            data_dir,
            settings,
            http,
            store,
        }));
        Ok(())
    }

    fn shutdown(&self) -> Result<(), PluginError> {
        let mut g = self.inner.write().unwrap_or_else(|e| e.into_inner());
        *g = None;
        Ok(())
    }

    fn health(&self) -> PluginHealth {
        let Ok(inner) = self.require_inner() else {
            return PluginHealth::unhealthy("not_initialized");
        };
        let (cookies, ne_auth) = inner.effective_cookies();
        let cookie_mode = if !inner.settings.allow_legacy_cookie_file {
            "guest_only".to_owned()
        } else if cookies.is_empty() {
            "legacy_none".to_owned()
        } else {
            format!(
                "legacy({})",
                cookies.keys().cloned().collect::<Vec<_>>().join(",")
            )
        };
        let ffmpeg_state = if has_ffmpeg() { "ok" } else { "missing" };
        let share_state = if inner.settings.auto_proactive_share {
            "on"
        } else {
            "off"
        };
        let resolver_state = if inner
            .settings
            .external_resolver_url
            .as_deref()
            .is_some_and(|s| !s.trim().is_empty())
        {
            "on"
        } else {
            "off"
        };
        PluginHealth {
            ok: true,
            detail: Some(format!(
                "engine=rust_native auth={cookie_mode} netease_auth={ne_auth} ffmpeg={ffmpeg_state} resolver={resolver_state} auto_share={share_state}"
            )),
        }
    }

    fn tools(&self) -> Vec<ToolSpec> {
        vec![
            ToolSpec {
                name: "media_inspect".into(),
                description: "解析 B站 / 网易云 / 小红书链接（支持短链与卡片）或通用网页，或直接接收客户端结构化投递内容并保存（默认免登、防风控）".into(),
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "url_or_ref": { "type": "string", "description": "B站 BV/av/b23.tv、网易云/163cn.tv、小红书/xhslink、QQ分享卡片JSON或通用网页URL" },
                        "source": { "type": "string", "enum": ["bilibili", "netease", "xiaohongshu", "web"] },
                        "item_id": { "type": "string" },
                        "title": { "type": "string" },
                        "creator": { "type": "string" },
                        "transcript": { "type": "string" },
                        "cover_url": { "type": "string" },
                        "media_url": { "type": "string" },
                        "image_urls": { "type": "array", "items": { "type": "string" } },
                        "duration_seconds": { "type": "integer", "minimum": 0 },
                        "direct_only": { "type": "boolean" }
                    }
                }),
                side_effect: SideEffectClass::ReadOnlyExternal,
                allow_private_input: false,
                mcp_server: None,
                requires_feature: None,
            },
            ToolSpec {
                name: "media_annotate".into(),
                description: "执行或复用缓存的双通道听感/观感标注（Pass A 网易云全曲音频 / B站短视频本体直传或雪碧图 / 小红书多图 + Pass B 经宿主中性 LLM 对齐，按 content_hash 去重）".into(),
                parameters: json!({
                    "type": "object",
                    "required": ["source", "item_id"],
                    "properties": {
                        "source": { "type": "string", "enum": ["bilibili", "netease", "xiaohongshu", "web"] },
                        "item_id": { "type": "string" },
                        "pass_a_hint": { "type": "string" },
                        "force": { "type": "boolean" },
                        "audio_path": { "type": "string" },
                        "video_path": { "type": "string" },
                        "media_url": { "type": "string" },
                        "share_peer_id": { "type": "string" }
                    }
                }),
                side_effect: SideEffectClass::ReadOnlyLocal,
                allow_private_input: false,
                mcp_server: None,
                requires_feature: None,
            },
            ToolSpec {
                name: "media_recent".into(),
                description: "查询近期听歌、看视频、小红书与网页消费及听观感笔记".into(),
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "limit": { "type": "integer", "minimum": 1, "maximum": 10 }
                    }
                }),
                side_effect: SideEffectClass::ReadOnlyLocal,
                allow_private_input: false,
                mcp_server: None,
                requires_feature: None,
            },
            ToolSpec {
                name: "media_search".into(),
                description: "按关键词搜索网易云音乐曲目（返回最相关曲目 ID、标题与歌手）".into(),
                parameters: json!({
                    "type": "object",
                    "required": ["query"],
                    "properties": {
                        "query": { "type": "string", "description": "歌名或歌手关键词" },
                        "limit": { "type": "integer", "minimum": 1, "maximum": 10 }
                    }
                }),
                side_effect: SideEffectClass::ReadOnlyExternal,
                allow_private_input: false,
                mcp_server: None,
                requires_feature: None,
            },
        ]
    }

    fn call_tool(
        &self,
        host: &dyn PluginHost,
        req: &PluginToolCallRequest,
    ) -> Result<PluginToolCallResponse, PluginError> {
        self.execute_tool_inner(
            host,
            &req.tool_name,
            &req.arguments,
            req.now_ms,
            req.tz_offset_ms,
        )
    }

    fn commands(&self) -> Vec<PluginCommandSpec> {
        vec![PluginCommandSpec {
            name: "/媒体".into(),
            aliases: vec!["/media".into()],
            description: "媒体消费与听感标注：/媒体 状态 | 最近 | 解析 <链接或ID> | 标注 <source> <id> | 搜歌 <关键词> | 绑定 网易云 <Cookie> | 解绑 网易云".into(),
            owner_only: false,
            private_only: false,
            group_only: false,
            requires_feature: None,
        }]
    }

    fn handle_command(
        &self,
        host: &dyn PluginHost,
        req: &PluginCommandRequest,
    ) -> Result<PluginCommandResponse, PluginError> {
        let tokens: Vec<&str> = req.args.split_whitespace().collect();
        let sub = tokens.first().copied().unwrap_or("状态");
        match sub {
            "状态" | "status" => {
                let h = self.health();
                let detail = h.detail.unwrap_or_else(|| "ok".into());
                Ok(PluginCommandResponse::text(format!(
                    "媒体生活插件运行中（{detail}）。"
                )))
            }
            "绑定" | "bind" => {
                let inner = self.require_inner()?;
                let target = tokens.get(1).copied().unwrap_or("状态");
                if matches!(target, "状态" | "status") {
                    let (_, ne_auth) = inner.effective_cookies();
                    return Ok(PluginCommandResponse::text(format!(
                        "网易云认证状态：{ne_auth}（B站/小红书默认免登）。支持私聊 `/媒体 绑定 网易云 <MUSIC_U或Cookie>` 或配置 `netease_cookie_file`（支持 Chrome 导出的 cookies.txt）。"
                    )));
                }
                if !req.is_owner {
                    return Ok(PluginCommandResponse::text("仅 Owner 可绑定媒体凭据。"));
                }
                if req.audience_kind != "private" {
                    return Ok(PluginCommandResponse::text(
                        "为防止凭据泄露，请在私聊中执行 `/媒体 绑定 网易云 <MUSIC_U或Cookie>`。",
                    ));
                }
                if !matches!(
                    target.to_ascii_lowercase().as_str(),
                    "网易云" | "netease" | "wyy"
                ) {
                    return Ok(PluginCommandResponse::text(
                        "目前仅支持绑定网易云 VIP 凭据（B站与小红书默认免登，无需绑定）。用法：/媒体 绑定 网易云 <MUSIC_U或Cookie>",
                    ));
                }
                let raw_cookie = tokens.get(2..).map(|s| s.join(" ")).unwrap_or_default();
                let normalized = parse_netease_cookie_input(&raw_cookie);
                if normalized.is_empty() {
                    return Ok(PluginCommandResponse::text(
                        "未识别到有效的网易云 MUSIC_U 凭据（请粘贴 `MUSIC_U=...`、完整 Cookie 字符串或纯 MUSIC_U 值）。",
                    ));
                }
                let ct = encrypt_credential(
                    &inner.data_dir,
                    &inner.settings.credential_key_env,
                    &normalized,
                )
                .map_err(PluginError::Execution)?;
                let now_iso = epoch_ms_to_iso_utc(effective_now_ms(req.now_ms));
                inner.store.upsert_credential("netease", &ct, &now_iso)?;
                Ok(PluginCommandResponse::text(
                    "已安全加密绑定网易云 VIP 凭据（仅保存 MUSIC_U/__csrf，零明文落盘，永不回显）。",
                ))
            }
            "解绑" | "unbind" => {
                if !req.is_owner {
                    return Ok(PluginCommandResponse::text("仅 Owner 可解绑媒体凭据。"));
                }
                let inner = self.require_inner()?;
                let removed = inner.store.delete_credential("netease")?;
                if removed {
                    Ok(PluginCommandResponse::text("已解除网易云加密凭据绑定。"))
                } else {
                    Ok(PluginCommandResponse::text(
                        "当前没有已绑定的网易云加密凭据。",
                    ))
                }
            }
            "最近" | "recent" => {
                let res = self.execute_tool_inner(
                    host,
                    "media_recent",
                    &json!({ "limit": 5 }),
                    req.now_ms,
                    req.tz_offset_ms,
                )?;
                Ok(PluginCommandResponse::text(res.text))
            }
            "解析" | "inspect" if tokens.len() >= 2 => {
                let target = tokens.get(1..).map(|s| s.join(" ")).unwrap_or_default();
                let res = self.execute_tool_inner(
                    host,
                    "media_inspect",
                    &json!({ "url_or_ref": target }),
                    req.now_ms,
                    req.tz_offset_ms,
                )?;
                Ok(PluginCommandResponse::text(res.text))
            }
            "标注" | "annotate" if tokens.len() >= 3 => {
                let source = tokens.get(1).copied().unwrap_or("");
                let item_id = tokens.get(2).copied().unwrap_or("");
                let res = self.execute_tool_inner(
                    host,
                    "media_annotate",
                    &json!({ "source": source, "item_id": item_id }),
                    req.now_ms,
                    req.tz_offset_ms,
                )?;
                Ok(PluginCommandResponse::text(res.text))
            }
            "搜歌" | "search" if tokens.len() >= 2 => {
                let query = tokens.get(1..).map(|s| s.join(" ")).unwrap_or_default();
                let res = self.execute_tool_inner(
                    host,
                    "media_search",
                    &json!({ "query": query, "limit": 5 }),
                    req.now_ms,
                    req.tz_offset_ms,
                )?;
                Ok(PluginCommandResponse::text(res.text))
            }
            _ => Ok(PluginCommandResponse::text(
                "用法：/媒体 状态 | 最近 | 解析 <链接或ID> | 标注 <bilibili|netease|xiaohongshu|web> <id> | 搜歌 <关键词>",
            )),
        }
    }

    fn collect_l4_context(
        &self,
        _host: &dyn PluginHost,
        req: &PluginContextHookRequest,
    ) -> Result<PluginContextHookResponse, PluginError> {
        let Ok(inner) = self.require_inner() else {
            return Ok(PluginContextHookResponse::default());
        };
        let rows = inner.store.list_for_l4(200)?;
        if rows.is_empty() {
            return Ok(PluginContextHookResponse::default());
        }
        let now_ms = effective_now_ms(req.now_ms);
        let ttl_ms = (inner.settings.effective_l4_ttl_hours() * 3_600_000.0) as i64;
        let mut fresh: Vec<(i64, types::MediaRecentRow)> = Vec::new();
        for r in rows {
            let Some(item_ms) = parse_media_timestamp_ms(&r.updated_at) else {
                continue;
            };
            let age_ms = now_ms.saturating_sub(item_ms);
            if age_ms > ttl_ms {
                continue;
            }
            fresh.push((item_ms, r));
        }
        if fresh.is_empty() {
            return Ok(PluginContextHookResponse::default());
        }
        fresh.sort_by_key(|a| std::cmp::Reverse(a.0));
        let (cookies, _) = inner.effective_cookies();
        let extra_secrets = vec![
            read_env_trimmed(&inner.settings.audio_api_key_env),
            read_env_trimmed(&inner.settings.video_api_key_env),
        ];
        let mut parts = Vec::new();
        for (_, r) in fresh.into_iter().take(2) {
            let note = if r.feeling_note.is_empty() {
                format!("《{}》", r.title)
            } else {
                r.feeling_note
            };
            let ts_tag = format_media_time_tag(&r.updated_at, req.now_ms, req.tz_offset_ms);
            let tag = if ts_tag.is_empty() {
                format!("[{}]", r.source)
            } else {
                format!("[{} · {ts_tag}]", r.source)
            };
            parts.push(scrub_secrets(
                &format!("{tag} {note}"),
                &cookies,
                &extra_secrets,
            ));
        }
        let snippet = truncate_chars(&format!("近期媒体听感：{}", parts.join("；")), 200);
        Ok(PluginContextHookResponse {
            snippets: vec![snippet],
            active_kb_namespaces: Vec::new(),
        })
    }
}
