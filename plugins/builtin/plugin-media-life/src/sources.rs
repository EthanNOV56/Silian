//! Pluggable guest-first `MediaSource` fetchers for Bilibili, NetEase Cloud Music,
//! Xiaohongshu (mobile H5), generic OpenGraph web pages, and an optional sidecar-style
//! isolated collector (`external_resolver_url`).

use crate::{
    http_guard::{AntiBanHttpClient, DEFAULT_DESKTOP_UA, FetchError},
    media_proc::crop_bilibili_videoshot_sprite,
    parser::{
        format_clock, normalize_scheme_url, parse_bili_h5_initial_state, parse_lrc_lyrics,
        parse_opengraph_html, parse_xhs_html, plain_text, rank_netease_songs, sign_bili_wbi,
        truncate_chars, url_encode_component, wall_now_ms,
    },
    types::{
        MAX_IMAGE_BYTES, MediaLifeSettings, MediaSourceKind, NeteaseSearchHit, ParsedMedia,
        TranscriptSegment,
    },
};
use serde_json::{Value, json};
use std::collections::BTreeMap;

pub struct FetchContext<'a> {
    pub http: &'a AntiBanHttpClient,
    pub settings: &'a MediaLifeSettings,
    pub cookies: &'a BTreeMap<String, String>,
}

pub trait MediaSource: Send + Sync {
    fn kind(&self) -> MediaSourceKind;
    fn fetch(
        &self,
        ctx: &FetchContext<'_>,
        item_id: &str,
        orig_url: &str,
        share_hint: &str,
    ) -> Option<ParsedMedia>;
}

pub fn fetch_upstream_media(
    ctx: &FetchContext<'_>,
    source: &str,
    item_id: &str,
    orig_url: &str,
    share_hint: &str,
) -> ParsedMedia {
    let kind = MediaSourceKind::parse(source);
    let primary = match kind {
        Some(MediaSourceKind::Bilibili) => BilibiliSource.fetch(ctx, item_id, orig_url, share_hint),
        Some(MediaSourceKind::Netease) => NeteaseSource.fetch(ctx, item_id, orig_url, share_hint),
        Some(MediaSourceKind::Xiaohongshu) => {
            XiaohongshuSource.fetch(ctx, item_id, orig_url, share_hint)
        }
        Some(MediaSourceKind::Web) => OpenGraphSource.fetch(ctx, item_id, orig_url, share_hint),
        None => None,
    };
    if let Some(m) = primary {
        return m;
    }

    // Optional sidecar-style isolated collector fallback.
    if let Some(resolver_url) = ctx
        .settings
        .external_resolver_url
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        && let Some(m) = fetch_via_external_resolver(ctx, resolver_url, source, item_id, orig_url)
    {
        return m;
    }

    // Graceful degradation preserving any client/share text hint.
    let hint = share_hint.trim();
    let fallback_title = if !hint.is_empty() {
        truncate_chars(hint, 60)
    } else {
        format!("{source}:{item_id}")
    };
    let status = if ctx.http.is_in_cooldown(source) {
        "antibot_cooldown"
    } else {
        "offline_fallback"
    };
    ParsedMedia {
        title: fallback_title,
        creator: String::new(),
        duration_seconds: 0,
        transcript: truncate_chars(hint, 4000),
        segments: Vec::new(),
        mode: if hint.is_empty() {
            "offline_fallback".into()
        } else {
            "share_hint_fallback".into()
        },
        url: orig_url.to_owned(),
        cover_url: String::new(),
        media_url: String::new(),
        image_urls: Vec::new(),
        audio_coverage: if source == "netease" {
            "unavailable".into()
        } else {
            String::new()
        },
        fetch_status: status.into(),
        fetched: false,
    }
}

