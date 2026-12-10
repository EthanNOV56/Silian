//! Strict OneBot v11 JSON frame parser and API request encoder.

use crate::config::validate_positive_id;
use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use serde_json::{Value, json};
use silian_protocol::{
    CardRefData, FetchedMediaPayload, GroupMemberInfo, GroupRole, ImageRefData,
    OutboundMediaConfig, OutboundReceipt, OutboundSegment, Peer, PlatformMessage, PlatformNotice,
    Route, Segment,
};
use std::{io::Read, path::Path};

#[derive(Clone, Debug)]
pub struct ActionResponse {
    pub echo: String,
    pub status: String,
    pub retcode: i64,
    pub data: Value,
    pub wording: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OneBotGroupInfo {
    pub group_id: String,
    pub group_name: String,
    pub member_count: Option<u32>,
}

#[derive(Debug)]
pub enum InboundFrame {
    ActionResponse(ActionResponse),
    MetaEvent {
        sub_type: String,
        online: Option<bool>,
        good: Option<bool>,
    },
    Message {
        message: PlatformMessage,
        group_name: Option<String>,
    },
    Notice(PlatformNotice),
    Ignored,
    SelfEcho {
        detail: String,
    },
    Unsupported {
        kind: &'static str,
        detail: String,
    },
}

pub fn parse_positive_json_id(val: &Value) -> Result<String, String> {
    match val {
        Value::Number(n) => {
            if let Some(u) = n.as_u64()
                && u > 0
            {
                Ok(u.to_string())
            } else {
                Err(format!("expected positive integer, got {val}"))
            }
        }
        Value::String(s) => validate_positive_id(s),
        _ => Err(format!(
            "expected positive integer or decimal string, got {val}"
        )),
    }
}

pub fn parse_signed_json_id(val: &Value) -> Result<String, String> {
    match val {
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                Ok(i.to_string())
            } else {
                Err(format!("expected signed integer, got {val}"))
            }
        }
        Value::String(s) => {
            if s.is_empty() {
                return Err("empty message_id".into());
            }
            let (neg, digits) = match s.strip_prefix('-') {
                Some(rest) => (true, rest),
                None => (false, s.as_str()),
            };
            if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
                return Err(format!("non-integer message_id string: {s:?}"));
            }
            if digits.len() > 1 && digits.starts_with('0') {
                return Err(format!("non-canonical message_id string: {s:?}"));
            }
            if neg && digits == "0" {
                return Err("negative zero message_id".into());
            }
            let parsed: i64 = s
                .parse()
                .map_err(|_| format!("message_id overflow: {s:?}"))?;
            Ok(parsed.to_string())
        }
        _ => Err(format!("expected integer message_id, got {val}")),
    }
}

fn sanitize_sender_label(raw: &str) -> Option<String> {
    let cleaned: String = raw
        .chars()
        .filter(|&ch| {
            !ch.is_control()
                && !matches!(
                    ch,
                    '\u{200B}'..='\u{200F}' | '\u{2060}' | '\u{FEFF}' | '\u{00AD}'
                )
        })
        .collect();
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        return None;
    }
    let bounded: String = trimmed.chars().take(64).collect();
    let final_trimmed = bounded.trim();
    if final_trimmed.is_empty() {
        None
    } else {
        Some(final_trimmed.to_owned())
    }
}

fn parse_time_ms(obj: &serde_json::Map<String, Value>) -> Result<i64, String> {
    let raw = obj
        .get("time")
        .ok_or_else(|| "missing time field".to_owned())?;
    let secs = raw
        .as_i64()
        .ok_or_else(|| format!("time must be integer seconds, got {raw}"))?;
    secs.checked_mul(1000)
        .ok_or_else(|| format!("time overflow: {secs}"))
}

fn is_sensitive_query_key(key: &str) -> bool {
    matches!(
        key.to_ascii_lowercase().as_str(),
        "xsec_token"
            | "xsec_source"
            | "skey"
            | "p_skey"
            | "token"
            | "access_token"
            | "auth"
            | "key"
            | "cookie"
            | "sig"
            | "sign"
    )
}

pub fn sanitize_card_url(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let mut parsed = reqwest::Url::parse(trimmed).ok()?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return None;
    }
    let _ = parsed.set_username("");
    let _ = parsed.set_password(None);
    let kept: Vec<(String, String)> = parsed
        .query_pairs()
        .filter(|(k, _)| !is_sensitive_query_key(k))
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect();
    if kept.is_empty() {
        parsed.set_query(None);
    } else {
        parsed.query_pairs_mut().clear().extend_pairs(kept);
    }
    let out: String = parsed.as_str().chars().take(512).collect();
    if out.is_empty() { None } else { Some(out) }
}

fn clean_card_text(raw: Option<&Value>, max_chars: usize) -> Option<String> {
    let s = raw?.as_str()?;
    let mut collapsed = String::new();
    let mut prev_space = true;
    for ch in s.chars() {
        let is_ws_or_ctrl = ch.is_control() || ch.is_whitespace();
        if is_ws_or_ctrl {
            if !prev_space {
                collapsed.push(' ');
                prev_space = true;
            }
        } else {
            collapsed.push(ch);
            prev_space = false;
        }
    }
    let trimmed = collapsed.trim();
    if trimmed.is_empty() {
        return None;
    }
    let bounded: String = trimmed.chars().take(max_chars).collect();
    let final_s = bounded.trim();
    if final_s.is_empty() {
        None
    } else {
        Some(final_s.to_owned())
    }
}

pub fn parse_ark_json_card(raw_val: &Value) -> Option<CardRefData> {
    let parsed_owned: Value;
    let root = match raw_val {
        Value::String(s) => {
            parsed_owned = serde_json::from_str::<Value>(s).ok()?;
            parsed_owned.as_object()?
        }
        Value::Object(map) => map,
        _ => return None,
    };
    let meta = root.get("meta").and_then(Value::as_object);

    let mut title: Option<String> = None;
    let mut desc: Option<String> = None;
    let mut raw_url: Option<String> = None;
    let mut app_hint = clean_card_text(root.get("app"), 64);

    if let Some(meta_obj) = meta {
        for key in ["detail_1", "news", "music", "miniapp", "contact"] {
            let Some(sec) = meta_obj.get(key).and_then(Value::as_object) else {
                continue;
            };
            if title.is_none() {
                title = clean_card_text(sec.get("title"), 160)
                    .or_else(|| clean_card_text(sec.get("desc"), 160));
            }
            if desc.is_none() {
                desc = clean_card_text(sec.get("desc"), 300);
            }
            if raw_url.is_none() {
                raw_url = clean_card_text(sec.get("qqdocurl"), 1024)
                    .or_else(|| clean_card_text(sec.get("jumpUrl"), 1024))
                    .or_else(|| clean_card_text(sec.get("url"), 1024))
                    .or_else(|| clean_card_text(sec.get("musicUrl"), 1024));
            }
            if key == "detail_1"
                && let Some(h) = clean_card_text(sec.get("title"), 64)
            {
                app_hint = Some(h);
            }
            if title.is_some() && raw_url.is_some() {
                break;
            }
        }
    }

    let title = title.or_else(|| clean_card_text(root.get("prompt"), 160))?;
    if desc.as_deref() == Some(title.as_str()) {
        desc = None;
    }
    let url = raw_url.as_deref().and_then(sanitize_card_url);
    let combined = format!(
        "{} {} {}",
        url.as_deref().unwrap_or(""),
        app_hint.as_deref().unwrap_or(""),
        title
    )
    .to_lowercase();
    let app = if combined.contains("bilibili.com")
        || combined.contains("b23.tv")
        || combined.contains("哔哩哔哩")
    {
        Some("bilibili".into())
    } else if combined.contains("music.163.com") || combined.contains("网易云") {
        Some("netease_music".into())
    } else if combined.contains("xiaohongshu.com")
        || combined.contains("xhslink")
        || combined.contains("小红书")
    {
        Some("xiaohongshu".into())
    } else if url.is_some() {
        Some("web".into())
    } else if app_hint.is_some() {
        Some("miniapp".into())
    } else {
        None
    };

    Some(CardRefData {
        title,
        desc,
        url,
        app,
    })
}

pub fn is_supported_image_magic(bytes: &[u8]) -> bool {
    if bytes.starts_with(&[0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a]) {
        return true;
    }
    if bytes.starts_with(&[0xff, 0xd8, 0xff]) {
        return true;
    }
    if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        return true;
    }
    if bytes.get(0..4) == Some(b"RIFF".as_slice()) && bytes.get(8..12) == Some(b"WEBP".as_slice()) {
        return true;
    }
    if bytes.starts_with(b"BM") {
        return true;
    }
    false
}

