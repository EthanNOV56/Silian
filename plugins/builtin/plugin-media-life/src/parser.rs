//! Pure-Rust parsers for media links, QQ ARK share cards, LRC lyrics,
//! Xiaohongshu SSR HTML, OpenGraph metadata, NetEase ranking, Bilibili WBI MD5,
//! and virtual-clock timezone formatting (zero regex, zero unsafe, zero panics).

use crate::types::{MediaSourceKind, ParsedMedia, ParsedReference, TranscriptSegment};
use serde_json::Value;
use silian_memory::sha256_hex;
use std::collections::BTreeMap;

const SHORT_URL_HOSTS: &[&str] = &[
    "b23.tv",
    "bili2233.cn",
    "xhslink.com",
    "xhslink.cn",
    "163cn.tv",
];

const CREDIT_PREFIXES: &[&str] = &[
    "作词",
    "作曲",
    "编曲",
    "制作人",
    "混音",
    "录音",
    "和声",
    "母带",
    "吉他",
    "弦乐",
    "监制",
    "出品",
    "和音",
    "后期",
    "原曲",
    "OP",
    "SP",
];

const WBI_MIXIN: [usize; 64] = [
    46, 47, 18, 2, 53, 8, 23, 32, 15, 50, 10, 31, 58, 3, 45, 35, 27, 43, 5, 49, 33, 9, 42, 19, 29,
    28, 14, 39, 12, 38, 41, 13, 37, 48, 7, 16, 24, 55, 40, 61, 26, 17, 0, 1, 60, 51, 30, 4, 22, 25,
    54, 21, 56, 59, 6, 63, 57, 62, 11, 36, 20, 34, 44, 52,
];

const MIN_CALENDAR_TS_MS: i64 = 946_684_800_000;

pub fn truncate_chars(s: &str, max_chars: usize) -> String {
    s.chars().take(max_chars).collect()
}

pub fn format_clock(seconds: u32) -> String {
    let mm = seconds / 60;
    let ss = seconds % 60;
    let hh = mm / 60;
    let rem_mm = mm % 60;
    if hh > 0 {
        format!("{hh:02}:{rem_mm:02}:{ss:02}")
    } else {
        format!("{rem_mm:02}:{ss:02}")
    }
}

pub fn decode_html_entities(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(amp_idx) = rest.find('&') {
        if let Some(prefix) = rest.get(..amp_idx) {
            out.push_str(prefix);
        }
        let Some(after_amp) = rest.get(amp_idx + 1..) else {
            break;
        };
        if let Some(semi_idx) = after_amp.find(';')
            && semi_idx <= 12
            && let Some(ent) = after_amp.get(..semi_idx)
            && let Some(decoded) = decode_single_entity(ent)
        {
            out.push_str(&decoded);
            rest = after_amp.get(semi_idx + 1..).unwrap_or("");
            continue;
        }
        out.push('&');
        rest = after_amp;
    }
    out.push_str(rest);
    out
}

fn decode_single_entity(ent: &str) -> Option<String> {
    match ent {
        "amp" => Some("&".into()),
        "lt" => Some("<".into()),
        "gt" => Some(">".into()),
        "quot" => Some("\"".into()),
        "apos" => Some("'".into()),
        "nbsp" => Some(" ".into()),
        _ => {
            if let Some(hex) = ent.strip_prefix("#x").or_else(|| ent.strip_prefix("#X"))
                && let Ok(code) = u32::from_str_radix(hex, 16)
                && let Some(ch) = char::from_u32(code)
            {
                return Some(ch.to_string());
            }
            if let Some(dec) = ent.strip_prefix('#')
                && let Ok(code) = dec.parse::<u32>()
                && let Some(ch) = char::from_u32(code)
            {
                return Some(ch.to_string());
            }
            None
        }
    }
}

pub fn plain_text(raw: &str) -> String {
    let decoded = decode_html_entities(raw);
    let mut stripped = String::with_capacity(decoded.len());
    let mut in_tag = false;
    for ch in decoded.chars() {
        if ch == '<' {
            in_tag = true;
            stripped.push(' ');
        } else if ch == '>' {
            in_tag = false;
            stripped.push(' ');
        } else if !in_tag {
            stripped.push(ch);
        }
    }
    stripped.split_whitespace().collect::<Vec<_>>().join(" ")
}