fn fetch_via_external_resolver(
    ctx: &FetchContext<'_>,
    resolver_url: &str,
    source: &str,
    item_id: &str,
    orig_url: &str,
) -> Option<ParsedMedia> {
    let payload = json!({
        "source": source,
        "item_id": item_id,
        "url": orig_url,
    });
    let val = ctx
        .http
        .post_external_resolver(resolver_url, &payload)
        .ok()?;
    let mut parsed = parse_flat_metadata(source, item_id, &val)?;
    if parsed.fetch_status.is_empty() || parsed.fetch_status == "ok" {
        parsed.fetch_status = "ok_external_resolver".into();
    }
    Some(parsed)
}

pub fn parse_flat_metadata(source: &str, item_id: &str, data: &Value) -> Option<ParsedMedia> {
    let obj = data.as_object()?;
    if !obj.contains_key("title") && !obj.contains_key("transcript") && !obj.contains_key("lyrics")
    {
        return None;
    }
    let title = obj
        .get("title")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .map_or_else(|| format!("{source}:{item_id}"), |s| truncate_chars(s, 200));
    let creator = truncate_chars(
        obj.get("creator").and_then(Value::as_str).unwrap_or(""),
        120,
    );
    let duration_seconds = obj
        .get("duration_seconds")
        .and_then(Value::as_u64)
        .unwrap_or(0)
        .min(u32::MAX as u64) as u32;
    let transcript = truncate_chars(
        obj.get("transcript")
            .or_else(|| obj.get("lyrics"))
            .and_then(Value::as_str)
            .unwrap_or(""),
        4000,
    );
    let segments = obj
        .get("segments")
        .and_then(|v| serde_json::from_value::<Vec<TranscriptSegment>>(v.clone()).ok())
        .unwrap_or_default();
    let image_urls = obj
        .get("image_urls")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(normalize_scheme_url)
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    let cover_url = obj
        .get("cover_url")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .or_else(|| image_urls.first().cloned())
        .unwrap_or_default();

    Some(ParsedMedia {
        title,
        creator,
        duration_seconds,
        transcript,
        segments,
        mode: obj
            .get("mode")
            .and_then(Value::as_str)
            .unwrap_or("metadata")
            .to_owned(),
        url: obj
            .get("url")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned(),
        cover_url,
        media_url: obj
            .get("media_url")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned(),
        image_urls,
        audio_coverage: obj
            .get("audio_coverage")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned(),
        fetch_status: "ok".into(),
        fetched: true,
    })
}

// ------------------------------------------------------------------
// 1. Bilibili Source (Guest view + H5 short video + videoshot + optional replies)
// ------------------------------------------------------------------

pub struct BilibiliSource;

impl MediaSource for BilibiliSource {
    fn kind(&self) -> MediaSourceKind {
        MediaSourceKind::Bilibili
    }