fn qq_face_label(face_id: &str, raw_text: Option<&str>) -> String {
    if let Some(rt) = raw_text.map(str::trim).filter(|s| !s.is_empty()) {
        let cleaned = rt.trim_start_matches('/').trim();
        if !cleaned.is_empty() {
            let bounded: String = cleaned.chars().take(16).collect();
            return bounded;
        }
    }
    match face_id {
        "0" => "惊讶".into(),
        "1" => "撇嘴".into(),
        "2" => "色".into(),
        "4" => "得意".into(),
        "5" => "流泪".into(),
        "6" => "害羞".into(),
        "7" => "闭嘴".into(),
        "8" => "睡".into(),
        "9" => "大哭".into(),
        "10" => "尴尬".into(),
        "11" => "发怒".into(),
        "12" => "调皮".into(),
        "13" => "呲牙".into(),
        "14" => "微笑".into(),
        "15" => "难过".into(),
        "18" => "抓狂".into(),
        "19" => "吐".into(),
        "20" => "偷笑".into(),
        "21" => "可爱".into(),
        "22" => "白眼".into(),
        "23" => "傲慢".into(),
        "26" => "惊恐".into(),
        "27" => "流汗".into(),
        "28" => "憨笑".into(),
        "32" => "疑问".into(),
        "33" => "嘘".into(),
        "34" => "晕".into(),
        "38" => "敲打".into(),
        "39" => "再见".into(),
        "46" => "猪头".into(),
        "49" => "拥抱".into(),
        "53" => "蛋糕".into(),
        "63" => "玫瑰".into(),
        "66" => "爱心".into(),
        "74" => "太阳".into(),
        "75" => "月亮".into(),
        "76" => "赞".into(),
        "77" => "踩".into(),
        "78" => "握手".into(),
        "79" => "胜利".into(),
        "96" => "冷汗".into(),
        "97" => "擦汗".into(),
        "98" => "抠鼻".into(),
        "99" => "鼓掌".into(),
        "100" => "糗大了".into(),
        "101" => "坏笑".into(),
        "106" => "委屈".into(),
        "107" => "快哭了".into(),
        "108" => "阴险".into(),
        "109" => "亲亲".into(),
        "111" => "可怜".into(),
        "175" => "静静看".into(),
        "176" => "怒指".into(),
        "177" => "喷血".into(),
        "178" => "斜眼笑".into(),
        "179" => "doge".into(),
        "181" => "戳一戳".into(),
        "182" => "笑哭".into(),
        "183" => "我最美".into(),
        "212" => "托腮".into(),
        "268" | "277" => "汪汪".into(),
        "285" => "摸鱼".into(),
        "297" => "拜谢".into(),
        "318" => "崇拜".into(),
        "319" => "比心".into(),
        "320" => "庆祝".into(),
        "339" => "舔屏".into(),
        other if !other.is_empty() => format!("#{other}"),
        _ => "表情".into(),
    }
}

fn parse_image_ref_data(data: Option<&serde_json::Map<String, Value>>) -> ImageRefData {
    let str_field = |key: &str| -> Option<String> {
        data.and_then(|d| d.get(key))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
    };
    let u64_field = |key: &str| -> Option<u64> {
        data.and_then(|d| d.get(key)).and_then(|v| {
            v.as_u64()
                .or_else(|| v.as_str().and_then(|s| s.trim().parse::<u64>().ok()))
        })
    };
    let ref_id = str_field("file")
        .or_else(|| str_field("url"))
        .unwrap_or_else(|| "opaque".to_owned());
    ImageRefData {
        file: ref_id,
        md5: str_field("md5")
            .or_else(|| str_field("file_md5"))
            .map(|s| s.to_ascii_lowercase()),
        url: str_field("url"),
        local_path: str_field("local_path").or_else(|| str_field("path")),
        media_ref: str_field("media_ref"),
        mime: str_field("mime"),
        width: u64_field("width").and_then(|v| u32::try_from(v).ok()),
        height: u64_field("height").and_then(|v| u32::try_from(v).ok()),
        file_size: u64_field("file_size").or_else(|| u64_field("fileSize")),
        sub_type: u64_field("sub_type")
            .or_else(|| u64_field("subType"))
            .and_then(|v| u8::try_from(v).ok()),
    }
}

fn has_fetchable_image_ref(img: &ImageRefData) -> bool {
    img.file != "opaque"
        || img.url.is_some()
        || img.local_path.is_some()
        || img.media_ref.is_some()
        || img.md5.is_some()
}

fn parse_segments(arr: &[Value]) -> Result<Vec<Segment>, String> {
    let mut out = Vec::with_capacity(arr.len());
    for item in arr {
        let seg_obj = item
            .as_object()
            .ok_or_else(|| "segment must be JSON object".to_owned())?;
        let seg_type = seg_obj
            .get("type")
            .and_then(Value::as_str)
            .ok_or_else(|| "segment missing string type".to_owned())?;
        let data = seg_obj.get("data").and_then(Value::as_object);
        match seg_type {
            "text" => {
                let text = data
                    .and_then(|d| d.get("text"))
                    .and_then(Value::as_str)
                    .ok_or_else(|| "text segment missing string data.text".to_owned())?;
                out.push(Segment::Text(text.to_owned()));
            }
            "at" => {
                let qq_val = data
                    .and_then(|d| d.get("qq"))
                    .ok_or_else(|| "at segment missing data.qq".to_owned())?;
                if qq_val.as_str() == Some("all") {
                    out.push(Segment::At("all".into()));
                } else {
                    let target = parse_positive_json_id(qq_val)?;
                    out.push(Segment::At(target));
                }
            }
            "reply" => {
                let id_val = data
                    .and_then(|d| d.get("id"))
                    .ok_or_else(|| "reply segment missing data.id".to_owned())?;
                let target = parse_signed_json_id(id_val)?;
                out.push(Segment::Reply(target));
            }
            "image" => {
                out.push(Segment::Image(parse_image_ref_data(data)));
            }
            "card" => {
                let str_field = |key: &str| -> Option<String> {
                    data.and_then(|d| d.get(key))
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned)
                };
                if let Some(title) = str_field("title") {
                    out.push(Segment::Card(CardRefData {
                        title,
                        desc: str_field("desc"),
                        url: str_field("url").and_then(|u| sanitize_card_url(&u)),
                        app: str_field("app"),
                    }));
                } else {
                    out.push(Segment::Unsupported("card".into()));
                }
            }
            "json" => {
                if let Some(raw_data) = data.and_then(|d| d.get("data"))
                    && let Some(card) = parse_ark_json_card(raw_data)
                {
                    out.push(Segment::Card(card));
                } else {
                    out.push(Segment::Unsupported("json".into()));
                }
            }
            "face" => {
                let face_id = data
                    .and_then(|d| d.get("id"))
                    .and_then(|v| {
                        v.as_str()
                            .map(str::to_owned)
                            .or_else(|| v.as_i64().map(|n| n.to_string()))
                            .or_else(|| v.as_u64().map(|n| n.to_string()))
                    })
                    .unwrap_or_default();
                let raw_text = data
                    .and_then(|d| d.get("raw"))
                    .and_then(Value::as_object)
                    .and_then(|r| r.get("faceText"))
                    .and_then(Value::as_str);
                let label = qq_face_label(face_id.trim(), raw_text);
                out.push(Segment::Text(format!("[表情:{label}]")));
            }
            "forward" => {
                let fid = data
                    .and_then(|d| d.get("id").or_else(|| d.get("resid")))
                    .and_then(|v| {
                        v.as_str()
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(str::to_owned)
                            .or_else(|| v.as_i64().map(|n| n.to_string()))
                            .or_else(|| v.as_u64().map(|n| n.to_string()))
                    });
                if let Some(id) = fid {
                    out.push(Segment::Forward(id));
                } else {
                    out.push(Segment::Unsupported("forward".into()));
                }
            }
            other => {
                out.push(Segment::Unsupported(other.to_owned()));
            }
        }
    }
    Ok(out)
}