pub fn percent_decode_lossy(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0usize;
    while let Some(&b) = bytes.get(i) {
        if b == b'%'
            && let (Some(&h1), Some(&h2)) = (bytes.get(i + 1), bytes.get(i + 2))
            && let (Some(n1), Some(n2)) = (hex_nibble(h1), hex_nibble(h2))
        {
            out.push((n1 << 4) | n2);
            i += 3;
            continue;
        }
        out.push(b);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

pub fn is_short_url_host(host: &str) -> bool {
    let low = host.trim().to_ascii_lowercase();
    SHORT_URL_HOSTS
        .iter()
        .any(|h| low == *h || low.ends_with(&format!(".{h}")))
}

pub fn extract_urls(text: &str) -> Vec<String> {
    let normalized = text.replace("\\/", "/");
    let mut urls = Vec::new();
    let mut search = normalized.as_str();
    while let Some(pos) = find_http_start(search) {
        let Some(slice) = search.get(pos..) else {
            break;
        };
        let end = slice
            .find(|c: char| {
                c.is_whitespace() || matches!(c, '"' | '\'' | '<' | '>' | '\\' | '\u{3000}')
            })
            .unwrap_or(slice.len());
        if let Some(raw_url) = slice.get(..end) {
            let cleaned = raw_url.trim_end_matches([
                '.', ',', ';', ':', '!', '?', ')', ']', '}', '，', '。', '；', '：', '！', '？',
                '）', '》', '】',
            ]);
            if cleaned.starts_with("http://") || cleaned.starts_with("https://") {
                urls.push(cleaned.to_owned());
            }
        }
        search = slice.get(end..).unwrap_or("");
    }
    urls
}

fn find_http_start(s: &str) -> Option<usize> {
    let low = s.to_ascii_lowercase();
    let a = low.find("https://");
    let b = low.find("http://");
    match (a, b) {
        (Some(x), Some(y)) => Some(x.min(y)),
        (Some(x), None) => Some(x),
        (None, Some(y)) => Some(y),
        (None, None) => None,
    }
}

/// Extract a share title, description, and URL from a raw QQ ARK JSON card if `raw` is JSON.
pub fn extract_ark_card_hints(raw: &str) -> Option<(String, String, Option<String>)> {
    let trimmed = raw.trim();
    if !trimmed.starts_with('{') {
        return None;
    }
    let val: Value = serde_json::from_str(trimmed).ok()?;
    let root = val.as_object()?;
    let mut title = String::new();
    let mut desc = String::new();
    let mut url: Option<String> = None;

    if let Some(meta) = root.get("meta").and_then(Value::as_object) {
        for key in ["detail_1", "news", "music", "miniapp", "contact"] {
            let Some(sec) = meta.get(key).and_then(Value::as_object) else {
                continue;
            };
            if title.is_empty() {
                title = sec
                    .get("title")
                    .and_then(Value::as_str)
                    .or_else(|| sec.get("desc").and_then(Value::as_str))
                    .map(plain_text)
                    .unwrap_or_default();
            }
            if desc.is_empty() {
                desc = sec
                    .get("desc")
                    .and_then(Value::as_str)
                    .map(plain_text)
                    .unwrap_or_default();
            }
            if url.is_none() {
                url = ["qqdocurl", "jumpUrl", "url", "musicUrl"]
                    .iter()
                    .find_map(|k| sec.get(*k).and_then(Value::as_str))
                    .map(|u| u.replace("\\/", "/").trim().to_owned())
                    .filter(|u| u.starts_with("http://") || u.starts_with("https://"));
            }
            if !title.is_empty() && url.is_some() {
                break;
            }
        }
    }
    if title.is_empty() {
        title = root
            .get("prompt")
            .and_then(Value::as_str)
            .map(plain_text)
            .unwrap_or_default();
    }
    if title.is_empty() && desc.is_empty() && url.is_none() {
        return None;
    }
    Some((truncate_chars(&title, 160), truncate_chars(&desc, 400), url))
}

fn find_bili_bv(text: &str) -> Option<String> {
    let bytes = text.as_bytes();
    let mut i = 0usize;
    while i + 12 <= bytes.len() {
        if bytes.get(i) == Some(&b'B') && bytes.get(i + 1) == Some(&b'V') {
            let prev_ok = i == 0 || !bytes.get(i - 1).is_some_and(u8::is_ascii_alphanumeric);
            let next_ok =
                i + 12 == bytes.len() || !bytes.get(i + 12).is_some_and(u8::is_ascii_alphanumeric);
            let tail_ok = bytes
                .get(i + 2..i + 12)
                .is_some_and(|s| s.iter().all(u8::is_ascii_alphanumeric));
            if prev_ok && next_ok && tail_ok {
                return text.get(i..i + 12).map(str::to_owned);
            }
        }
        i += 1;
    }
    None
}

fn find_bili_av(text: &str) -> Option<String> {
    let bytes = text.as_bytes();
    let mut i = 0usize;
    while i + 3 <= bytes.len() {
        let is_av = matches!(bytes.get(i), Some(b'a' | b'A'))
            && matches!(bytes.get(i + 1), Some(b'v' | b'V'));
        if is_av {
            let prev_ok = i == 0 || !bytes.get(i - 1).is_some_and(u8::is_ascii_alphanumeric);
            if prev_ok {
                let mut end = i + 2;
                while bytes.get(end).is_some_and(u8::is_ascii_digit) {
                    end += 1;
                }
                let next_ok =
                    end == bytes.len() || !bytes.get(end).is_some_and(u8::is_ascii_alphanumeric);
                if end > i + 2
                    && next_ok
                    && let Some(digits) = text.get(i + 2..end)
                {
                    return Some(format!("av{digits}"));
                }
            }
        }
        i += 1;
    }
    None
}

fn find_netease_song_id(text: &str) -> Option<String> {
    let low = text.to_ascii_lowercase();
    if let Some(pos) = low.find("netease:")
        && let Some(rest) = text.get(pos + 8..)
    {
        let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
        if !digits.is_empty() {
            return Some(digits);
        }
    }
    let mut search_pos = 0usize;
    while let Some(rel) = low.get(search_pos..).and_then(|s| s.find("music.163.com")) {
        let start = search_pos + rel;
        let tail = text.get(start..).unwrap_or("");
        let chunk_end = tail
            .find(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | '<' | '>'))
            .unwrap_or(tail.len());
        let chunk = tail.get(..chunk_end).unwrap_or("");
        let chunk_low = chunk.to_ascii_lowercase();
        for marker in ["?id=", "&id=", "/song/"] {
            if let Some(mpos) = chunk_low.find(marker)
                && let Some(after) = chunk.get(mpos + marker.len()..)
            {
                let digits: String = after.chars().take_while(char::is_ascii_digit).collect();
                if !digits.is_empty() {
                    return Some(digits);
                }
            }
        }
        search_pos = start + "music.163.com".len();
    }
    None
}

fn find_xhs_note_id(text: &str) -> Option<String> {
    let low = text.to_ascii_lowercase();
    for marker in [
        "xiaohongshu.com/explore/",
        "xiaohongshu.com/discovery/item/",
        "xhs:",
    ] {
        if let Some(pos) = low.find(marker)
            && let Some(after) = text.get(pos + marker.len()..)
        {
            let id: String = after
                .chars()
                .take_while(char::is_ascii_alphanumeric)
                .collect();
            if (12..=36).contains(&id.len()) {
                return Some(id);
            }
        }
    }
    None
}

fn strip_urls_for_hint(raw: &str, urls: &[String]) -> String {
    let mut cleaned = raw.replace("\\/", "/");
    for u in urls {
        cleaned = cleaned.replace(u, " ");
    }
    plain_text(&cleaned)
}

/// Parse a user message, share text, URL, or QQ ARK JSON card into a normalized media reference.
/// Short-URL expansion is performed via the caller-supplied `expand_url` closure so parsing stays
/// pure and testable offline.
pub fn parse_media_reference_with_expander<F>(
    raw: &str,
    mut expand_url: F,
) -> Option<ParsedReference>
where
    F: FnMut(&str) -> String,
{
    let mut share_title_hint = String::new();
    let mut share_text_hint = String::new();
    let mut working = raw.trim().to_owned();
    if working.is_empty() {
        return None;
    }

    if let Some((ctitle, cdesc, curl)) = extract_ark_card_hints(&working) {
        share_title_hint = ctitle;
        share_text_hint = cdesc;
        if let Some(u) = curl {
            working = format!("{working}\n{u}");
        }
    }

    let normalized = working.replace("\\/", "/");
    let raw_urls = extract_urls(&normalized);
    if share_text_hint.is_empty() && !working.starts_with('{') {
        share_text_hint = truncate_chars(&strip_urls_for_hint(&normalized, &raw_urls), 400);
    }

    let mut candidate_urls: Vec<String> = Vec::new();
    let mut combined_text = normalized.clone();
    for u in raw_urls {
        let expanded = expand_url(&u);
        if expanded != u && (expanded.starts_with("http://") || expanded.starts_with("https://")) {
            combined_text.push('\n');
            combined_text.push_str(&expanded);
            candidate_urls.push(expanded);
        }
        candidate_urls.push(u);
    }

    // Also include percent-decoded variant for ID detection while keeping raw URLs intact for HTTP.
    let decoded_text = percent_decode_lossy(&combined_text);

    let pick_url = |pred: &dyn Fn(&str) -> bool| -> String {
        for u in &candidate_urls {
            if pred(u) {
                return u.clone();
            }
        }
        candidate_urls.first().cloned().unwrap_or_default()
    };

    if let Some(bv) = find_bili_bv(&combined_text).or_else(|| find_bili_bv(&decoded_text)) {
        let url = pick_url(&|u| find_bili_bv(u).is_some() || u.contains("bilibili.com"));
        return Some(ParsedReference {
            source: MediaSourceKind::Bilibili.as_str().into(),
            item_id: bv,
            resolved_url: url,
            share_title_hint,
            share_text_hint,
        });
    }
    if let Some(av) = find_bili_av(&combined_text).or_else(|| find_bili_av(&decoded_text)) {
        let url = pick_url(&|u| find_bili_av(u).is_some() || u.contains("bilibili.com"));
        return Some(ParsedReference {
            source: MediaSourceKind::Bilibili.as_str().into(),
            item_id: av,
            resolved_url: url,
            share_title_hint,
            share_text_hint,
        });
    }
    if let Some(sid) =
        find_netease_song_id(&combined_text).or_else(|| find_netease_song_id(&decoded_text))
    {
        let url = pick_url(&|u| find_netease_song_id(u).is_some() || u.contains("163.com"));
        return Some(ParsedReference {
            source: MediaSourceKind::Netease.as_str().into(),
            item_id: sid,
            resolved_url: url,
            share_title_hint,
            share_text_hint,
        });
    }
    if let Some(nid) = find_xhs_note_id(&combined_text).or_else(|| find_xhs_note_id(&decoded_text))
    {
        let url = pick_url(&|u| find_xhs_note_id(u).is_some() || u.contains("xiaohongshu.com"));
        return Some(ParsedReference {
            source: MediaSourceKind::Xiaohongshu.as_str().into(),
            item_id: nid,
            resolved_url: url,
            share_title_hint,
            share_text_hint,
        });
    }
    if let Some(first_url) = candidate_urls.first() {
        let digest = sha256_hex(first_url.as_bytes());
        let short_id = truncate_chars(&digest, 16);
        return Some(ParsedReference {
            source: MediaSourceKind::Web.as_str().into(),
            item_id: short_id,
            resolved_url: first_url.clone(),
            share_title_hint,
            share_text_hint,
        });
    }
    None
}

pub fn parse_lrc_lyrics(raw_lrc: &str) -> (String, Vec<TranscriptSegment>) {
    let mut segments: Vec<TranscriptSegment> = Vec::new();
    for line in raw_lrc.lines() {
        let mut tags: Vec<u32> = Vec::new();
        let mut cursor = line.trim();
        while let Some(after_open) = cursor.strip_prefix('[')
            && let Some(close_idx) = after_open.find(']')
        {
            if let Some(tag_body) = after_open.get(..close_idx)
                && let Some(sec) = parse_lrc_timestamp(tag_body)
            {
                tags.push(sec);
            }
            cursor = after_open.get(close_idx + 1..).unwrap_or("").trim_start();
        }
        let clean = cursor.trim();
        if clean.is_empty() || CREDIT_PREFIXES.iter().any(|p| clean.starts_with(p)) {
            continue;
        }
        if tags.is_empty() {
            segments.push(TranscriptSegment {
                at: String::new(),
                start_seconds: None,
                end_seconds: None,
                text: clean.to_owned(),
            });
        } else {
            for sec in tags {
                segments.push(TranscriptSegment {
                    at: format_clock(sec),
                    start_seconds: Some(sec),
                    end_seconds: None,
                    text: clean.to_owned(),
                });
            }
        }
    }
    segments.sort_by_key(|s| s.start_seconds.unwrap_or(u32::MAX));
    segments.truncate(2000);
    let text = segments
        .iter()
        .map(|s| s.text.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    (text, segments)
}

fn parse_lrc_timestamp(tag: &str) -> Option<u32> {
    let (min_s, sec_rest) = tag.split_once(':')?;
    if min_s.is_empty() || min_s.len() > 3 || !min_s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let sec_part = sec_rest
        .split_once('.')
        .map_or(sec_rest, |(whole, _)| whole);
    if sec_part.len() != 2 || !sec_part.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let minutes: u32 = min_s.parse().ok()?;
    let seconds: u32 = sec_part.parse().ok()?;
    minutes.checked_mul(60)?.checked_add(seconds)
}

/// Sanitize JS literals inside `window.__INITIAL_STATE__` outside quoted JSON strings.
fn sanitize_js_state_to_json(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = String::with_capacity(raw.len());
    let mut i = 0usize;
    let mut in_str = false;
    let mut escaped = false;
    while i < bytes.len() {
        let Some(rest) = raw.get(i..) else {
            break;
        };
        let Some(ch) = rest.chars().next() else {
            break;
        };
        if in_str {
            out.push(ch);
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_str = false;
            }
            i += ch.len_utf8();
            continue;
        }
        if ch == '"' {
            in_str = true;
            out.push(ch);
            i += 1;
            continue;
        }
        if rest.starts_with("undefined") {
            let prev_ok = i == 0
                || !bytes
                    .get(i - 1)
                    .is_some_and(|b| b.is_ascii_alphanumeric() || *b == b'_');
            let next_ok = !bytes
                .get(i + 9)
                .is_some_and(|b| b.is_ascii_alphanumeric() || *b == b'_');
            if prev_ok && next_ok {
                out.push_str("null");
                i += 9;
                continue;
            }
        }
        if rest.starts_with("new Map(")
            && let Some(close) = rest.find(')')
        {
            out.push_str("{}");
            i += close + 1;
            continue;
        }
        if rest.starts_with("new Set(")
            && let Some(close) = rest.find(')')
        {
            out.push_str("[]");
            i += close + 1;
            continue;
        }
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

pub fn detect_antibot_html(html: &str) -> bool {
    let low = html.to_ascii_lowercase();
    let has_initial_state = html.contains("window.__INITIAL_STATE__=");
    if has_initial_state {
        return false;
    }
    low.contains("captcha")
        || low.contains("verify.xiaohongshu.com")
        || low.contains("website-login/captcha")
        || low.contains("安全验证")
        || low.contains("风控校验")
        || (low.contains("xiaohongshu") && low.contains("登录后查看"))
}

/// Parse Bilibili mobile H5 SSR `window.__INITIAL_STATE__` (`m.bilibili.com/video/...`)
/// to extract the video metadata object (`viewInfo` / `videoInfo` / `videoData`) without cookies.
pub fn parse_bili_h5_initial_state(html_text: &str) -> Option<Value> {
    let marker = "window.__INITIAL_STATE__=";
    let start = html_text.find(marker)? + marker.len();
    let after = html_text.get(start..)?;
    let end = after
        .find(";(function")
        .or_else(|| after.find("</script>"))?;
    let raw_js = after.get(..end)?.trim().trim_end_matches(';');
    let json_text = sanitize_js_state_to_json(raw_js);
    let state: Value = serde_json::from_str(&json_text).ok()?;
    if let Some(vi) = state
        .get("video")
        .and_then(|v| v.get("viewInfo"))
        .filter(|v| v.is_object())
    {
        return Some(vi.clone());
    }
    if let Some(vi) = state
        .get("reduxAsyncConnect")
        .and_then(|v| v.get("videoInfo"))
        .filter(|v| v.is_object())
    {
        return Some(vi.clone());
    }
    if let Some(vi) = state.get("videoData").filter(|v| v.is_object()) {
        return Some(vi.clone());
    }
    None
}

pub fn parse_xhs_html(final_url: &str, html_text: &str, max_images: usize) -> Option<ParsedMedia> {
    if let Some(parsed) = parse_xhs_initial_state(final_url, html_text, max_images) {
        return Some(parsed);
    }
    let mut og = parse_opengraph_html(final_url, html_text)?;
    if og.title.contains("小红书") && og.transcript.chars().count() < 12 {
        return None;
    }
    og.mode = "note-og".into();
    og.fetch_status = "ok_opengraph".into();
    Some(og)
}

fn parse_xhs_initial_state(
    final_url: &str,
    html_text: &str,
    max_images: usize,
) -> Option<ParsedMedia> {
    let marker = "window.__INITIAL_STATE__=";
    let start = html_text.find(marker)? + marker.len();
    let after = html_text.get(start..)?;
    let end = after.find("</script>")?;
    let raw_js = after.get(..end)?.trim().trim_end_matches(';');
    let json_text = sanitize_js_state_to_json(raw_js);
    let state: Value = serde_json::from_str(&json_text).ok()?;
    let state_obj = state.as_object()?;

    let note_id = find_xhs_note_id(final_url).unwrap_or_default();
    let mut note: Option<&serde_json::Map<String, Value>> = None;

    if let Some(nmap) = state_obj
        .get("note")
        .and_then(|v| v.get("noteDetailMap"))
        .and_then(Value::as_object)
    {
        let entry = if !note_id.is_empty() {
            nmap.get(&note_id).or_else(|| nmap.values().next())
        } else {
            nmap.values().next()
        };
        if let Some(n) = entry.and_then(|e| e.get("note")).and_then(Value::as_object) {
            note = Some(n);
        }
    }
    if note.is_none() {
        note = state_obj
            .get("noteData")
            .and_then(|v| v.get("data"))
            .and_then(|v| v.get("noteData"))
            .and_then(Value::as_object);
    }
    let note = note?;

    let title = plain_text(note.get("title").and_then(Value::as_str).unwrap_or(""));
    let desc = plain_text(note.get("desc").and_then(Value::as_str).unwrap_or(""));
    let user = note.get("user").and_then(Value::as_object);
    let creator = plain_text(
        user.and_then(|u| u.get("nickname").or_else(|| u.get("nickName")))
            .and_then(Value::as_str)
            .unwrap_or(""),
    );
    let note_type = note
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();

    let mut tag_names: Vec<String> = Vec::new();
    if let Some(tags) = note.get("tagList").and_then(Value::as_array) {
        for t in tags.iter().take(12) {
            if let Some(name) = t.get("name").and_then(Value::as_str) {
                let clean = plain_text(name);
                if !clean.is_empty() {
                    tag_names.push(format!("#{clean}"));
                }
            }
        }
    }

    let mut parts: Vec<String> = Vec::new();
    if !title.is_empty() {
        parts.push(title.clone());
    }
    if !desc.is_empty() {
        parts.push(desc.clone());
    }
    if !tag_names.is_empty() {
        parts.push(tag_names.join(" "));
    }
    let text = parts.join("\n").trim().to_owned();
    if text.is_empty() {
        return None;
    }

    let mut image_urls: Vec<String> = Vec::new();
    if let Some(img_list) = note.get("imageList").and_then(Value::as_array) {
        for item in img_list.iter().take(max_images.clamp(1, 6)) {
            if let Some(u) = extract_xhs_image_url(item)
                && !image_urls.contains(&u)
            {
                image_urls.push(u);
            }
        }
    }
    let cover_url = image_urls.first().cloned().unwrap_or_default();

    let mut media_url = String::new();
    if note_type == "video"
        && let Some(stream) = note
            .get("video")
            .and_then(|v| v.get("media"))
            .and_then(|m| m.get("stream"))
            .and_then(Value::as_object)
    {
        for codec in ["h264", "h265"] {
            if let Some(arr) = stream.get(codec).and_then(Value::as_array)
                && let Some(first) = arr.first()
                && let Some(u) = first.get("masterUrl").and_then(Value::as_str)
            {
                let norm = normalize_scheme_url(u);
                if !norm.is_empty() {
                    media_url = norm;
                    break;
                }
            }
        }
    }

    let fallback_title = if title.is_empty() {
        let d = truncate_chars(&desc, 40);
        if d.is_empty() {
            "小红书笔记".into()
        } else {
            d
        }
    } else {
        title
    };

    Some(ParsedMedia {
        title: truncate_chars(&fallback_title, 200),
        creator: truncate_chars(&creator, 120),
        duration_seconds: 0,
        transcript: truncate_chars(&text, 4000),
        segments: Vec::new(),
        mode: if note_type == "video" {
            "note-video".into()
        } else {
            "note".into()
        },
        url: final_url.to_owned(),
        cover_url,
        media_url,
        image_urls,
        audio_coverage: String::new(),
        fetch_status: "ok".into(),
        fetched: true,
    })
}

fn extract_xhs_image_url(item: &Value) -> Option<String> {
    let direct = item
        .get("urlDefault")
        .or_else(|| item.get("urlPre"))
        .or_else(|| item.get("url"))
        .and_then(Value::as_str)
        .map(normalize_scheme_url)
        .filter(|s| !s.is_empty());
    if direct.is_some() {
        return direct;
    }
    if let Some(info_list) = item.get("infoList").and_then(Value::as_array) {
        for info in info_list {
            if let Some(u) = info
                .get("url")
                .and_then(Value::as_str)
                .map(normalize_scheme_url)
                .filter(|s| !s.is_empty())
            {
                return Some(u);
            }
        }
    }
    None
}

pub fn normalize_scheme_url(raw: &str) -> String {
    let trimmed = raw.trim().replace("\\/", "/");
    if let Some(rest) = trimmed.strip_prefix("//") {
        format!("https://{rest}")
    } else if let Some(rest) = trimmed.strip_prefix("http://") {
        // Keep http:// intact for mock/local upstream URLs; caller validates SSRF.
        format!("http://{rest}")
    } else if trimmed.starts_with("https://") {
        trimmed
    } else {
        String::new()
    }
}

/// Generic OpenGraph / HTML `<title>` parser for web fallback and future app share links.
pub fn parse_opengraph_html(final_url: &str, html: &str) -> Option<ParsedMedia> {
    let mut og_title = String::new();
    let mut og_desc = String::new();
    let mut og_image = String::new();
    let mut og_site = String::new();
    let mut meta_desc = String::new();

    let mut rest = html;
    let mut scanned = 0usize;
    while scanned < 256
        && let Some(pos) = find_ascii_ci(rest, "<meta")
    {
        scanned += 1;
        let Some(tag_start) = rest.get(pos..) else {
            break;
        };
        let Some(end) = tag_start.find('>') else {
            break;
        };
        if let Some(tag) = tag_start.get(..end) {
            let prop = extract_html_attr(tag, "property")
                .or_else(|| extract_html_attr(tag, "name"))
                .unwrap_or_default()
                .to_ascii_lowercase();
            let content = extract_html_attr(tag, "content").unwrap_or_default();
            if !content.is_empty() {
                match prop.as_str() {
                    "og:title" | "twitter:title" if og_title.is_empty() => {
                        og_title = plain_text(&content);
                    }
                    "og:description" | "twitter:description" if og_desc.is_empty() => {
                        og_desc = plain_text(&content);
                    }
                    "description" if meta_desc.is_empty() => {
                        meta_desc = plain_text(&content);
                    }
                    "og:image" | "twitter:image" if og_image.is_empty() => {
                        og_image = normalize_scheme_url(&decode_html_entities(&content));
                    }
                    "og:site_name" if og_site.is_empty() => {
                        og_site = plain_text(&content);
                    }
                    _ => {}
                }
            }
        }
        rest = tag_start.get(end + 1..).unwrap_or("");
    }

    if og_title.is_empty()
        && let Some(start) = find_ascii_ci(html, "<title")
        && let Some(after_open) = html.get(start..).and_then(|s| s.find('>').map(|i| i + 1))
        && let Some(body_rest) = html.get(start + after_open..)
        && let Some(close) = find_ascii_ci(body_rest, "</title>")
        && let Some(raw_title) = body_rest.get(..close)
    {
        og_title = plain_text(raw_title);
    }

    let desc = if !og_desc.is_empty() {
        og_desc
    } else {
        meta_desc
    };
    if og_title.is_empty() && desc.is_empty() {
        return None;
    }

    let mut transcript_parts = Vec::new();
    if !og_title.is_empty() {
        transcript_parts.push(og_title.clone());
    }
    if !desc.is_empty() && desc != og_title {
        transcript_parts.push(desc);
    }
    let image_urls = if og_image.is_empty() {
        Vec::new()
    } else {
        vec![og_image.clone()]
    };

    Some(ParsedMedia {
        title: truncate_chars(
            if og_title.is_empty() {
                "网页内容"
            } else {
                &og_title
            },
            200,
        ),
        creator: truncate_chars(&og_site, 120),
        duration_seconds: 0,
        transcript: truncate_chars(&transcript_parts.join("\n"), 4000),
        segments: Vec::new(),
        mode: "opengraph".into(),
        url: final_url.to_owned(),
        cover_url: og_image,
        media_url: String::new(),
        image_urls,
        audio_coverage: String::new(),
        fetch_status: "ok".into(),
        fetched: true,
    })
}

fn find_ascii_ci(haystack: &str, needle: &str) -> Option<usize> {
    let h = haystack.as_bytes();
    let n = needle.as_bytes();
    if n.is_empty() || h.len() < n.len() {
        return None;
    }
    for i in 0..=h.len() - n.len() {
        if let Some(win) = h.get(i..i + n.len())
            && win.eq_ignore_ascii_case(n)
        {
            return Some(i);
        }
    }
    None
}

fn extract_html_attr(tag: &str, attr_name: &str) -> Option<String> {
    let low = tag.to_ascii_lowercase();
    let needle = format!("{attr_name}=");
    let mut search = 0usize;
    while let Some(rel) = low.get(search..).and_then(|s| s.find(&needle)) {
        let pos = search + rel;
        let prev_ok = pos == 0
            || tag
                .as_bytes()
                .get(pos - 1)
                .is_some_and(|b| b.is_ascii_whitespace());
        if prev_ok {
            let val_start = pos + needle.len();
            let rest = tag.get(val_start..)?.trim_start();
            if let Some(after_q) = rest.strip_prefix('"') {
                let end = after_q.find('"')?;
                return after_q.get(..end).map(str::to_owned);
            }
            if let Some(after_q) = rest.strip_prefix('\'') {
                let end = after_q.find('\'')?;
                return after_q.get(..end).map(str::to_owned);
            }
            let end = rest.find(char::is_whitespace).unwrap_or(rest.len());
            return rest.get(..end).map(str::to_owned);
        }
        search = pos + needle.len();
    }
    None
}

fn norm_search(text: &str) -> String {
    text.to_lowercase()
        .chars()
        .filter(|c| {
            !c.is_whitespace()
                && !matches!(
                    c,
                    '-' | '_'
                        | '·'
                        | '•'
                        | '('
                        | ')'
                        | '（'
                        | '）'
                        | '['
                        | ']'
                        | '【'
                        | '】'
                        | '《'
                        | '》'
                        | '"'
                        | '\''
                        | '.'
                        | ','
                        | '!'
                        | '?'
                        | '，'
                        | '。'
                        | '！'
                        | '？'
                )
        })
        .collect()
}

pub fn rank_netease_songs(songs: &[Value], query: &str) -> Vec<Value> {
    let q = norm_search(query);
    if q.is_empty() {
        return songs.iter().filter(|v| v.is_object()).cloned().collect();
    }
    let tokens: Vec<String> = query
        .split_whitespace()
        .map(norm_search)
        .filter(|t| !t.is_empty())
        .collect();
    let primary = tokens.first().map_or(q.as_str(), String::as_str);
    let cover_markers = [
        "翻自",
        "翻唱",
        "cover",
        "伴奏",
        "remix",
        "纯音乐",
        "instrumental",
        "karaoke",
    ];
    let asks_cover = cover_markers.iter().any(|m| q.contains(m));

    let mut scored: Vec<(i32, isize, Value)> = Vec::new();
    for (idx, song) in songs.iter().enumerate() {
        let Some(obj) = song.as_object() else {
            continue;
        };
        let title = norm_search(obj.get("name").and_then(Value::as_str).unwrap_or(""));
        if title.is_empty() {
            continue;
        }
        let artist_text = norm_search(
            &obj.get("artists")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(|a| a.get("name").and_then(Value::as_str))
                        .collect::<Vec<_>>()
                        .join(" ")
                })
                .unwrap_or_default(),
        );
        let mut score: i32 = 0;
        if title == q {
            score = 1000;
        } else if title == primary {
            let tail_matches = tokens
                .get(1..)
                .is_some_and(|rest| rest.iter().any(|t| artist_text.contains(t.as_str())));
            score = if tokens.len() > 1 && tail_matches {
                960
            } else {
                900
            };
        } else if title.starts_with(&q) {
            score = 800;
        } else if title.contains(&q) {
            score = 600;
        } else if !tokens.is_empty() && tokens.iter().all(|t| title.contains(t.as_str())) {
            score = 500;
        } else if !tokens.is_empty() {
            let combined = format!("{title}{artist_text}");
            if tokens.iter().all(|t| combined.contains(t.as_str())) {
                score = 450;
            } else {
                let title_hits =
                    tokens.iter().filter(|t| title.contains(t.as_str())).count() as i32;
                let artist_hits = tokens
                    .iter()
                    .filter(|t| artist_text.contains(t.as_str()))
                    .count() as i32;
                if title_hits > 0 {
                    score = 200 + 20 * title_hits;
                } else if artist_hits > 0 {
                    score = 150 + 20 * artist_hits;
                }
            }
        }
        if !asks_cover && cover_markers.iter().any(|m| title.contains(m)) {
            score -= 320;
        }
        if score > 0 {
            scored.push((score, -(idx as isize), song.clone()));
        }
    }
    scored.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)));
    if scored.is_empty() {
        songs.iter().filter(|v| v.is_object()).cloned().collect()
    } else {
        scored.into_iter().map(|(_, _, v)| v).collect()
    }
}