    fn fetch(
        &self,
        ctx: &FetchContext<'_>,
        item_id: &str,
        _orig_url: &str,
        _share_hint: &str,
    ) -> Option<ParsedMedia> {
        let base = ctx
            .http
            .upstream_base("bilibili", "https://api.bilibili.com");
        let cookie = ctx.cookies.get("bilibili").map_or("", String::as_str);
        let query = if let Some(aid) = item_id
            .strip_prefix("av")
            .or_else(|| item_id.strip_prefix("AV"))
            .filter(|d| !d.is_empty() && d.bytes().all(|b| b.is_ascii_digit()))
        {
            format!("aid={aid}")
        } else {
            format!("bvid={}", url_encode_component(item_id))
        };

        // Guest-first mobile H5 path for real Bilibili (avoids PC `/x/web-interface/view` HTTP 412!).
        let mut video_obj: Option<serde_json::Map<String, Value>> = None;
        if !ctx.http.has_upstream_override("bilibili")
            && cookie.is_empty()
            && let Ok((_, html)) = ctx.http.get_html(
                "bilibili",
                &format!(
                    "https://m.bilibili.com/video/{}",
                    url_encode_component(item_id)
                ),
                "",
                "https://m.bilibili.com/",
                true,
            )
            && let Some(vi) = parse_bili_h5_initial_state(&html)
            && let Some(obj) = vi.as_object()
        {
            video_obj = Some(obj.clone());
        }

        if video_obj.is_none()
            && let Ok(data) = ctx.http.get_json(
                "bilibili",
                &format!("{base}/x/web-interface/view?{query}"),
                cookie,
                "https://www.bilibili.com/",
            )
        {
            // Flat mock metadata compatibility for offline tests.
            if data.get("code").is_none() && data.get("data").is_none() {
                return parse_flat_metadata("bilibili", item_id, &data);
            }
            if data.get("code").and_then(Value::as_i64) == Some(0)
                && let Some(video) = data.get("data").and_then(Value::as_object)
            {
                video_obj = Some(video.clone());
            }
        }

        if let Some(video) = video_obj {
            let bvid = video
                .get("bvid")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or(item_id)
                .to_owned();
            let title = plain_text(video.get("title").and_then(Value::as_str).unwrap_or(""));
            let creator = plain_text(
                video
                    .get("owner")
                    .and_then(|o| o.get("name"))
                    .and_then(Value::as_str)
                    .unwrap_or(""),
            );
            let duration = video
                .get("duration")
                .and_then(Value::as_u64)
                .unwrap_or(0)
                .min(u32::MAX as u64) as u32;
            let desc = plain_text(video.get("desc").and_then(Value::as_str).unwrap_or(""));
            let aid = video.get("aid").and_then(Value::as_u64).unwrap_or(0);
            let cid = video
                .get("cid")
                .and_then(Value::as_u64)
                .filter(|&c| c > 0)
                .or_else(|| {
                    video
                        .get("pages")
                        .and_then(Value::as_array)
                        .and_then(|arr| arr.first())
                        .and_then(|p| p.get("cid"))
                        .and_then(Value::as_u64)
                })
                .unwrap_or(0);

            // Opt-in legacy cookie WBI subtitle fetch.
            let (mut transcript, segments) = if !cookie.is_empty() && cid > 0 {
                fetch_bili_subtitle(ctx, &base, &bvid, cid, cookie)
            } else {
                (String::new(), Vec::new())
            };
            let mode = if !transcript.is_empty() {
                "subtitle"
            } else {
                let mut parts = Vec::new();
                if !desc.is_empty() {
                    parts.push(desc);
                }
                if ctx.settings.fetch_bilibili_replies
                    && aid > 0
                    && let Ok(rep) = ctx.http.get_json(
                        "bilibili_reply",
                        &format!("{base}/x/v2/reply?type=1&oid={aid}&sort=2&ps=10&pn=1"),
                        cookie,
                        "https://www.bilibili.com/",
                    )
                    && let Some(replies) = rep
                        .get("data")
                        .and_then(|d| d.get("replies"))
                        .and_then(Value::as_array)
                {
                    for r in replies.iter().take(6) {
                        let msg = plain_text(
                            r.get("content")
                                .and_then(|c| c.get("message"))
                                .and_then(Value::as_str)
                                .unwrap_or(""),
                        );
                        if !msg.is_empty() {
                            parts.push(msg);
                        }
                    }
                }
                transcript = parts.join("\n");
                "description"
            };

            // Guest H5 low-res MP4 stream for short/medium videos (long videos skip download).
            let media_url =
                if cid > 0 && duration > 0 && duration <= ctx.settings.max_video_download_seconds {
                    fetch_bili_guest_mp4_url(ctx, &base, &bvid, cid, cookie).unwrap_or_default()
                } else {
                    String::new()
                };

            if !title.is_empty() {
                let cover_url =
                    normalize_scheme_url(video.get("pic").and_then(Value::as_str).unwrap_or(""));
                let fetch_status = if duration > ctx.settings.max_video_download_seconds {
                    "ok_long_video_storyboard".into()
                } else if !media_url.is_empty() {
                    "ok_video_stream".into()
                } else {
                    "ok_metadata".into()
                };
                return Some(ParsedMedia {
                    title: truncate_chars(&title, 200),
                    creator: truncate_chars(&creator, 120),
                    duration_seconds: duration,
                    transcript: truncate_chars(&transcript, 4000),
                    segments,
                    mode: mode.into(),
                    url: format!("https://www.bilibili.com/video/{bvid}"),
                    cover_url,
                    media_url,
                    image_urls: Vec::new(),
                    audio_coverage: String::new(),
                    fetch_status,
                    fetched: true,
                });
            }
        }

        if ctx.http.has_upstream_override("bilibili")
            && let Ok(fb) = ctx.http.get_json(
                "bilibili",
                &format!(
                    "{base}/metadata?source=bilibili&id={}",
                    url_encode_component(item_id)
                ),
                cookie,
                "https://www.bilibili.com/",
            )
        {
            return parse_flat_metadata("bilibili", item_id, &fb);
        }
        None
    }
}