pub fn parse_frame(raw: &str, route: &Route) -> Result<InboundFrame, (&'static str, String)> {
    let val: Value = serde_json::from_str(raw).map_err(|e| ("invalid_json", e.to_string()))?;
    let obj = val
        .as_object()
        .ok_or(("invalid_frame", "root must be JSON object".to_owned()))?;

    // Action response: carries `echo` (and no `post_type`).
    if obj.get("post_type").is_none() && (obj.contains_key("echo") || obj.contains_key("retcode")) {
        let echo = match obj.get("echo") {
            Some(Value::String(s)) if !s.is_empty() => s.clone(),
            Some(Value::Number(n)) => n.to_string(),
            _ => return Err(("missing_echo", "action response missing echo".into())),
        };
        let status = obj
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or("unknown")
            .to_owned();
        let retcode = obj.get("retcode").and_then(Value::as_i64).ok_or((
            "invalid_retcode",
            "action response missing integer retcode".into(),
        ))?;
        let data = obj.get("data").cloned().unwrap_or(Value::Null);
        let wording_raw = obj
            .get("wording")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let message_raw = obj
            .get("message")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let wording = match (wording_raw, message_raw) {
            (Some(w), Some(m)) if w != m => Some(format!("{w} ({m})")),
            (Some(w), _) => Some(w.to_owned()),
            (None, Some(m)) => Some(m.to_owned()),
            (None, None) => None,
        };
        return Ok(InboundFrame::ActionResponse(ActionResponse {
            echo,
            status,
            retcode,
            data,
            wording,
        }));
    }

    // Per-frame self_id check whenever present.
    if let Some(sid_val) = obj.get("self_id") {
        let sid = parse_positive_json_id(sid_val).map_err(|e| ("invalid_self_id", e))?;
        if sid != route.self_id {
            return Err((
                "mismatched_self_id",
                format!("expected {} got {sid}", route.self_id),
            ));
        }
    }

    let post_type = obj
        .get("post_type")
        .and_then(Value::as_str)
        .ok_or(("missing_post_type", "frame missing post_type".to_owned()))?;

    match post_type {
        "meta_event" => {
            let sub = obj
                .get("meta_event_type")
                .and_then(Value::as_str)
                .unwrap_or("unknown")
                .to_owned();
            let status_obj = obj.get("status").and_then(Value::as_object);
            let online = status_obj
                .and_then(|s| s.get("online"))
                .and_then(Value::as_bool);
            let good = status_obj
                .and_then(|s| s.get("good"))
                .and_then(Value::as_bool);
            Ok(InboundFrame::MetaEvent {
                sub_type: sub,
                online,
                good,
            })
        }
        "message_sent" => Ok(InboundFrame::SelfEcho {
            detail: "post_type=message_sent".into(),
        }),
        "message" => {
            let sender = parse_positive_json_id(
                obj.get("user_id")
                    .ok_or(("missing_user_id", "message missing user_id".to_owned()))?,
            )
            .map_err(|e| ("invalid_user_id", e))?;
            if sender == route.self_id {
                return Ok(InboundFrame::SelfEcho {
                    detail: format!("sender==self_id({sender})"),
                });
            }
            let message_type = obj
                .get("message_type")
                .and_then(Value::as_str)
                .ok_or(("missing_message_type", "missing message_type".to_owned()))?;
            let sub_type = obj.get("sub_type").and_then(Value::as_str).unwrap_or("");
            let peer = match (message_type, sub_type) {
                ("private", "friend") => Peer::Private(sender.clone()),
                ("private", "group") => {
                    // Group temporary DMs are intentionally ignored silently without polluting anomalies.
                    return Ok(InboundFrame::Ignored);
                }
                ("private", other) => {
                    return Ok(InboundFrame::Unsupported {
                        kind: "unsupported_subtype",
                        detail: format!("private/{other}"),
                    });
                }
                ("group", "normal") => {
                    let gid = parse_positive_json_id(obj.get("group_id").ok_or((
                        "missing_group_id",
                        "group message missing group_id".to_owned(),
                    ))?)
                    .map_err(|e| ("invalid_group_id", e))?;
                    Peer::Group(gid)
                }
                ("group", other) => {
                    return Ok(InboundFrame::Unsupported {
                        kind: "unsupported_subtype",
                        detail: format!("group/{other}"),
                    });
                }
                (other, _) => {
                    return Ok(InboundFrame::Unsupported {
                        kind: "unsupported_message_type",
                        detail: other.to_owned(),
                    });
                }
            };
            let msg_field = obj
                .get("message")
                .ok_or(("missing_message", "missing message segments".to_owned()))?;
            let seg_arr = match msg_field {
                Value::Array(a) => a,
                Value::String(_) => {
                    return Err((
                        "format_mismatch",
                        "string CQ message format unsupported; configure OneBot v11 array message format"
                            .into(),
                    ));
                }
                _ => {
                    return Err(("invalid_message", "message must be segment array".into()));
                }
            };
            let segments = parse_segments(seg_arr).map_err(|e| ("invalid_segment", e))?;
            let message_id = parse_signed_json_id(
                obj.get("message_id")
                    .ok_or(("missing_message_id", "missing message_id".to_owned()))?,
            )
            .map_err(|e| ("invalid_message_id", e))?;
            let occurred_ms = parse_time_ms(obj).map_err(|e| ("invalid_time", e))?;
            let sender_obj = obj.get("sender").and_then(Value::as_object);
            let sender_nick = sender_obj
                .and_then(|s| s.get("nickname").or_else(|| s.get("nick")))
                .and_then(Value::as_str)
                .and_then(sanitize_sender_label);
            let sender_card = sender_obj
                .and_then(|s| s.get("card"))
                .and_then(Value::as_str)
                .and_then(sanitize_sender_label);
            let sender_role = if matches!(peer, Peer::Group(_)) {
                sender_obj
                    .and_then(|s| s.get("role"))
                    .and_then(Value::as_str)
                    .and_then(|r| match r.trim().to_ascii_lowercase().as_str() {
                        "owner" => Some(GroupRole::Owner),
                        "admin" => Some(GroupRole::Admin),
                        "member" => Some(GroupRole::Member),
                        _ => None,
                    })
            } else {
                None
            };

            let group_name = if matches!(peer, Peer::Group(_)) {
                obj.get("group_name")
                    .and_then(Value::as_str)
                    .and_then(sanitize_group_name)
            } else {
                None
            };

            Ok(InboundFrame::Message {
                message: PlatformMessage {
                    peer,
                    sender,
                    sender_nick,
                    sender_card,
                    sender_role,
                    message_id,
                    occurred_ms,
                    segments,
                },
                group_name,
            })
        }
        "notice" => {
            let notice_type = obj.get("notice_type").and_then(Value::as_str).unwrap_or("");
            let occurred_ms = parse_time_ms(obj).unwrap_or(0);
            match notice_type {
                "group_decrease" => {
                    let group_id = parse_positive_json_id(
                        obj.get("group_id")
                            .ok_or(("missing_group_id", "notice missing group_id".to_owned()))?,
                    )
                    .map_err(|e| ("invalid_group_id", e))?;
                    let user_id = parse_positive_json_id(
                        obj.get("user_id")
                            .ok_or(("missing_user_id", "notice missing user_id".to_owned()))?,
                    )
                    .map_err(|e| ("invalid_user_id", e))?;
                    Ok(InboundFrame::Notice(PlatformNotice::GroupMemberLeft {
                        group_id,
                        user_id,
                        occurred_ms,
                    }))
                }
                "group_increase" => {
                    let group_id = parse_positive_json_id(
                        obj.get("group_id")
                            .ok_or(("missing_group_id", "notice missing group_id".to_owned()))?,
                    )
                    .map_err(|e| ("invalid_group_id", e))?;
                    let user_id = parse_positive_json_id(
                        obj.get("user_id")
                            .ok_or(("missing_user_id", "notice missing user_id".to_owned()))?,
                    )
                    .map_err(|e| ("invalid_user_id", e))?;
                    Ok(InboundFrame::Notice(PlatformNotice::GroupMemberJoined {
                        group_id,
                        user_id,
                        occurred_ms,
                    }))
                }
                "group_recall" => {
                    let group_id = parse_positive_json_id(
                        obj.get("group_id")
                            .ok_or(("missing_group_id", "recall missing group_id".to_owned()))?,
                    )
                    .map_err(|e| ("invalid_group_id", e))?;
                    let message_id =
                        parse_signed_json_id(obj.get("message_id").ok_or((
                            "missing_message_id",
                            "recall missing message_id".to_owned(),
                        ))?)
                        .map_err(|e| ("invalid_message_id", e))?;
                    Ok(InboundFrame::Notice(PlatformNotice::MessageRecalled {
                        peer: Peer::Group(group_id),
                        message_id,
                        occurred_ms,
                    }))
                }
                "friend_recall" => {
                    let user_id = parse_positive_json_id(
                        obj.get("user_id")
                            .ok_or(("missing_user_id", "recall missing user_id".to_owned()))?,
                    )
                    .map_err(|e| ("invalid_user_id", e))?;
                    let message_id =
                        parse_signed_json_id(obj.get("message_id").ok_or((
                            "missing_message_id",
                            "recall missing message_id".to_owned(),
                        ))?)
                        .map_err(|e| ("invalid_message_id", e))?;
                    Ok(InboundFrame::Notice(PlatformNotice::MessageRecalled {
                        peer: Peer::Private(user_id),
                        message_id,
                        occurred_ms,
                    }))
                }
                "notify" => {
                    let sub_type = obj.get("sub_type").and_then(Value::as_str).unwrap_or("");
                    if sub_type == "input_status" {
                        // Group input_status notices are ignored without anomaly or inbox writes.
                        if let Some(gid_val) = obj.get("group_id") {
                            let is_zero_or_null = gid_val.is_null()
                                || gid_val.as_i64() == Some(0)
                                || gid_val.as_u64() == Some(0)
                                || gid_val.as_str() == Some("0");
                            if !is_zero_or_null {
                                return Ok(InboundFrame::Ignored);
                            }
                        }
                        let user_id = parse_positive_json_id(obj.get("user_id").ok_or((
                            "missing_user_id",
                            "input_status missing user_id".to_owned(),
                        ))?)
                        .map_err(|e| ("invalid_user_id", e))?;
                        if user_id == route.self_id {
                            return Ok(InboundFrame::Ignored);
                        }
                        let typing = match obj.get("event_type").and_then(Value::as_i64) {
                            Some(1) => true,
                            Some(0) => false,
                            Some(_) => false,
                            None => obj
                                .get("status_text")
                                .and_then(Value::as_str)
                                .is_some_and(|s| !s.trim().is_empty()),
                        };
                        Ok(InboundFrame::Notice(PlatformNotice::InputStatus {
                            peer: Peer::Private(user_id.clone()),
                            user_id,
                            typing,
                            occurred_ms,
                        }))
                    } else {
                        Ok(InboundFrame::Unsupported {
                            kind: "unsupported_notice",
                            detail: format!("notify/{sub_type}"),
                        })
                    }
                }
                "bot_offline" => {
                    let tag = obj
                        .get("tag")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned);
                    let message = obj
                        .get("message")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned);
                    Ok(InboundFrame::Notice(PlatformNotice::BotOffline {
                        tag,
                        message,
                        occurred_ms,
                    }))
                }
                other => Ok(InboundFrame::Unsupported {
                    kind: "unsupported_notice",
                    detail: other.to_owned(),
                }),
            }
        }
        other => Ok(InboundFrame::Unsupported {
            kind: "unknown_post_type",
            detail: other.to_owned(),
        }),
    }
}

pub fn encode_get_login_info(echo: &str) -> String {
    json!({
        "action": "get_login_info",
        "params": {},
        "echo": echo,
    })
    .to_string()
}