pub fn url_encode_component(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for &b in raw.as_bytes() {
        let safe = b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~');
        if safe {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

pub fn sign_bili_wbi(params: &BTreeMap<String, String>, img_key: &str, sub_key: &str) -> String {
    let raw = format!("{img_key}{sub_key}");
    let raw_bytes = raw.as_bytes();
    let mut mixin = String::with_capacity(32);
    for idx in WBI_MIXIN {
        if let Some(&b) = raw_bytes.get(idx) {
            mixin.push(b as char);
            if mixin.len() >= 32 {
                break;
            }
        }
    }
    let query = params
        .iter()
        .map(|(k, v)| {
            let clean_v: String = v
                .chars()
                .filter(|c| !matches!(c, '!' | '\'' | '(' | ')' | '*'))
                .collect();
            format!(
                "{}={}",
                url_encode_component(k),
                url_encode_component(&clean_v)
            )
        })
        .collect::<Vec<_>>()
        .join("&");
    let to_hash = format!("{query}{mixin}");
    md5_hex(to_hash.as_bytes())
}

/// Pure safe Rust RFC 1321 MD5 (used solely for Bilibili WBI query signing; NOT for security).
pub fn md5_hex(input: &[u8]) -> String {
    const SHIFTS: [u32; 64] = [
        7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 5, 9, 14, 20, 5, 9, 14, 20, 5,
        9, 14, 20, 5, 9, 14, 20, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 6, 10,
        15, 21, 6, 10, 15, 21, 6, 10, 15, 21, 6, 10, 15, 21,
    ];
    const K: [u32; 64] = [
        0xd76aa478, 0xe8c7b756, 0x242070db, 0xc1bdceee, 0xf57c0faf, 0x4787c62a, 0xa8304613,
        0xfd469501, 0x698098d8, 0x8b44f7af, 0xffff5bb1, 0x895cd7be, 0x6b901122, 0xfd987193,
        0xa679438e, 0x49b40821, 0xf61e2562, 0xc040b340, 0x265e5a51, 0xe9b6c7aa, 0xd62f105d,
        0x02441453, 0xd8a1e681, 0xe7d3fbc8, 0x21e1cde6, 0xc33707d6, 0xf4d50d87, 0x455a14ed,
        0xa9e3e905, 0xfcefa3f8, 0x676f02d9, 0x8d2a4c8a, 0xfffa3942, 0x8771f681, 0x6d9d6122,
        0xfde5380c, 0xa4beea44, 0x4bdecfa9, 0xf6bb4b60, 0xbebfbc70, 0x289b7ec6, 0xeaa127fa,
        0xd4ef3085, 0x04881d05, 0xd9d4d039, 0xe6db99e5, 0x1fa27cf8, 0xc4ac5665, 0xf4292244,
        0x432aff97, 0xab9423a7, 0xfc93a039, 0x655b59c3, 0x8f0ccc92, 0xffeff47d, 0x85845dd1,
        0x6fa87e4f, 0xfe2ce6e0, 0xa3014314, 0x4e0811a1, 0xf7537e82, 0xbd3af235, 0x2ad7d2bb,
        0xeb86d391,
    ];

    let bit_len = (input.len() as u64).wrapping_mul(8);
    let mut msg = input.to_vec();
    msg.push(0x80);
    while (msg.len() % 64) != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_le_bytes());

    let mut a0: u32 = 0x6745_2301;
    let mut b0: u32 = 0xefcd_ab89;
    let mut c0: u32 = 0x98ba_dcfe;
    let mut d0: u32 = 0x1032_5476;

    for chunk in msg.as_chunks::<64>().0 {
        let mut m = [0u32; 16];
        for (dst, word) in m.iter_mut().zip(chunk.as_chunks::<4>().0) {
            *dst = u32::from_le_bytes(*word);
        }
        let mut a = a0;
        let mut b = b0;
        let mut c = c0;
        let mut d = d0;
        for (i, (&s, &k)) in SHIFTS.iter().zip(K.iter()).enumerate() {
            let (f, g) = match i {
                0..=15 => ((b & c) | ((!b) & d), i),
                16..=31 => ((d & b) | ((!d) & c), (5 * i + 1) % 16),
                32..=47 => (b ^ c ^ d, (3 * i + 5) % 16),
                _ => (c ^ (b | (!d)), (7 * i) % 16),
            };
            let mg = m.get(g).copied().unwrap_or(0);
            let temp = d;
            d = c;
            c = b;
            let sum = a.wrapping_add(f).wrapping_add(k).wrapping_add(mg);
            b = b.wrapping_add(sum.rotate_left(s));
            a = temp;
        }
        a0 = a0.wrapping_add(a);
        b0 = b0.wrapping_add(b);
        c0 = c0.wrapping_add(c);
        d0 = d0.wrapping_add(d);
    }

    let mut digest = [0u8; 16];
    let words = [
        a0.to_le_bytes(),
        b0.to_le_bytes(),
        c0.to_le_bytes(),
        d0.to_le_bytes(),
    ];
    for (slot, w) in digest.as_chunks_mut::<4>().0.iter_mut().zip(words.iter()) {
        slot.copy_from_slice(w);
    }
    let mut hex = String::with_capacity(32);
    for b in digest {
        hex.push_str(&format!("{b:02x}"));
    }
    hex
}

// ------------------------------------------------------------------
// Calendar & virtual-clock timezone helpers (Howard Hinnant algorithm)
// ------------------------------------------------------------------

fn civil_from_days(days_since_epoch: i64) -> (i64, u32, u32) {
    let z = days_since_epoch + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + if m <= 2 { 1 } else { 0 };
    (year, m as u32, d as u32)
}

fn days_from_civil(year: i64, month: u32, day: u32) -> Option<i64> {
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    let y = year - if month <= 2 { 1 } else { 0 };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = (y - era * 400) as u64;
    let m = month as u64;
    let d = day as u64;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    Some(era * 146_097 + (doe as i64) - 719_468)
}

fn split_epoch_ms(ms: i64) -> (i64, u32, u32, u32, u32, u32) {
    let total_secs = ms.div_euclid(1000);
    let days = total_secs.div_euclid(86_400);
    let sec_of_day = total_secs.rem_euclid(86_400) as u32;
    let (y, m, d) = civil_from_days(days);
    let hh = sec_of_day / 3600;
    let mm = (sec_of_day % 3600) / 60;
    let ss = sec_of_day % 60;
    (y, m, d, hh, mm, ss)
}

pub fn epoch_ms_to_iso_utc(ms: i64) -> String {
    let (y, m, d, hh, mm, ss) = split_epoch_ms(ms);
    format!("{y:04}-{m:02}-{d:02}T{hh:02}:{mm:02}:{ss:02}+00:00")
}

pub fn wall_now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

pub fn effective_now_ms(now_ms: i64) -> i64 {
    if now_ms > 0 { now_ms } else { wall_now_ms() }
}

/// Safely parse ISO-8601 (`Z`, `+HH:MM`, `-HH:MM`, or naive UTC) or Unix seconds / milliseconds.
pub fn parse_media_timestamp_ms(raw: &str) -> Option<i64> {
    let text = raw.trim();
    if text.is_empty() {
        return None;
    }
    if let Ok(num) = text.parse::<f64>()
        && num.is_finite()
        && num > 0.0
    {
        let ms = if num >= 1e11 { num } else { num * 1000.0 };
        if (0.0..1e16).contains(&ms) {
            return Some(ms as i64);
        }
        return None;
    }

    // ISO-8601: YYYY-MM-DD[T| ]HH:MM[:SS[.frac]][Z|+HH:MM|-HH:MM]
    let (date_part, time_tz) = text
        .split_once('T')
        .or_else(|| text.split_once('t'))
        .or_else(|| text.split_once(' '))?;
    let mut date_it = date_part.split('-');
    let year: i64 = date_it.next()?.parse().ok()?;
    let month: u32 = date_it.next()?.parse().ok()?;
    let day: u32 = date_it.next()?.parse().ok()?;
    if date_it.next().is_some() {
        return None;
    }
    let days = days_from_civil(year, month, day)?;

    let (time_body, tz_offset_secs) = parse_iso_tz_suffix(time_tz)?;
    let time_no_frac = time_body
        .split_once('.')
        .map_or(time_body, |(whole, _)| whole);
    let mut time_it = time_no_frac.split(':');
    let hh: i64 = time_it.next()?.parse().ok()?;
    let mm: i64 = time_it.next()?.parse().ok()?;
    let ss: i64 = time_it.next().map_or(Ok(0), str::parse::<i64>).ok()?;
    if !(0..=23).contains(&hh) || !(0..=59).contains(&mm) || !(0..=60).contains(&ss) {
        return None;
    }
    let secs = days
        .checked_mul(86_400)?
        .checked_add(hh * 3600 + mm * 60 + ss)?
        .checked_sub(tz_offset_secs)?;
    secs.checked_mul(1000)
}

fn parse_iso_tz_suffix(s: &str) -> Option<(&str, i64)> {
    if let Some(body) = s.strip_suffix('Z').or_else(|| s.strip_suffix('z')) {
        return Some((body, 0));
    }
    if let Some(idx) = s.rfind(['+', '-'])
        && idx >= 5
    {
        let body = s.get(..idx)?;
        let sign = if s.as_bytes().get(idx) == Some(&b'-') {
            -1i64
        } else {
            1i64
        };
        let tz = s.get(idx + 1..)?;
        let (th, tm) = if let Some((h, m)) = tz.split_once(':') {
            (h.parse::<i64>().ok()?, m.parse::<i64>().ok()?)
        } else if tz.len() == 4 {
            (
                tz.get(..2)?.parse::<i64>().ok()?,
                tz.get(2..)?.parse::<i64>().ok()?,
            )
        } else {
            return None;
        };
        if !(0..=23).contains(&th) || !(0..=59).contains(&tm) {
            return None;
        }
        return Some((body, sign * (th * 3600 + tm * 60)));
    }
    Some((s, 0))
}

pub fn format_media_time_tag(raw_ts: &str, now_ms: i64, tz_offset_ms: i64) -> String {
    let Some(item_utc_ms) = parse_media_timestamp_ms(raw_ts) else {
        return String::new();
    };
    let clamped_tz = tz_offset_ms.clamp(-14 * 3_600_000, 14 * 3_600_000);
    let local_ms = item_utc_ms.saturating_add(clamped_tz);
    let (y, m, d, hh, mm, _) = split_epoch_ms(local_ms);
    let date_part = format!("{y:04}-{m:02}-{d:02}");
    let hm_part = format!("{hh:02}:{mm:02}");

    if now_ms >= MIN_CALENDAR_TS_MS {
        let now_local_ms = now_ms.saturating_add(clamped_tz);
        let item_day = local_ms.div_euclid(86_400_000);
        let now_day = now_local_ms.div_euclid(86_400_000);
        let day_diff = now_day - item_day;
        let elapsed_s = (now_ms - item_utc_ms) / 1000;
        if day_diff < 0 {
            return format!("{date_part} {hm_part}");
        }
        if day_diff == 0 {
            if (0..1800).contains(&elapsed_s) {
                return format!("{date_part} {hm_part} · 刚才");
            }
            return format!("{date_part} {hm_part} · 今天");
        }
        if day_diff == 1 {
            return format!("{date_part} {hm_part} · 昨天");
        }
        if day_diff == 2 {
            return format!("{date_part} · 前天");
        }
        return format!("{date_part} · {day_diff}天前");
    }
    format!("{date_part} {hm_part}")
}