fn fetch_bili_guest_mp4_url(
    ctx: &FetchContext<'_>,
    base: &str,
    bvid: &str,
    cid: u64,
    cookie: &str,
) -> Option<String> {
    let url = format!(
        "{base}/x/player/playurl?bvid={}&cid={cid}&qn=32&fnval=1&platform=html5&high_quality=1",
        url_encode_component(bvid)
    );
    let data = ctx
        .http
        .get_json(
            "bilibili",
            &url,
            cookie,
            &format!("https://www.bilibili.com/video/{bvid}"),
        )
        .ok()?;
    if data.get("code").and_then(Value::as_i64) != Some(0) {
        return None;
    }
    let durl = data
        .get("data")
        .and_then(|d| d.get("durl"))
        .and_then(Value::as_array)?;
    let first = durl.first()?;
    let raw_url = first.get("url").and_then(Value::as_str)?;
    let norm = normalize_scheme_url(raw_url);
    if norm.is_empty() { None } else { Some(norm) }
}

fn fetch_bili_wbi_keys(
    ctx: &FetchContext<'_>,
    base: &str,
    cookie: &str,
) -> Option<(String, String)> {
    let nav = ctx
        .http
        .get_json(
            "bilibili",
            &format!("{base}/x/web-interface/nav"),
            cookie,
            "https://www.bilibili.com/",
        )
        .ok()?;
    let wbi = nav.get("data").and_then(|d| d.get("wbi_img"))?;
    let img = wbi.get("img_url").and_then(Value::as_str)?;
    let sub = wbi.get("sub_url").and_then(Value::as_str)?;
    let img_stem = extract_url_stem(img)?;
    let sub_stem = extract_url_stem(sub)?;
    Some((img_stem, sub_stem))
}

fn extract_url_stem(url: &str) -> Option<String> {
    let before_q = url.split('?').next()?;
    let file = before_q.rsplit('/').next()?;
    let stem = file.split('.').next().unwrap_or(file).trim();
    if stem.is_empty() {
        None
    } else {
        Some(stem.to_owned())
    }
}