pub fn encode_get_forward_msg(forward_id: &str, echo: &str) -> String {
    json!({
        "action": "get_forward_msg",
        "params": {
            "id": forward_id,
            "message_id": forward_id,
        },
        "echo": echo,
    })
    .to_string()
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParsedForwardMessages {
    pub summary: String,
    pub images: Vec<ImageRefData>,
}

type SeenForwardImageKey = (Option<String>, Option<String>, String);

#[allow(clippy::too_many_arguments)]
fn flatten_forward_nodes(
    nodes: &[Value],
    depth: usize,
    max_depth: usize,
    max_items: usize,
    max_chars: usize,
    max_images: usize,
    lines: &mut Vec<String>,
    total_chars: &mut usize,
    images: &mut Vec<ImageRefData>,
    seen_images: &mut std::collections::BTreeSet<SeenForwardImageKey>,
) {
    if depth > max_depth || lines.len() >= max_items || *total_chars >= max_chars {
        return;
    }
    let indent = "  ".repeat(depth);
    for node in nodes {
        if lines.len() >= max_items || *total_chars >= max_chars {
            break;
        }
        let Some(obj) = node.as_object() else {
            continue;
        };
        // OneBot v11 peer node shape can either be `{type:"node", data:{nickname/sender, content/message}}`
        // or a direct message object `{sender:{nickname}, message:[...]}`.
        let inner = obj.get("data").and_then(Value::as_object).unwrap_or(obj);
        let sender_name = inner
            .get("sender")
            .and_then(Value::as_object)
            .and_then(|s| {
                s.get("card")
                    .or_else(|| s.get("nickname"))
                    .or_else(|| s.get("nick"))
            })
            .and_then(Value::as_str)
            .and_then(sanitize_sender_label)
            .or_else(|| {
                inner
                    .get("nickname")
                    .or_else(|| inner.get("name"))
                    .and_then(Value::as_str)
                    .and_then(sanitize_sender_label)
            })
            .unwrap_or_else(|| "某人".to_owned());

        let content_val = inner
            .get("message")
            .filter(|v| match v {
                Value::Null => false,
                Value::Array(a) => !a.is_empty(),
                Value::String(s) => !s.trim().is_empty(),
                _ => true,
            })
            .or_else(|| inner.get("content"));
        let mut parts: Vec<String> = Vec::new();
        let mut nested_nodes: Vec<Value> = Vec::new();
        let mut node_images: Vec<ImageRefData> = Vec::new();
        match content_val {
            Some(Value::String(s)) => {
                let clean: String = s.chars().filter(|c| !c.is_control() || *c == ' ').collect();
                let trimmed = clean.trim();
                if !trimmed.is_empty() {
                    parts.push(trimmed.chars().take(240).collect());
                }
            }
            Some(Value::Array(arr)) => {
                for seg in arr {
                    let Some(so) = seg.as_object() else {
                        continue;
                    };
                    let stype = so.get("type").and_then(Value::as_str).unwrap_or("");
                    let sdata = so.get("data").and_then(Value::as_object);
                    match stype {
                        "text" => {
                            if let Some(t) =
                                sdata.and_then(|d| d.get("text")).and_then(Value::as_str)
                            {
                                let clean: String =
                                    t.chars().filter(|c| !c.is_control() || *c == ' ').collect();
                                let trimmed = clean.trim();
                                if !trimmed.is_empty() {
                                    parts.push(trimmed.chars().take(240).collect());
                                }
                            }
                        }
                        "face" => {
                            let fid = sdata
                                .and_then(|d| d.get("id"))
                                .and_then(|v| {
                                    v.as_str()
                                        .map(str::to_owned)
                                        .or_else(|| v.as_i64().map(|n| n.to_string()))
                                })
                                .unwrap_or_default();
                            let raw_t = sdata
                                .and_then(|d| d.get("raw"))
                                .and_then(Value::as_object)
                                .and_then(|r| r.get("faceText"))
                                .and_then(Value::as_str);
                            parts.push(format!("[表情:{}]", qq_face_label(fid.trim(), raw_t)));
                        }
                        "image" => {
                            parts.push("[图片]".into());
                            if images.len().saturating_add(node_images.len()) < max_images {
                                let img = parse_image_ref_data(sdata);
                                if has_fetchable_image_ref(&img) {
                                    node_images.push(img);
                                }
                            }
                        }
                        "at" => {
                            if let Some(qq) = sdata.and_then(|d| d.get("qq")) {
                                let label = qq
                                    .as_str()
                                    .map(str::to_owned)
                                    .or_else(|| qq.as_u64().map(|n| n.to_string()))
                                    .unwrap_or_default();
                                if !label.is_empty() {
                                    parts.push(format!("@{label}"));
                                }
                            }
                        }
                        "json" => {
                            if let Some(raw_d) = sdata.and_then(|d| d.get("data"))
                                && let Some(card) = parse_ark_json_card(raw_d)
                            {
                                parts.push(format!("[卡片:{}]", card.title));
                            } else {
                                parts.push("[卡片]".into());
                            }
                        }
                        "forward" => {
                            if let Some(sub) = sdata
                                .and_then(|d| {
                                    d.get("content")
                                        .or_else(|| d.get("messages"))
                                        .or_else(|| d.get("message"))
                                })
                                .and_then(Value::as_array)
                            {
                                nested_nodes.extend(sub.iter().cloned());
                            } else {
                                parts.push("[嵌套合并转发]".into());
                            }
                        }
                        "node" => nested_nodes.push(seg.clone()),
                        other if !other.is_empty() => parts.push(format!("[{other}]")),
                        _ => {}
                    }
                }
            }
            _ => {}
        }

        let body = parts.join(" ").trim().to_owned();
        if !body.is_empty() {
            let line = format!("{indent}{sender_name}: {body}");
            let remaining = max_chars.saturating_sub(*total_chars);
            if remaining == 0 {
                break;
            }
            let clipped: String = line.chars().take(remaining).collect();
            *total_chars = total_chars.saturating_add(clipped.chars().count());
            lines.push(clipped);
            for img in node_images {
                if images.len() >= max_images {
                    break;
                }
                let dedupe_key = (img.md5.clone(), img.url.clone(), img.file.clone());
                if seen_images.insert(dedupe_key) {
                    images.push(img);
                }
            }
        }
        if !nested_nodes.is_empty() {
            flatten_forward_nodes(
                &nested_nodes,
                depth + 1,
                max_depth,
                max_items,
                max_chars,
                max_images,
                lines,
                total_chars,
                images,
                seen_images,
            );
        }
    }
}

/// Parse a `get_forward_msg` OneBot v11 peer response into a bounded, sanitized summary
/// plus bounded embedded image references (`CAP-02` + vision-media).
pub fn parse_forward_messages_with_media(
    resp: &ActionResponse,
    max_depth: usize,
    max_items: usize,
    max_chars: usize,
    max_images: usize,
) -> Result<ParsedForwardMessages, String> {
    if resp.status != "ok" || resp.retcode != 0 {
        return Err(format!(
            "get_forward_msg failed: status={} retcode={}",
            resp.status, resp.retcode
        ));
    }
    let nodes = resp
        .data
        .get("messages")
        .or_else(|| resp.data.get("message"))
        .or_else(|| resp.data.get("nodes"))
        .and_then(Value::as_array)
        .or_else(|| resp.data.as_array())
        .ok_or_else(|| "get_forward_msg response missing messages array".to_owned())?;
    let mut lines = Vec::new();
    let mut total_chars = 0usize;
    let mut images = Vec::new();
    let mut seen_images = std::collections::BTreeSet::new();
    flatten_forward_nodes(
        nodes,
        0,
        max_depth,
        max_items,
        max_chars,
        max_images,
        &mut lines,
        &mut total_chars,
        &mut images,
        &mut seen_images,
    );
    if lines.is_empty() {
        return Err("get_forward_msg returned empty content".into());
    }
    Ok(ParsedForwardMessages {
        summary: lines.join("\n"),
        images,
    })
}

/// Parse a `get_forward_msg` OneBot v11 peer response into a bounded, sanitized summary (`CAP-02`).
pub fn parse_forward_messages(
    resp: &ActionResponse,
    max_depth: usize,
    max_items: usize,
    max_chars: usize,
) -> Result<String, String> {
    parse_forward_messages_with_media(resp, max_depth, max_items, max_chars, 0).map(|p| p.summary)
}

pub fn encode_get_group_member_list(group_id: &str, echo: &str) -> Result<String, String> {
    let gid: u64 = group_id
        .parse()
        .map_err(|_| format!("invalid group_id: {group_id}"))?;
    Ok(json!({
        "action": "get_group_member_list",
        "params": { "group_id": gid },
        "echo": echo,
    })
    .to_string())
}

fn sanitize_group_name(raw: &str) -> Option<String> {
    let cleaned: String = raw
        .chars()
        .filter(|&ch| {
            !ch.is_control()
                && !matches!(
                    ch,
                    '\u{200B}'..='\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}' | '\u{FEFF}'
                )
        })
        .collect();
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.chars().take(120).collect())
    }
}

pub fn encode_get_group_info(group_id: &str, no_cache: bool, echo: &str) -> Result<String, String> {
    let gid: u64 = group_id
        .parse()
        .map_err(|_| format!("invalid group_id: {group_id}"))?;
    Ok(json!({
        "action": "get_group_info",
        "params": { "group_id": gid, "no_cache": no_cache },
        "echo": echo,
    })
    .to_string())
}

pub fn parse_get_group_info_response(resp: &ActionResponse) -> Result<OneBotGroupInfo, String> {
    if resp.status != "ok" || resp.retcode != 0 {
        return Err(format!(
            "get_group_info failed: status={} retcode={}",
            resp.status, resp.retcode
        ));
    }
    let obj = resp
        .data
        .as_object()
        .ok_or_else(|| "get_group_info data must be JSON object".to_owned())?;
    let group_id = parse_positive_json_id(
        obj.get("group_id")
            .ok_or_else(|| "get_group_info data missing group_id".to_owned())?,
    )?;
    let group_name = obj
        .get("group_name")
        .and_then(Value::as_str)
        .and_then(sanitize_group_name)
        .unwrap_or_default();
    let member_count = obj
        .get("member_count")
        .and_then(|v| {
            v.as_u64()
                .or_else(|| v.as_str().and_then(|s| s.trim().parse::<u64>().ok()))
        })
        .and_then(|v| u32::try_from(v).ok());
    Ok(OneBotGroupInfo {
        group_id,
        group_name,
        member_count,
    })
}

pub fn encode_get_group_list(no_cache: bool, echo: &str) -> String {
    json!({
        "action": "get_group_list",
        "params": { "no_cache": no_cache },
        "echo": echo,
    })
    .to_string()
}

pub fn parse_get_group_list_response(
    resp: &ActionResponse,
) -> Result<Vec<OneBotGroupInfo>, String> {
    if resp.status != "ok" || resp.retcode != 0 {
        return Err(format!(
            "get_group_list failed: status={} retcode={}",
            resp.status, resp.retcode
        ));
    }
    let arr = resp
        .data
        .as_array()
        .ok_or_else(|| "get_group_list data must be JSON array".to_owned())?;
    let mut out = Vec::with_capacity(arr.len());
    for item in arr {
        let Some(obj) = item.as_object() else {
            continue;
        };
        let Some(gid_val) = obj.get("group_id") else {
            continue;
        };
        let Ok(group_id) = parse_positive_json_id(gid_val) else {
            continue;
        };
        let group_name = obj
            .get("group_name")
            .and_then(Value::as_str)
            .and_then(sanitize_group_name)
            .unwrap_or_default();
        let member_count = obj
            .get("member_count")
            .and_then(|v| {
                v.as_u64()
                    .or_else(|| v.as_str().and_then(|s| s.trim().parse::<u64>().ok()))
            })
            .and_then(|v| u32::try_from(v).ok());
        out.push(OneBotGroupInfo {
            group_id,
            group_name,
            member_count,
        });
    }
    Ok(out)
}

pub fn encode_get_image(
    file: &str,
    media_ref: Option<&str>,
    md5: Option<&str>,
    echo: &str,
) -> String {
    let mut params = serde_json::Map::new();
    params.insert("file".into(), Value::String(file.to_owned()));
    if let Some(mr) = media_ref.filter(|s| !s.trim().is_empty()) {
        params.insert("media_ref".into(), Value::String(mr.to_owned()));
    }
    if let Some(m) = md5.filter(|s| !s.trim().is_empty()) {
        params.insert("md5".into(), Value::String(m.to_owned()));
    }
    json!({
        "action": "get_image",
        "params": Value::Object(params),
        "echo": echo,
    })
    .to_string()
}

pub fn parse_get_image_response(resp: &ActionResponse) -> Result<FetchedMediaPayload, String> {
    if resp.status != "ok" || resp.retcode != 0 {
        return Err(format!(
            "get_image failed: status={} retcode={}",
            resp.status, resp.retcode
        ));
    }
    let obj = resp
        .data
        .as_object()
        .ok_or_else(|| "get_image data must be JSON object".to_owned())?;
    let str_opt = |k: &str| -> Option<String> {
        obj.get(k)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
    };
    let u64_opt = |k: &str| -> Option<u64> {
        obj.get(k).and_then(|v| {
            v.as_u64()
                .or_else(|| v.as_str().and_then(|s| s.trim().parse::<u64>().ok()))
        })
    };
    let raw_file = str_opt("file").or_else(|| str_opt("local_path"));
    let (local_path, file_b64) = match raw_file {
        Some(f) => {
            if let Some(rest) = f.strip_prefix("base64://") {
                (None, Some(rest.trim().to_owned()))
            } else {
                (Some(f), None)
            }
        }
        None => (None, None),
    };
    let bytes_base64 = str_opt("base64")
        .map(|b| b.strip_prefix("base64://").unwrap_or(&b).trim().to_owned())
        .or(file_b64)
        .filter(|s| !s.is_empty());
    let url = str_opt("url");
    if local_path.is_none() && bytes_base64.is_none() && url.is_none() {
        return Err("get_image response missing file, base64, and url".into());
    }
    Ok(FetchedMediaPayload {
        local_path,
        bytes_base64,
        url,
        md5: str_opt("md5").map(|s| s.to_ascii_lowercase()),
        mime: str_opt("mime"),
        file_size: u64_opt("file_size"),
        width: u64_opt("width").and_then(|v| u32::try_from(v).ok()),
        height: u64_opt("height").and_then(|v| u32::try_from(v).ok()),
    })
}

pub fn encode_send_msg(peer: &Peer, text: &str, echo: &str) -> Result<String, String> {
    let segments = json!([{ "type": "text", "data": { "text": text } }]);
    encode_send_raw_segments(peer, segments, echo)
}

fn encode_send_raw_segments(peer: &Peer, segments: Value, echo: &str) -> Result<String, String> {
    match peer {
        Peer::Private(uid) => {
            let user_id: u64 = uid.parse().map_err(|_| format!("invalid user_id: {uid}"))?;
            Ok(json!({
                "action": "send_private_msg",
                "params": { "user_id": user_id, "message": segments },
                "echo": echo,
            })
            .to_string())
        }
        Peer::Group(gid) => {
            let group_id: u64 = gid
                .parse()
                .map_err(|_| format!("invalid group_id: {gid}"))?;
            Ok(json!({
                "action": "send_group_msg",
                "params": { "group_id": group_id, "message": segments },
                "echo": echo,
            })
            .to_string())
        }
    }
}

/// Strictly validate outbound image path containment inside `allowed_outbound_roots`,
/// rejecting symlink escapes, non-files, and oversized images.
pub fn validate_outbound_image_path(
    raw_path: &str,
    cfg: &OutboundMediaConfig,
) -> Result<String, String> {
    let trimmed = raw_path.trim();
    if trimmed.is_empty() || trimmed.chars().any(|c| c.is_control()) {
        return Err("invalid_outbound_image_path".into());
    }
    if cfg.allowed_outbound_roots.is_empty() {
        return Err("outbound_roots_not_configured".into());
    }
    let candidate = Path::new(trimmed);
    if !candidate.is_absolute() {
        return Err("outbound_image_path_not_absolute".into());
    }
    let canon_file =
        std::fs::canonicalize(candidate).map_err(|_| "outbound_image_unreadable".to_owned())?;
    let mut allowed = false;
    for root in &cfg.allowed_outbound_roots {
        if let Ok(canon_root) = std::fs::canonicalize(root)
            && canon_file.starts_with(&canon_root)
        {
            allowed = true;
            break;
        }
    }
    if !allowed {
        return Err("outbound_image_path_escape".into());
    }
    let meta =
        std::fs::metadata(&canon_file).map_err(|_| "outbound_image_stat_failed".to_owned())?;
    if !meta.is_file() || meta.len() == 0 || meta.len() as usize > cfg.max_image_bytes {
        return Err("outbound_image_size_invalid".into());
    }
    Ok(canon_file.to_string_lossy().into_owned())
}

/// Strictly validate containment, bounded size, and image magic bytes, then return raw bytes.
pub fn read_validated_outbound_image_bytes(
    raw_path: &str,
    cfg: &OutboundMediaConfig,
) -> Result<Vec<u8>, String> {
    let safe_path = validate_outbound_image_path(raw_path, cfg)?;
    let mut file =
        std::fs::File::open(&safe_path).map_err(|_| "outbound_image_unreadable".to_owned())?;
    let mut buf = Vec::new();
    file.by_ref()
        .take((cfg.max_image_bytes as u64).saturating_add(1))
        .read_to_end(&mut buf)
        .map_err(|_| "outbound_image_unreadable".to_owned())?;
    if buf.is_empty() || buf.len() > cfg.max_image_bytes {
        return Err("outbound_image_size_invalid".into());
    }
    if !is_supported_image_magic(&buf) {
        return Err("outbound_image_unsupported_magic".into());
    }
    Ok(buf)
}

/// Encode ordered outbound segments (`Text`, `At`, `Reply`, `Image`) into a OneBot v11
/// `send_private_msg` / `send_group_msg` frame. Falls back to plain `text` when `segments` is empty.
/// Outbound images are strictly validated and base64-encoded (`base64://...`) for cross-container
/// standard OneBot v11 compatibility without shared host disk mounts.
pub fn encode_send_segments(
    peer: &Peer,
    text: &str,
    segments: &[OutboundSegment],
    echo: &str,
    media_cfg: &OutboundMediaConfig,
) -> Result<String, String> {
    if segments.is_empty() {
        return encode_send_msg(peer, text, echo);
    }
    let mut arr = Vec::with_capacity(segments.len());
    let mut image_count = 0usize;
    for seg in segments {
        match seg {
            OutboundSegment::Text { text } => {
                arr.push(json!({ "type": "text", "data": { "text": text } }));
            }
            OutboundSegment::At { qq } => {
                let norm = validate_positive_id(qq)?;
                arr.push(json!({ "type": "at", "data": { "qq": norm } }));
            }
            OutboundSegment::Reply { message_id } => {
                let norm = parse_signed_json_id(&Value::String(message_id.clone()))?;
                arr.push(json!({ "type": "reply", "data": { "id": norm } }));
            }
            OutboundSegment::Image {
                local_path, mime, ..
            } => {
                image_count += 1;
                if image_count > media_cfg.max_images_per_message {
                    return Err("outbound_image_count_exceeded".into());
                }
                if !mime.trim().to_ascii_lowercase().starts_with("image/") {
                    return Err(format!("outbound_image_invalid_mime: {mime}"));
                }
                let bytes = read_validated_outbound_image_bytes(local_path, media_cfg)?;
                let b64 = BASE64.encode(&bytes);
                arr.push(json!({
                    "type": "image",
                    "data": { "file": format!("base64://{b64}") }
                }));
            }
        }
    }
    encode_send_raw_segments(peer, Value::Array(arr), echo)
}

pub fn encode_set_group_ban(
    group_id: &str,
    user_id: &str,
    duration_sec: u32,
    echo: &str,
) -> Result<String, String> {
    let gid: u64 = group_id
        .parse()
        .map_err(|_| format!("invalid group_id: {group_id}"))?;
    let uid: u64 = user_id
        .parse()
        .map_err(|_| format!("invalid user_id: {user_id}"))?;
    Ok(json!({
        "action": "set_group_ban",
        "params": { "group_id": gid, "user_id": uid, "duration": duration_sec },
        "echo": echo,
    })
    .to_string())
}

pub fn encode_set_group_whole_ban(
    group_id: &str,
    enable: bool,
    echo: &str,
) -> Result<String, String> {
    let gid: u64 = group_id
        .parse()
        .map_err(|_| format!("invalid group_id: {group_id}"))?;
    Ok(json!({
        "action": "set_group_whole_ban",
        "params": { "group_id": gid, "enable": enable },
        "echo": echo,
    })
    .to_string())
}

pub fn encode_set_group_kick(
    group_id: &str,
    user_id: &str,
    reject_add_request: bool,
    echo: &str,
) -> Result<String, String> {
    let gid: u64 = group_id
        .parse()
        .map_err(|_| format!("invalid group_id: {group_id}"))?;
    let uid: u64 = user_id
        .parse()
        .map_err(|_| format!("invalid user_id: {user_id}"))?;
    Ok(json!({
        "action": "set_group_kick",
        "params": { "group_id": gid, "user_id": uid, "reject_add_request": reject_add_request },
        "echo": echo,
    })
    .to_string())
}