fn fetch_bili_subtitle(
    ctx: &FetchContext<'_>,
    base: &str,
    bvid: &str,
    cid: u64,
    cookie: &str,
) -> (String, Vec<TranscriptSegment>) {
    let keys = fetch_bili_wbi_keys(ctx, base, cookie);
    let mut params = BTreeMap::new();
    params.insert("bvid".into(), bvid.to_owned());
    params.insert("cid".into(), cid.to_string());
    params.insert("wts".into(), (wall_now_ms() / 1000).to_string());
    if let Some((img_key, sub_key)) = keys {
        let rid = sign_bili_wbi(&params, &img_key, &sub_key);
        params.insert("w_rid".into(), rid);
    }
    let query = params
        .iter()
        .map(|(k, v)| format!("{}={}", url_encode_component(k), url_encode_component(v)))
        .collect::<Vec<_>>()
        .join("&");
    let Ok(data) = ctx.http.get_json(
        "bilibili",
        &format!("{base}/x/player/wbi/v2?{query}"),
        cookie,
        &format!("https://www.bilibili.com/video/{bvid}"),
    ) else {
        return (String::new(), Vec::new());
    };
    if data.get("code").and_then(Value::as_i64) != Some(0) {
        return (String::new(), Vec::new());
    }
    let Some(subs) = data
        .get("data")
        .and_then(|d| d.get("subtitle"))
        .and_then(|s| s.get("subtitles"))
        .and_then(Value::as_array)
    else {
        return (String::new(), Vec::new());
    };
    let chosen = subs
        .iter()
        .find(|item| {
            matches!(
                item.get("lan").and_then(Value::as_str),
                Some("zh-CN" | "ai-zh" | "zh-Hans")
            )
        })
        .or_else(|| subs.first());
    let Some(sub_url_raw) = chosen
        .and_then(|c| c.get("subtitle_url"))
        .and_then(Value::as_str)
    else {
        return (String::new(), Vec::new());
    };
    let sub_url = normalize_scheme_url(sub_url_raw);
    if sub_url.is_empty() {
        return (String::new(), Vec::new());
    }
    let Ok(sub_json) = ctx
        .http
        .get_json("bilibili", &sub_url, "", "https://www.bilibili.com/")
    else {
        return (String::new(), Vec::new());
    };
    let Some(body) = sub_json.get("body").and_then(Value::as_array) else {
        return (String::new(), Vec::new());
    };
    let mut lines = Vec::new();
    let mut segments = Vec::new();
    for row in body.iter().take(2000) {
        let content = row
            .get("content")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        if content.is_empty() {
            continue;
        }
        let start_s = row
            .get("from")
            .and_then(Value::as_f64)
            .unwrap_or(0.0)
            .max(0.0) as u32;
        let end_s = row
            .get("to")
            .and_then(Value::as_f64)
            .unwrap_or(f64::from(start_s))
            .max(f64::from(start_s)) as u32;
        lines.push(content.to_owned());
        segments.push(TranscriptSegment {
            at: format_clock(start_s),
            start_seconds: Some(start_s),
            end_seconds: Some(end_s),
            text: content.to_owned(),
        });
    }
    (lines.join("\n"), segments)
}

pub fn fetch_bilibili_videoshot_frames(
    ctx: &FetchContext<'_>,
    bvid: &str,
) -> Vec<(String, Vec<u8>)> {
    if !bvid.starts_with("BV") && !bvid.starts_with("bv") {
        return Vec::new();
    }
    let base = ctx
        .http
        .upstream_base("bilibili", "https://api.bilibili.com");
    let cookie = ctx.cookies.get("bilibili").map_or("", String::as_str);
    let Ok(shot) = ctx.http.get_json(
        "bilibili",
        &format!(
            "{base}/x/player/videoshot?bvid={}&index=1",
            url_encode_component(bvid)
        ),
        cookie,
        &format!("https://www.bilibili.com/video/{bvid}"),
    ) else {
        return Vec::new();
    };
    if shot.get("code").and_then(Value::as_i64) != Some(0) {
        return Vec::new();
    }
    let Some(payload) = shot.get("data").and_then(Value::as_object) else {
        return Vec::new();
    };
    let Some(sprite_raw) = payload
        .get("image")
        .and_then(Value::as_array)
        .and_then(|arr| arr.first())
        .and_then(Value::as_str)
    else {
        return Vec::new();
    };
    let sprite_url = normalize_scheme_url(sprite_raw);
    if sprite_url.is_empty() {
        return Vec::new();
    }
    let Ok((_, _, raw_sprite)) = ctx.http.get_bytes(
        "bilibili",
        &sprite_url,
        MAX_IMAGE_BYTES,
        cookie,
        "https://www.bilibili.com/",
        DEFAULT_DESKTOP_UA,
    ) else {
        return Vec::new();
    };
    let x_len = payload
        .get("img_x_len")
        .and_then(Value::as_u64)
        .unwrap_or(10)
        .clamp(1, 32) as u32;
    let y_len = payload
        .get("img_y_len")
        .and_then(Value::as_u64)
        .unwrap_or(10)
        .clamp(1, 32) as u32;
    crop_bilibili_videoshot_sprite(&raw_sprite, x_len, y_len, ctx.settings.max_video_keyframes)
}

// ------------------------------------------------------------------
// 2. NetEase Cloud Music Source (Guest detail + lyrics + full-track audio)
// ------------------------------------------------------------------

pub struct NeteaseSource;

impl MediaSource for NeteaseSource {
    fn kind(&self) -> MediaSourceKind {
        MediaSourceKind::Netease
    }

    fn fetch(
        &self,
        ctx: &FetchContext<'_>,
        song_id: &str,
        _orig_url: &str,
        _share_hint: &str,
    ) -> Option<ParsedMedia> {
        let base = ctx.http.upstream_base("netease", "https://music.163.com");
        let cookie = ctx.cookies.get("netease").map_or("", String::as_str);
        if let Ok(detail) = ctx.http.get_json(
            "netease",
            &format!(
                "{base}/api/song/detail?ids={}",
                url_encode_component(&format!("[{song_id}]"))
            ),
            cookie,
            "https://music.163.com/",
        ) {
            if detail.get("songs").is_none()
                && (detail.get("title").is_some() || detail.get("transcript").is_some())
            {
                return parse_flat_metadata("netease", song_id, &detail);
            }
            let song = detail
                .get("songs")
                .and_then(Value::as_array)
                .and_then(|arr| arr.first())
                .and_then(Value::as_object);
            let title = song
                .and_then(|s| s.get("name"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_owned();
            let creator = song
                .and_then(|s| s.get("artists"))
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(|a| a.get("name").and_then(Value::as_str))
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .collect::<Vec<_>>()
                        .join(" / ")
                })
                .unwrap_or_default();
            let dur_ms = song
                .and_then(|s| s.get("duration").or_else(|| s.get("dt")))
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let duration = (dur_ms / 1000).min(u32::MAX as u64) as u32;

            let lrc_raw = ctx
                .http
                .get_json(
                    "netease",
                    &format!(
                        "{base}/api/song/lyric?id={}&lv=-1&kv=-1&tv=-1",
                        url_encode_component(song_id)
                    ),
                    cookie,
                    "https://music.163.com/",
                )
                .ok()
                .and_then(|d| {
                    d.get("lrc")
                        .and_then(|l| l.get("lyric"))
                        .and_then(Value::as_str)
                        .map(str::to_owned)
                })
                .unwrap_or_default();
            let (transcript, segments) = parse_lrc_lyrics(&lrc_raw);

            let cover_url = song
                .and_then(|s| s.get("album"))
                .and_then(|a| a.get("picUrl").or_else(|| a.get("blurPicUrl")))
                .and_then(Value::as_str)
                .map(normalize_scheme_url)
                .unwrap_or_default();

            let (media_url, audio_coverage) =
                resolve_netease_full_audio_url(ctx, &base, song_id, cookie);

            if !title.is_empty() || !transcript.is_empty() {
                let final_title = if title.is_empty() {
                    format!("网易云歌曲 {song_id}")
                } else {
                    title
                };
                return Some(ParsedMedia {
                    title: truncate_chars(&final_title, 200),
                    creator: truncate_chars(&creator, 120),
                    duration_seconds: duration,
                    transcript: truncate_chars(&transcript, 4000),
                    segments,
                    mode: if transcript.is_empty() {
                        "detail".into()
                    } else {
                        "lyrics".into()
                    },
                    url: format!("https://music.163.com/song?id={song_id}"),
                    cover_url,
                    media_url,
                    image_urls: Vec::new(),
                    audio_coverage,
                    fetch_status: "ok".into(),
                    fetched: true,
                });
            }
        }

        if ctx.http.has_upstream_override("netease")
            && let Ok(fb) = ctx.http.get_json(
                "netease",
                &format!(
                    "{base}/metadata?source=netease&id={}",
                    url_encode_component(song_id)
                ),
                cookie,
                "https://music.163.com/",
            )
        {
            return parse_flat_metadata("netease", song_id, &fb);
        }
        None
    }
}