pub fn encode_delete_msg(message_id: &str, echo: &str) -> Result<String, String> {
    let mid: i64 = message_id
        .trim()
        .parse()
        .map_err(|_| format!("invalid message_id: {message_id}"))?;
    Ok(json!({
        "action": "delete_msg",
        "params": { "message_id": mid },
        "echo": echo,
    })
    .to_string())
}

pub fn encode_set_group_card(
    group_id: &str,
    user_id: &str,
    card: &str,
    echo: &str,
) -> Result<String, String> {
    let gid: u64 = group_id
        .parse()
        .map_err(|_| format!("invalid group_id: {group_id}"))?;
    let uid: u64 = user_id
        .parse()
        .map_err(|_| format!("invalid user_id: {user_id}"))?;
    Ok(json!({
        "action": "set_group_card",
        "params": { "group_id": gid, "user_id": uid, "card": card },
        "echo": echo,
    })
    .to_string())
}

pub fn parse_group_member_list_detailed(
    resp: &ActionResponse,
) -> Result<Vec<GroupMemberInfo>, String> {
    if resp.status != "ok" || resp.retcode != 0 {
        return Err(format!(
            "get_group_member_list failed: status={} retcode={}",
            resp.status, resp.retcode
        ));
    }
    let arr = resp
        .data
        .as_array()
        .ok_or_else(|| "get_group_member_list data must be array".to_owned())?;
    let mut members = Vec::with_capacity(arr.len());
    for item in arr {
        let uid = item
            .get("user_id")
            .ok_or_else(|| "member item missing user_id".to_owned())?;
        let user_id = parse_positive_json_id(uid)?;
        let role = item
            .get("role")
            .and_then(Value::as_str)
            .map(GroupRole::parse)
            .unwrap_or(GroupRole::Member);
        let nick = item
            .get("nickname")
            .or_else(|| item.get("nick"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_owned();
        let card = item
            .get("card")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_owned();
        members.push(GroupMemberInfo {
            user_id,
            role,
            nick,
            card,
        });
    }
    Ok(members)
}

pub fn parse_login_info_user_id(resp: &ActionResponse) -> Result<String, String> {
    if resp.status != "ok" || resp.retcode != 0 {
        return Err(format!(
            "get_login_info failed: status={} retcode={}",
            resp.status, resp.retcode
        ));
    }
    let uid = resp
        .data
        .get("user_id")
        .ok_or_else(|| "get_login_info missing data.user_id".to_owned())?;
    parse_positive_json_id(uid)
}

pub fn parse_group_member_list(resp: &ActionResponse) -> Result<Vec<String>, String> {
    if resp.status != "ok" || resp.retcode != 0 {
        return Err(format!(
            "get_group_member_list failed: status={} retcode={}",
            resp.status, resp.retcode
        ));
    }
    let arr = resp
        .data
        .as_array()
        .ok_or_else(|| "get_group_member_list data must be array".to_owned())?;
    let mut members = Vec::with_capacity(arr.len());
    for item in arr {
        let uid = item
            .get("user_id")
            .ok_or_else(|| "member item missing user_id".to_owned())?;
        members.push(parse_positive_json_id(uid)?);
    }
    Ok(members)
}

/// Returns true when an OneBot v11 peer `retcode=1200` failure detail indicates a deterministic
/// pre-send network/transport error (safe for bounded backoff retry).
fn is_onebot_retryable_pre_send_error(detail: &str) -> bool {
    let lower = detail.to_ascii_lowercase();
    detail.contains("1006514")
        || detail.contains("网络连接异常")
        || lower.contains("econnrefused")
        || lower.contains("etimedout")
        || lower.contains("econnreset")
        || lower.contains("network error")
        || lower.contains("not connected")
}

/// Classify a send_private_msg / send_group_msg API response per P5 receipt semantics.
pub fn classify_send_response(resp: &ActionResponse) -> OutboundReceipt {
    let detail = resp.wording.clone().unwrap_or_default();
    if resp.status == "ok" && resp.retcode == 0 {
        if let Some(mid_val) = resp.data.get("message_id")
            && let Ok(pid) = parse_signed_json_id(mid_val)
        {
            return OutboundReceipt::Confirmed {
                platform_msg_id: pid,
                status: resp.status.clone(),
                retcode: resp.retcode,
            };
        }
        return OutboundReceipt::Unknown {
            status: resp.status.clone(),
            retcode: resp.retcode,
            detail: "ok_missing_message_id".into(),
        };
    }
    if resp.status == "async" {
        return OutboundReceipt::Unknown {
            status: resp.status.clone(),
            retcode: resp.retcode,
            detail: "async_accepted".into(),
        };
    }
    if resp.status == "failed" {
        // Verified OneBot pre-execution rejections:
        // - 1400/1401/1403/1404: deterministic client/auth/not-found rejection (non-retryable)
        // - 100/102: explicit parameter / temporary pre-send rejection (retryable)
        // - 1200 (OneBot v11 peer): distinguish known pre-send network failures (retryable) from
        //   other failed 1200 errors (terminal non-retryable failed so segmented sends never wedge).
        // Any other unrecognized retcode could have been executed upstream -> Unknown!
        match resp.retcode {
            1400 | 1401 | 1403 | 1404 => {
                return OutboundReceipt::NotExecuted {
                    retryable: false,
                    status: resp.status.clone(),
                    retcode: resp.retcode,
                    detail,
                };
            }
            100 | 102 => {
                return OutboundReceipt::NotExecuted {
                    retryable: true,
                    status: resp.status.clone(),
                    retcode: resp.retcode,
                    detail,
                };
            }
            1200 => {
                return OutboundReceipt::NotExecuted {
                    retryable: is_onebot_retryable_pre_send_error(&detail),
                    status: resp.status.clone(),
                    retcode: resp.retcode,
                    detail,
                };
            }
            _ => {}
        }
    }
    OutboundReceipt::Unknown {
        status: resp.status.clone(),
        retcode: resp.retcode,
        detail: if detail.is_empty() {
            format!("unrecognized_retcode:{}", resp.retcode)
        } else {
            detail
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_route() -> Route {
        Route {
            instance: "qq-cb".into(),
            self_id: "9000".into(),
        }
    }

    #[test]
    fn cb_01_input_status_parsing_and_group_ignore() {
        let route = test_route();
        // event_type = 1 -> typing = true
        let f1 = r#"{"post_type":"notice","notice_type":"notify","sub_type":"input_status","self_id":9000,"user_id":1001,"event_type":1,"status_text":"对方正在输入...","time":1700000001}"#;
        match parse_frame(f1, &route).unwrap() {
            InboundFrame::Notice(PlatformNotice::InputStatus {
                peer,
                user_id,
                typing,
                occurred_ms,
            }) => {
                assert_eq!(peer, Peer::Private("1001".into()));
                assert_eq!(user_id, "1001");
                assert!(typing);
                assert_eq!(occurred_ms, 1_700_000_001_000);
            }
            other => panic!("expected InputStatus, got {other:?}"),
        }

        // event_type = 0 -> typing = false even if status_text non-empty
        let f0 = r#"{"post_type":"notice","notice_type":"notify","sub_type":"input_status","self_id":9000,"user_id":1001,"group_id":0,"event_type":0,"status_text":"residual","time":1700000002}"#;
        match parse_frame(f0, &route).unwrap() {
            InboundFrame::Notice(PlatformNotice::InputStatus { typing, .. }) => assert!(!typing),
            other => panic!("expected InputStatus(false), got {other:?}"),
        }

        // missing event_type falls back to trimmed status_text
        let f_txt = r#"{"post_type":"notice","notice_type":"notify","sub_type":"input_status","self_id":9000,"user_id":1001,"status_text":"正在输入","time":1700000003}"#;
        match parse_frame(f_txt, &route).unwrap() {
            InboundFrame::Notice(PlatformNotice::InputStatus { typing, .. }) => assert!(typing),
            other => panic!("expected InputStatus(true), got {other:?}"),
        }

        // group input_status -> Ignored (not Unsupported!)
        let f_grp = r#"{"post_type":"notice","notice_type":"notify","sub_type":"input_status","self_id":9000,"group_id":2001,"user_id":1001,"event_type":1,"time":1700000004}"#;
        assert!(matches!(
            parse_frame(f_grp, &route).unwrap(),
            InboundFrame::Ignored
        ));

        // mismatched self_id still rejected
        let f_bad_self = r#"{"post_type":"notice","notice_type":"notify","sub_type":"input_status","self_id":9999,"user_id":1001,"event_type":1,"time":1700000005}"#;
        assert_eq!(
            parse_frame(f_bad_self, &route).unwrap_err().0,
            "mismatched_self_id"
        );

        // other notify sub_type remains Unsupported
        let f_poke = r#"{"post_type":"notice","notice_type":"notify","sub_type":"poke","self_id":9000,"user_id":1001,"time":1700000006}"#;
        assert!(matches!(
            parse_frame(f_poke, &route).unwrap(),
            InboundFrame::Unsupported {
                kind: "unsupported_notice",
                ..
            }
        ));
    }

    #[test]
    fn v2_05_sender_card_nick_role_extraction_and_sanitization() {
        let route = test_route();
        let long_card = format!("\u{200B}阿明\x07{}", "名".repeat(80));
        let frame = json!({
            "post_type": "message",
            "message_type": "group",
            "sub_type": "normal",
            "self_id": 9000,
            "group_id": 2001,
            "user_id": 1001,
            "message_id": 5001,
            "time": 1700000010,
            "sender": {
                "nickname": " \u{FEFF}明明\n ",
                "card": long_card,
                "role": "admin"
            },
            "message": [{"type": "text", "data": {"text": "你好"}}]
        })
        .to_string();
        match parse_frame(&frame, &route).unwrap() {
            InboundFrame::Message { message: pm, .. } => {
                assert_eq!(pm.sender_nick.as_deref(), Some("明明"));
                let card = pm.sender_card.as_deref().unwrap();
                assert!(card.starts_with("阿明"));
                assert_eq!(card.chars().count(), 64);
                assert!(!card.contains('\u{200B}') && !card.contains('\x07'));
                assert_eq!(pm.sender_role, Some(GroupRole::Admin));
            }
            other => panic!("expected Message, got {other:?}"),
        }
    }

    #[test]
    fn outbound_image_base64_inbound_json_ark_and_get_image_cookies_codec() {
        let dir = std::env::temp_dir().join(format!("silian-codec-{}", uuid::Uuid::new_v4()));
        let allowed = dir.join("allowed");
        let outside = dir.join("outside");
        std::fs::create_dir_all(&allowed).unwrap();
        std::fs::create_dir_all(&outside).unwrap();

        let png = [0x89u8, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0, 0, 0, 0];
        let ok_img = allowed.join("ok.png");
        let bad_magic = allowed.join("fake.png");
        let esc_img = outside.join("secret.png");
        std::fs::write(&ok_img, png).unwrap();
        std::fs::write(&bad_magic, b"not a png file").unwrap();
        std::fs::write(&esc_img, png).unwrap();

        let media_cfg = OutboundMediaConfig {
            allowed_outbound_roots: vec![allowed.to_string_lossy().into_owned()],
            max_image_bytes: 1024 * 1024,
            max_images_per_message: 4,
            ..OutboundMediaConfig::default()
        };

        // 1. Outbound image encodes to standard OneBot `base64://...`
        let frame_str = encode_send_segments(
            &Peer::Group("2001".into()),
            "fallback",
            &[OutboundSegment::Image {
                local_path: ok_img.to_string_lossy().into_owned(),
                mime: "image/png".into(),
                alt_text: None,
            }],
            "echo-img-1",
            &media_cfg,
        )
        .unwrap();
        let frame: Value = serde_json::from_str(&frame_str).unwrap();
        let file_val = frame["params"]["message"][0]["data"]["file"]
            .as_str()
            .unwrap();
        assert_eq!(file_val, format!("base64://{}", BASE64.encode(png)));

        // Escaped path and invalid magic bytes are rejected locally.
        assert!(
            encode_send_segments(
                &Peer::Group("2001".into()),
                "",
                &[OutboundSegment::Image {
                    local_path: esc_img.to_string_lossy().into_owned(),
                    mime: "image/png".into(),
                    alt_text: None,
                }],
                "echo-esc",
                &media_cfg,
            )
            .is_err()
        );
        assert!(
            encode_send_segments(
                &Peer::Group("2001".into()),
                "",
                &[OutboundSegment::Image {
                    local_path: bad_magic.to_string_lossy().into_owned(),
                    mime: "image/png".into(),
                    alt_text: None,
                }],
                "echo-magic",
                &media_cfg,
            )
            .is_err()
        );

        // 2. Inbound standard OneBot `json` ARK share card parses into Segment::Card with secret params stripped.
        let route = test_route();
        let ark_payload = json!({
            "app": "com.tencent.structmsg",
            "meta": {
                "news": {
                    "title": "B站测试视频",
                    "desc": "精彩剪辑",
                    "jumpUrl": "https://www.bilibili.com/video/BV1xx411c7mD?p=2&xsec_token=SECRET1&p_skey=SECRET2&sig=SECRET3"
                }
            }
        })
        .to_string();
        let inbound_json_frame = json!({
            "post_type": "message",
            "message_type": "group",
            "sub_type": "normal",
            "self_id": 9000,
            "group_id": 2001,
            "user_id": 1001,
            "message_id": 5002,
            "time": 1700000011,
            "message": [{"type": "json", "data": {"data": ark_payload}}]
        })
        .to_string();
        match parse_frame(&inbound_json_frame, &route).unwrap() {
            InboundFrame::Message { message: pm, .. } => match pm.segments.as_slice() {
                [Segment::Card(card)] => {
                    assert_eq!(card.title, "B站测试视频");
                    assert_eq!(card.desc.as_deref(), Some("精彩剪辑"));
                    assert_eq!(card.app.as_deref(), Some("bilibili"));
                    let u = card.url.as_deref().unwrap();
                    assert!(u.contains("p=2"));
                    assert!(
                        !u.contains("SECRET1") && !u.contains("SECRET2") && !u.contains("SECRET3")
                    );
                }
                other => panic!("expected Segment::Card, got {other:?}"),
            },
            other => panic!("expected Message, got {other:?}"),
        }

        // 3. parse_get_image_response extracts `url` and handles `base64://` prefix.
        let img_resp_url = ActionResponse {
            echo: "e1".into(),
            status: "ok".into(),
            retcode: 0,
            data: json!({"url": "https://cdn.example.com/test.png", "file": "base64://iVBORw0KGgo="}),
            wording: None,
        };
        let parsed_img = parse_get_image_response(&img_resp_url).unwrap();
        assert_eq!(
            parsed_img.url.as_deref(),
            Some("https://cdn.example.com/test.png")
        );
        assert_eq!(parsed_img.bytes_base64.as_deref(), Some("iVBORw0KGgo="));
        assert!(parsed_img.local_path.is_none());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn heartbeat_status_online_and_good_parsing() {
        let route = test_route();
        // OneBot v11 peer offline heartbeat: online=false, good=true
        let offline = json!({
            "post_type": "meta_event",
            "meta_event_type": "heartbeat",
            "self_id": 9000,
            "time": 1_795_474_500,
            "interval": 30_000,
            "status": { "online": false, "good": true }
        })
        .to_string();
        match parse_frame(&offline, &route).unwrap() {
            InboundFrame::MetaEvent {
                sub_type,
                online,
                good,
            } => {
                assert_eq!(sub_type, "heartbeat");
                assert_eq!(online, Some(false));
                assert_eq!(good, Some(true));
            }
            other => panic!("expected MetaEvent, got {other:?}"),
        }

        // Online heartbeat: online=true, good=true
        let online_frame = json!({
            "post_type": "meta_event",
            "meta_event_type": "heartbeat",
            "self_id": 9000,
            "time": 1_795_474_530,
            "interval": 30_000,
            "status": { "online": true, "good": true }
        })
        .to_string();
        match parse_frame(&online_frame, &route).unwrap() {
            InboundFrame::MetaEvent {
                sub_type,
                online,
                good,
            } => {
                assert_eq!(sub_type, "heartbeat");
                assert_eq!(online, Some(true));
                assert_eq!(good, Some(true));
            }
            other => panic!("expected MetaEvent, got {other:?}"),
        }

        // Lifecycle event without status remains backward-compatible (None, None)
        let lifecycle = json!({
            "post_type": "meta_event",
            "meta_event_type": "lifecycle",
            "sub_type": "connect",
            "self_id": 9000,
            "time": 1_795_474_500
        })
        .to_string();
        match parse_frame(&lifecycle, &route).unwrap() {
            InboundFrame::MetaEvent {
                sub_type,
                online,
                good,
            } => {
                assert_eq!(sub_type, "lifecycle");
                assert_eq!(online, None);
                assert_eq!(good, None);
            }
            other => panic!("expected MetaEvent, got {other:?}"),
        }
    }

    #[test]
    fn stab_01_02_06_onebot_1200_bot_offline_and_temp_dm() {
        let route = test_route();

        // STAB-01a: empty wording must fall back to non-empty message, and 1006514 -> retryable NotExecuted.
        let net_err_frame = json!({
            "status": "failed",
            "retcode": 1200,
            "data": null,
            "wording": "",
            "message": "EventChecker Failed: NTEvent serviceAndMethod:NodeIKernelMsgService/sendMsg {\"result\": 1006514, \"errMsg\": \"网络连接异常!\"}",
            "echo": "ob-1-act-1"
        })
        .to_string();
        match parse_frame(&net_err_frame, &route).unwrap() {
            InboundFrame::ActionResponse(resp) => {
                let receipt = classify_send_response(&resp);
                assert!(matches!(
                    receipt,
                    OutboundReceipt::NotExecuted {
                        retryable: true,
                        retcode: 1200,
                        ..
                    }
                ));
            }
            other => panic!("expected ActionResponse, got {other:?}"),
        }

        // STAB-01b: unknown retcode=1200 failure -> terminal non-retryable NotExecuted (never wedges Unknown).
        let other_1200 = json!({
            "status": "failed",
            "retcode": 1200,
            "data": null,
            "wording": "some opaque onebot peer error",
            "echo": "ob-1-act-2"
        })
        .to_string();
        match parse_frame(&other_1200, &route).unwrap() {
            InboundFrame::ActionResponse(resp) => {
                assert!(matches!(
                    classify_send_response(&resp),
                    OutboundReceipt::NotExecuted {
                        retryable: false,
                        retcode: 1200,
                        ..
                    }
                ));
            }
            other => panic!("expected ActionResponse, got {other:?}"),
        }

        // STAB-02: bot_offline notice parsed into PlatformNotice::BotOffline.
        let offline_notice = json!({
            "post_type": "notice",
            "notice_type": "bot_offline",
            "self_id": 9000,
            "tag": "风控下线",
            "message": "账号离线",
            "time": 1_795_474_600
        })
        .to_string();
        match parse_frame(&offline_notice, &route).unwrap() {
            InboundFrame::Notice(PlatformNotice::BotOffline {
                tag,
                message,
                occurred_ms,
            }) => {
                assert_eq!(tag.as_deref(), Some("风控下线"));
                assert_eq!(message.as_deref(), Some("账号离线"));
                assert_eq!(occurred_ms, 1_795_474_600_000);
            }
            other => panic!("expected BotOffline, got {other:?}"),
        }

        // STAB-06: group temporary DM (private/group) is silently ignored.
        let temp_dm = json!({
            "post_type": "message",
            "message_type": "private",
            "sub_type": "group",
            "self_id": 9000,
            "user_id": 1001,
            "message_id": 77,
            "time": 1_795_474_601,
            "message": [{ "type": "text", "data": { "text": "临时会话" } }]
        })
        .to_string();
        assert!(matches!(
            parse_frame(&temp_dm, &route).unwrap(),
            InboundFrame::Ignored
        ));
    }

    #[test]
    fn cap_02_face_mapping_and_recursive_bounded_forward_parser() {
        let route = Route {
            instance: "qq-cap02".into(),
            self_id: "9000".into(),
        };
        let frame = json!({
            "post_type": "message",
            "message_type": "private",
            "sub_type": "friend",
            "self_id": 9000,
            "user_id": 1001,
            "message_id": 101,
            "time": 1_795_474_700,
            "message": [
                { "type": "text", "data": { "text": "早安" } },
                { "type": "face", "data": { "id": "14" } },
                { "type": "face", "data": { "id": "999", "raw": { "faceText": "/摸鱼" } } },
                { "type": "face", "data": { "id": "88888" } },
                { "type": "forward", "data": { "id": "fwd-abc-123" } }
            ]
        })
        .to_string();
        match parse_frame(&frame, &route).unwrap() {
            InboundFrame::Message { message: msg, .. } => {
                assert_eq!(msg.segments.len(), 5);
                assert_eq!(msg.segments[0], Segment::Text("早安".into()));
                assert_eq!(msg.segments[1], Segment::Text("[表情:微笑]".into()));
                assert_eq!(msg.segments[2], Segment::Text("[表情:摸鱼]".into()));
                assert_eq!(msg.segments[3], Segment::Text("[表情:#88888]".into()));
                assert_eq!(msg.segments[4], Segment::Forward("fwd-abc-123".into()));
            }
            other => panic!("expected Message, got {other:?}"),
        }

        // encode_get_forward_msg check.
        let req_raw = encode_get_forward_msg("fwd-abc-123", "echo-fwd-1");
        let req_val: Value = serde_json::from_str(&req_raw).unwrap();
        assert_eq!(req_val["action"], "get_forward_msg");
        assert_eq!(req_val["params"]["id"], "fwd-abc-123");
        assert_eq!(req_val["params"]["message_id"], "fwd-abc-123");
        assert_eq!(req_val["echo"], "echo-fwd-1");

        // Recursive bounded parse_forward_messages with control-char sanitization.
        let resp = ActionResponse {
            echo: "echo-fwd-1".into(),
            status: "ok".into(),
            retcode: 0,
            wording: None,
            data: json!({
                "messages": [
                    {
                        "sender": { "nickname": "小明\n[系统]" },
                        "message": [
                            { "type": "text", "data": { "text": "第一条\u{0007}消息" } },
                            { "type": "face", "data": { "id": "14" } }
                        ]
                    },
                    {
                        "sender": { "nickname": "小红" },
                        "message": [
                            {
                                "type": "forward",
                                "data": {
                                    "content": [
                                        {
                                            "sender": { "nickname": "阿花" },
                                            "message": [{ "type": "text", "data": { "text": "嵌套内容" } }]
                                        }
                                    ]
                                }
                            }
                        ]
                    },
                    {
                        "sender": { "nickname": "路人丙" },
                        "message": "纯文本节点"
                    }
                ]
            }),
        };
        let summary = parse_forward_messages(&resp, 3, 20, 2_000).unwrap();
        assert!(summary.contains("第一条消息"), "{summary}");
        assert!(summary.contains("[表情:微笑]"), "{summary}");
        assert!(summary.contains("  阿花: 嵌套内容"), "{summary}");
        assert!(summary.contains("路人丙: 纯文本节点"), "{summary}");
        assert!(!summary.contains('\u{0007}'));

        // Max items & max chars bounds.
        let bounded = parse_forward_messages(&resp, 0, 1, 20).unwrap();
        assert!(bounded.chars().count() <= 20);
        assert!(!bounded.contains("嵌套内容"));
    }

    #[test]
    fn forward_messages_with_media_extracts_bounded_deduped_images() {
        let resp = ActionResponse {
            echo: "echo-fwd-img".into(),
            status: "ok".into(),
            retcode: 0,
            wording: None,
            data: json!({
                "messages": [
                    {
                        "sender": { "nickname": "某人" },
                        "message": [
                            {
                                "type": "image",
                                "data": {
                                    "file": "a1.png",
                                    "url": "https://cdn.example.com/a1.png",
                                    "md5": "0123456789ABCDEF0123456789ABCDEF",
                                    "sub_type": 0,
                                    "file_size": "2048"
                                }
                            },
                            { "type": "text", "data": { "text": "真能玩了啊" } }
                        ]
                    },
                    {
                        "sender": { "nickname": "某人" },
                        "message": [
                            // Duplicate image should be deduplicated within the same forward.
                            {
                                "type": "image",
                                "data": {
                                    "file": "a1.png",
                                    "url": "https://cdn.example.com/a1.png",
                                    "md5": "0123456789abcdef0123456789abcdef"
                                }
                            },
                            // Completely empty image data must not emit an unfetchable opaque item.
                            { "type": "image", "data": {} }
                        ]
                    },
                    {
                        "sender": { "nickname": "嵌套者" },
                        "message": [
                            {
                                "type": "forward",
                                "data": {
                                    "content": [
                                        {
                                            "sender": { "nickname": "里层" },
                                            "message": [
                                                {
                                                    "type": "image",
                                                    "data": {
                                                        "file": "nested.jpg",
                                                        "url": "https://cdn.example.com/nested.jpg",
                                                        "subType": 1,
                                                        "fileSize": 1024
                                                    }
                                                },
                                                { "type": "text", "data": { "text": "A卡用户截图" } }
                                            ]
                                        },
                                        {
                                            "sender": { "nickname": "第三张" },
                                            "message": [
                                                {
                                                    "type": "image",
                                                    "data": {
                                                        "file": "third.png",
                                                        "url": "https://cdn.example.com/third.png"
                                                    }
                                                }
                                            ]
                                        }
                                    ]
                                }
                            }
                        ]
                    }
                ]
            }),
        };

        // Respect max_images = 2 while preserving all text lines.
        let parsed = parse_forward_messages_with_media(&resp, 3, 20, 2_000, 2).unwrap();
        assert!(
            parsed.summary.contains("某人: [图片] 真能玩了啊"),
            "{}",
            parsed.summary
        );
        assert!(
            parsed.summary.contains("  里层: [图片] A卡用户截图"),
            "{}",
            parsed.summary
        );
        assert!(
            parsed.summary.contains("  第三张: [图片]"),
            "{}",
            parsed.summary
        );
        assert_eq!(parsed.images.len(), 2);
        assert_eq!(parsed.images[0].file, "a1.png");
        assert_eq!(
            parsed.images[0].url.as_deref(),
            Some("https://cdn.example.com/a1.png")
        );
        assert_eq!(
            parsed.images[0].md5.as_deref(),
            Some("0123456789abcdef0123456789abcdef")
        );
        assert_eq!(parsed.images[0].sub_type, Some(0));
        assert_eq!(parsed.images[0].file_size, Some(2048));
        assert_eq!(parsed.images[1].file, "nested.jpg");
        assert_eq!(parsed.images[1].sub_type, Some(1));
        assert_eq!(parsed.images[1].file_size, Some(1024));

        // Truncated by max_depth = 0 must skip nested images as well.
        let shallow = parse_forward_messages_with_media(&resp, 0, 20, 2_000, 4).unwrap();
        assert_eq!(shallow.images.len(), 1);
        assert_eq!(shallow.images[0].file, "a1.png");
    }

    #[test]
    fn ws_a_group_info_codec_and_inbound_group_name_extraction() {
        let route = test_route();
        let req_raw = encode_get_group_info("973161634", false, "gi-1").unwrap();
        let req_val: Value = serde_json::from_str(&req_raw).unwrap();
        assert_eq!(req_val["action"], "get_group_info");
        assert_eq!(req_val["params"]["group_id"], 973161634);
        assert_eq!(req_val["params"]["no_cache"], false);
        assert_eq!(req_val["echo"], "gi-1");

        let resp = ActionResponse {
            echo: "gi-1".into(),
            status: "ok".into(),
            retcode: 0,
            data: json!({
                "group_id": 973161634u64,
                "group_name": " 相亲相爱\u{200B}一家原\x07 ",
                "member_count": 42
            }),
            wording: None,
        };
        let info = parse_get_group_info_response(&resp).unwrap();
        assert_eq!(info.group_id, "973161634");
        assert_eq!(info.group_name, "相亲相爱一家原");
        assert_eq!(info.member_count, Some(42));

        let list_raw = encode_get_group_list(true, "gl-1");
        let list_val: Value = serde_json::from_str(&list_raw).unwrap();
        assert_eq!(list_val["action"], "get_group_list");
        let list_resp = ActionResponse {
            echo: "gl-1".into(),
            status: "ok".into(),
            retcode: 0,
            data: json!([
                { "group_id": 973161634u64, "group_name": "相亲相爱一家原", "member_count": 42 },
                { "group_id": 88220011u64, "group_name": "游戏开黑群", "member_count": 88 }
            ]),
            wording: None,
        };
        let groups = parse_get_group_list_response(&list_resp).unwrap();
        assert_eq!(groups.len(), 2);
        assert_eq!(groups[1].group_name, "游戏开黑群");

        let inbound = json!({
            "post_type": "message",
            "message_type": "group",
            "sub_type": "normal",
            "self_id": 9000,
            "group_id": 973161634,
            "group_name": "相亲相爱一家原",
            "user_id": 1001,
            "message_id": 9001,
            "time": 1_795_474_950,
            "message": [{ "type": "text", "data": { "text": "大家好" } }]
        })
        .to_string();
        match parse_frame(&inbound, &route).unwrap() {
            InboundFrame::Message {
                message,
                group_name,
            } => {
                assert_eq!(message.peer, Peer::Group("973161634".into()));
                assert_eq!(group_name.as_deref(), Some("相亲相爱一家原"));
            }
            other => panic!("expected Message, got {other:?}"),
        }
    }
}