fn resolve_netease_full_audio_url(
    ctx: &FetchContext<'_>,
    base: &str,
    song_id: &str,
    cookie: &str,
) -> (String, String) {
    let mut is_vip_restricted = false;

    // 1. Primary: NetEase `POST /api/song/enhance/player/url/v1` (with `os=pc; appver=2.9.7`).
    //    - With VIP `MUSIC_U` cookie: returns full-track MP3 (`freeTrialInfo = null`).
    //    - Without cookie: returns preview MP3 for many tracks instead of `null`.
    let v1_base = if ctx.http.has_upstream_override("netease") {
        base
    } else {
        "https://interface.music.163.com"
    };
    let v1_cookie = if cookie.trim().is_empty() {
        "os=pc; appver=2.9.7".to_owned()
    } else {
        format!("os=pc; appver=2.9.7; {}", cookie.trim())
    };
    let form_body = format!(
        "ids={}&level=standard&encodeType=mp3",
        url_encode_component(&format!("[{song_id}]"))
    );
    if let Ok(player_v1) = ctx.http.post_form_json(
        "netease",
        &format!("{v1_base}/api/song/enhance/player/url/v1"),
        &form_body,
        &v1_cookie,
        "https://music.163.com/",
    ) && let Some(first) = player_v1
        .get("data")
        .and_then(Value::as_array)
        .and_then(|arr| arr.first())
    {
        if first.get("fee").and_then(Value::as_i64) == Some(1) {
            is_vip_restricted = true;
        }
        if let Some(raw_url) = first.get("url").and_then(Value::as_str) {
            let norm = normalize_scheme_url(raw_url);
            if !norm.is_empty() {
                let is_trial = first.get("freeTrialInfo").is_some_and(|v| !v.is_null());
                let cov = if is_trial { "preview" } else { "full" };
                return (norm, cov.into());
            }
        }
    }

    // 2. Legacy fallback: GET `/api/song/enhance/player/url` (for older mock servers / compatibility).
    if let Ok(player) = ctx.http.get_json(
        "netease",
        &format!(
            "{base}/api/song/enhance/player/url?ids={}&br=128000",
            url_encode_component(&format!("[{song_id}]"))
        ),
        &v1_cookie,
        "https://music.163.com/",
    ) && let Some(first) = player
        .get("data")
        .and_then(Value::as_array)
        .and_then(|arr| arr.first())
    {
        if first.get("fee").and_then(Value::as_i64) == Some(1) {
            is_vip_restricted = true;
        }
        if let Some(raw_url) = first.get("url").and_then(Value::as_str) {
            let norm = normalize_scheme_url(raw_url);
            if !norm.is_empty() {
                let is_trial = first.get("freeTrialInfo").is_some_and(|v| !v.is_null());
                let cov = if is_trial { "preview" } else { "full" };
                return (norm, cov.into());
            }
        }
    }

    // 3. Public outer audio fallback for non-VIP free tracks.
    if !ctx.http.has_upstream_override("netease") && !is_vip_restricted {
        let outer_url = format!(
            "{base}/song/media/outer/url?id={}.mp3",
            url_encode_component(song_id)
        );
        return (outer_url, "full_outer_candidate".into());
    }
    if is_vip_restricted {
        (String::new(), "vip_unavailable".into())
    } else {
        (String::new(), "unavailable".into())
    }
}

pub fn search_netease(ctx: &FetchContext<'_>, query: &str, limit: usize) -> Vec<NeteaseSearchHit> {
    let clean = query.trim();
    if clean.is_empty() {
        return Vec::new();
    }
    let base = ctx.http.upstream_base("netease", "https://music.163.com");
    let cookie = ctx.cookies.get("netease").map_or("", String::as_str);
    let url = format!(
        "{base}/api/search/get/web?s={}&type=1&limit=20&offset=0",
        url_encode_component(clean)
    );
    let Ok(data) = ctx
        .http
        .get_json("netease", &url, cookie, "https://music.163.com/")
    else {
        return Vec::new();
    };
    let Some(songs) = data
        .get("result")
        .and_then(|r| r.get("songs"))
        .and_then(Value::as_array)
    else {
        return Vec::new();
    };
    let ranked = rank_netease_songs(songs, clean);
    let mut out = Vec::new();
    for song in ranked.into_iter().take(limit.clamp(1, 10)) {
        let sid = song
            .get("id")
            .and_then(|v| {
                v.as_u64()
                    .map(|n| n.to_string())
                    .or_else(|| v.as_str().map(str::to_owned))
            })
            .unwrap_or_default();
        if sid.is_empty() {
            continue;
        }
        let title = song
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_owned();
        let creator = song
            .get("artists")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(|a| a.get("name").and_then(Value::as_str))
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .collect::<Vec<_>>()
                    .join(" / ")
            })
            .unwrap_or_default();
        let duration_seconds = song
            .get("duration")
            .or_else(|| song.get("dt"))
            .and_then(Value::as_u64)
            .unwrap_or(0)
            / 1000;
        out.push(NeteaseSearchHit {
            source: "netease".into(),
            item_id: sid,
            title,
            creator,
            duration_seconds: duration_seconds.min(u32::MAX as u64) as u32,
        });
    }
    out
}

// ------------------------------------------------------------------
// 3. Xiaohongshu Source (Mobile Safari H5 SSR multi-image + OG fallback)
// ------------------------------------------------------------------

pub struct XiaohongshuSource;

impl MediaSource for XiaohongshuSource {
    fn kind(&self) -> MediaSourceKind {
        MediaSourceKind::Xiaohongshu
    }

    fn fetch(
        &self,
        ctx: &FetchContext<'_>,
        note_id: &str,
        orig_url: &str,
        _share_hint: &str,
    ) -> Option<ParsedMedia> {
        let base = ctx
            .http
            .upstream_base("xiaohongshu", "https://www.xiaohongshu.com");
        let cookie = ctx.cookies.get("xiaohongshu").map_or("", String::as_str);
        let target = if ctx.http.has_upstream_override("xiaohongshu") {
            format!("{base}/explore/{note_id}")
        } else if (orig_url.starts_with("http://") || orig_url.starts_with("https://"))
            && orig_url.contains("xiaohongshu.com")
        {
            orig_url.to_owned()
        } else {
            format!("{base}/explore/{note_id}")
        };

        match ctx.http.get_html(
            "xiaohongshu",
            &target,
            cookie,
            "https://www.xiaohongshu.com/",
            true,
        ) {
            Ok((final_url, body)) => {
                if let Some(parsed) =
                    parse_xhs_html(&final_url, &body, ctx.settings.max_note_images)
                {
                    return Some(parsed);
                }
                if let Ok(maybe_json) = serde_json::from_str::<Value>(&body)
                    && let Some(flat) = parse_flat_metadata("xiaohongshu", note_id, &maybe_json)
                {
                    return Some(flat);
                }
            }
            Err(FetchError::AntiBot { .. } | FetchError::CooldownActive(_)) => {
                return None;
            }
            Err(_) => {}
        }

        if ctx.http.has_upstream_override("xiaohongshu")
            && let Ok(fb) = ctx.http.get_json(
                "xiaohongshu",
                &format!(
                    "{base}/metadata?source=xiaohongshu&id={}",
                    url_encode_component(note_id)
                ),
                cookie,
                "https://www.xiaohongshu.com/",
            )
        {
            return parse_flat_metadata("xiaohongshu", note_id, &fb);
        }
        None
    }
}

// ------------------------------------------------------------------
// 4. Generic OpenGraph Web Source (App share-sheet fallback)
// ------------------------------------------------------------------

pub struct OpenGraphSource;

impl MediaSource for OpenGraphSource {
    fn kind(&self) -> MediaSourceKind {
        MediaSourceKind::Web
    }

    fn fetch(
        &self,
        ctx: &FetchContext<'_>,
        _item_id: &str,
        orig_url: &str,
        _share_hint: &str,
    ) -> Option<ParsedMedia> {
        if !(orig_url.starts_with("http://") || orig_url.starts_with("https://")) {
            return None;
        }
        let (final_url, html) = ctx.http.get_html("web", orig_url, "", "", false).ok()?;
        parse_opengraph_html(&final_url, &html)
    }
}
