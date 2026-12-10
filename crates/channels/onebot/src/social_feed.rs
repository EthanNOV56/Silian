//! Compliance-safe, optional HTTP JSON Social Feed client for channel adapters.
//!
//! Design invariants:
//! - Strictly optional: configured via `SILIAN_SOCIAL_FEED_API_URL` (and optional
//!   `SILIAN_SOCIAL_FEED_TOKEN` bearer credential). When unconfigured, outbound image
//!   path containment is still validated fail-closed before returning
//!   `Err(ProtoError::Unavailable)`.
//! - Credentials live strictly in process memory with redacted `Debug`, zero disk
//!   persistence, and zero log output.
//! - Self-post list cache (6h TTL) explicitly caches empty lists `Some(vec![])` to avoid
//!   redundant requests, and is cleared on `invalidate()` or write operations.
//! - All outbound HTTP requests use pure-Rust `rustls`, explicit proxy resolution,
//!   bounded timeouts, and `Read::take(2 MiB + 1)` response caps.

use crate::codec::read_validated_outbound_image_bytes;
use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use serde_json::{Value, json};
use silian_protocol::{
    Error as ProtoError, NetworkProxyConfigDto, OutboundMediaConfig, ProxyMode,
    SocialFeedCommentView, SocialFeedPostView,
};
use std::{
    fmt,
    io::Read,
    sync::{Mutex, RwLock},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

pub const SOCIAL_FEED_API_URL_ENV: &str = "SILIAN_SOCIAL_FEED_API_URL";
pub const SOCIAL_FEED_TOKEN_ENV: &str = "SILIAN_SOCIAL_FEED_TOKEN";

const MAX_SOCIAL_FEED_RESPONSE_BYTES: usize = 2 * 1024 * 1024;
const SELF_POSTS_CACHE_TTL_MS: i64 = 6 * 60 * 60 * 1000;
const MAX_SOCIAL_FEED_IMAGES_PER_POST: usize = 9;

fn wall_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

#[derive(Clone)]
struct RedactedToken(String);

impl RedactedToken {
    fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for RedactedToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("RedactedToken([REDACTED])")
    }
}

#[derive(Clone, Debug)]
struct SelfPostsCache {
    posts: Vec<SocialFeedPostView>,
    fetched_at_ms: i64,
}

#[derive(Default)]
struct SocialFeedInner {
    self_posts: Option<SelfPostsCache>,
}

pub struct SocialFeedReplyParams<'a> {
    pub tid: &'a str,
    pub target_id: &'a str,
    pub comment_id: Option<&'a str>,
    pub content: &'a str,
    pub timeout_ms: u64,
}

/// Optional HTTP JSON Social Feed client backed by pure-Rust `rustls`.
pub struct SocialFeedClient {
    self_id: String,
    base_url: Option<String>,
    bearer_token: Option<RedactedToken>,
    self_posts_ttl_ms: i64,
    inner: Mutex<SocialFeedInner>,
    network_proxy: RwLock<NetworkProxyConfigDto>,
}

impl fmt::Debug for SocialFeedClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SocialFeedClient")
            .field("self_id", &self.self_id)
            .field("configured", &self.base_url.is_some())
            .field("has_token", &self.bearer_token.is_some())
            .finish()
    }
}

impl SocialFeedClient {
    /// Construct a `SocialFeedClient` reading optional `SILIAN_SOCIAL_FEED_API_URL`
    /// and `SILIAN_SOCIAL_FEED_TOKEN` from the process environment.
    pub fn from_env(self_id: String) -> Self {
        let base_url = std::env::var(SOCIAL_FEED_API_URL_ENV).ok();
        let token = std::env::var(SOCIAL_FEED_TOKEN_ENV).ok();
        Self::new(self_id, base_url, token)
    }

    /// Construct a `SocialFeedClient` with explicit optional HTTP(S) base URL and bearer token.
    pub fn new(self_id: String, base_url: Option<String>, bearer_token: Option<String>) -> Self {
        let normalized_base = base_url.and_then(|raw| normalize_base_url(&raw));
        let token = bearer_token
            .map(|t| t.trim().to_owned())
            .filter(|t| !t.is_empty())
            .map(RedactedToken);
        Self {
            self_id,
            base_url: normalized_base,
            bearer_token: token,
            self_posts_ttl_ms: SELF_POSTS_CACHE_TTL_MS,
            inner: Mutex::new(SocialFeedInner::default()),
            network_proxy: RwLock::new(NetworkProxyConfigDto::default()),
        }
    }

    /// Returns true when an HTTP(S) social feed backend URL is configured.
    pub fn is_configured(&self) -> bool {
        self.base_url.is_some()
    }

    /// Hot-update the outbound HTTP/SOCKS proxy policy used for social feed requests.
    pub fn set_network_proxy(&self, cfg: NetworkProxyConfigDto) {
        let mut g = self
            .network_proxy
            .write()
            .unwrap_or_else(|e| e.into_inner());
        *g = cfg;
    }

    /// Clear cached self-posts immediately (invoked on connection close or generation switch).
    pub fn invalidate(&self) {
        if let Ok(mut guard) = self.inner.lock() {
            guard.self_posts = None;
        }
    }

    fn require_base_url(&self) -> Result<&str, ProtoError> {
        match self.base_url.as_deref() {
            Some(url) => Ok(url),
            None => {
                tracing::debug!("social feed backend not configured");
                Err(ProtoError::Unavailable)
            }
        }
    }

    fn build_client(
        &self,
        target_url: &str,
        timeout_ms: u64,
    ) -> Result<reqwest::blocking::Client, ProtoError> {
        let net = self
            .network_proxy
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let eff = silian_model::http_client::resolve_effective_proxy(
            &net,
            ProxyMode::Inherit,
            "",
            target_url,
        )
        .map_err(|_| ProtoError::Unavailable)?;
        let total = Duration::from_millis(timeout_ms.clamp(1_000, 60_000));
        silian_model::http_client::build_blocking_client(
            &silian_model::http_client::HttpClientSpec::with_proxy(total, eff),
        )
        .map_err(|_| ProtoError::Unavailable)
    }

    fn apply_auth(
        &self,
        req: reqwest::blocking::RequestBuilder,
    ) -> reqwest::blocking::RequestBuilder {
        let req = req.header(reqwest::header::ACCEPT, "application/json");
        if let Some(ref token) = self.bearer_token {
            req.bearer_auth(token.as_str())
        } else {
            req
        }
    }

    fn send_json_request(
        &self,
        req: reqwest::blocking::RequestBuilder,
    ) -> Result<Value, ProtoError> {
        let resp = self
            .apply_auth(req)
            .send()
            .map_err(|_| ProtoError::Unavailable)?;
        let status = resp.status();
        if status.as_u16() == 401 || status.as_u16() == 403 {
            return Err(ProtoError::Unauthorized);
        }
        if status.as_u16() == 400 || status.as_u16() == 422 {
            return Err(ProtoError::Invalid);
        }
        if status.as_u16() == 404 {
            return Err(ProtoError::Missing);
        }
        if !status.is_success() {
            return Err(ProtoError::Unavailable);
        }
        let body = read_bounded_response(resp, MAX_SOCIAL_FEED_RESPONSE_BYTES)?;
        if body.trim().is_empty() {
            return Ok(Value::Null);
        }
        serde_json::from_str::<Value>(&body).map_err(|_| ProtoError::Unavailable)
    }

    pub fn list_self(
        &self,
        limit: usize,
        refresh: bool,
        timeout_ms: u64,
    ) -> Result<Vec<SocialFeedPostView>, ProtoError> {
        let capped = limit.clamp(1, 20);
        let base = self.require_base_url()?;
        if !refresh {
            let now = wall_ms();
            if let Ok(guard) = self.inner.lock()
                && let Some(ref cache) = guard.self_posts
                && now.saturating_sub(cache.fetched_at_ms) < self.self_posts_ttl_ms
            {
                return Ok(cache.posts.iter().take(capped).cloned().collect());
            }
        }

        let url = format!(
            "{base}/v1/posts?author_id={}&limit={capped}",
            url_encode_component(&self.self_id)
        );
        let client = self.build_client(&url, timeout_ms)?;
        let data = self.send_json_request(client.get(&url))?;
        let posts = parse_post_list(&data, &self.self_id);
        if let Ok(mut guard) = self.inner.lock() {
            guard.self_posts = Some(SelfPostsCache {
                posts: posts.clone(),
                fetched_at_ms: wall_ms(),
            });
        }
        Ok(posts.into_iter().take(capped).collect())
    }

    pub fn publish(
        &self,
        content: &str,
        image_paths: &[String],
        outbound_media: &OutboundMediaConfig,
        timeout_ms: u64,
    ) -> Result<String, ProtoError> {
        let trimmed = content.trim();
        if trimmed.is_empty() {
            return Err(ProtoError::Invalid);
        }
        if image_paths.len() > MAX_SOCIAL_FEED_IMAGES_PER_POST {
            return Err(ProtoError::Invalid);
        }

        // Always validate outbound image path containment, size, and magic bytes FIRST —
        // even when no social feed backend URL is configured (fail-closed containment).
        let mut encoded_images = Vec::with_capacity(image_paths.len());
        for path in image_paths {
            let bytes = read_validated_outbound_image_bytes(path, outbound_media)
                .map_err(|_| ProtoError::Invalid)?;
            let mime = detect_image_mime(&bytes);
            encoded_images.push(json!({
                "mime": mime,
                "data_base64": BASE64.encode(&bytes),
            }));
        }

        let base = self.require_base_url()?;
        let url = format!("{base}/v1/posts");
        let client = self.build_client(&url, timeout_ms)?;
        let payload = json!({
            "author_id": self.self_id,
            "content": trimmed,
            "images": encoded_images,
        });
        let data = self.send_json_request(client.post(&url).json(&payload))?;
        let tid = data
            .get("tid")
            .or_else(|| data.get("id"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .ok_or(ProtoError::Unavailable)?;

        self.invalidate();
        Ok(tid)
    }

    pub fn reply_comment(&self, req: SocialFeedReplyParams<'_>) -> Result<(), ProtoError> {
        let tid = req.tid.trim();
        let target_id = req.target_id.trim();
        let content = req.content.trim();
        if tid.is_empty() || target_id.is_empty() || content.is_empty() {
            return Err(ProtoError::Invalid);
        }
        let base = self.require_base_url()?;
        let url = format!("{base}/v1/posts/{}/comments", url_encode_component(tid));
        let client = self.build_client(&url, req.timeout_ms)?;
        let payload = json!({
            "author_id": self.self_id,
            "target_id": target_id,
            "reply_to_comment_id": req.comment_id.map(str::trim).filter(|s| !s.is_empty()),
            "content": content,
        });
        let _ = self.send_json_request(client.post(&url).json(&payload))?;
        self.invalidate();
        Ok(())
    }

    pub fn delete_post(&self, tid: &str, timeout_ms: u64) -> Result<(), ProtoError> {
        let tid = tid.trim();
        if tid.is_empty() {
            return Err(ProtoError::Invalid);
        }
        let base = self.require_base_url()?;
        let url = format!(
            "{base}/v1/posts/{}?author_id={}",
            url_encode_component(tid),
            url_encode_component(&self.self_id)
        );
        let client = self.build_client(&url, timeout_ms)?;
        let _ = self.send_json_request(client.delete(&url))?;
        self.invalidate();
        Ok(())
    }

    pub fn view_feed(
        &self,
        target_id: Option<&str>,
        limit: usize,
        timeout_ms: u64,
    ) -> Result<Vec<SocialFeedPostView>, ProtoError> {
        let capped = limit.clamp(1, 20);
        let base = self.require_base_url()?;
        let url = match target_id.map(str::trim).filter(|s| !s.is_empty()) {
            Some(target) => format!(
                "{base}/v1/feed?target_id={}&limit={capped}",
                url_encode_component(target)
            ),
            None => format!("{base}/v1/feed?limit={capped}"),
        };
        let client = self.build_client(&url, timeout_ms)?;
        let data = self.send_json_request(client.get(&url))?;
        Ok(parse_post_list(&data, &self.self_id)
            .into_iter()
            .take(capped)
            .collect())
    }
}

fn normalize_base_url(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let parsed = reqwest::Url::parse(trimmed).ok()?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return None;
    }
    parsed.host_str()?;
    Some(trimmed.trim_end_matches('/').to_owned())
}

fn read_bounded_response(
    resp: reqwest::blocking::Response,
    max_bytes: usize,
) -> Result<String, ProtoError> {
    let mut buf = Vec::new();
    resp.take((max_bytes as u64).saturating_add(1))
        .read_to_end(&mut buf)
        .map_err(|_| ProtoError::Unavailable)?;
    if buf.len() > max_bytes {
        return Err(ProtoError::Unavailable);
    }
    String::from_utf8(buf).map_err(|_| ProtoError::Unavailable)
}

fn detect_image_mime(bytes: &[u8]) -> &'static str {
    if bytes.starts_with(&[0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a]) {
        "image/png"
    } else if bytes.starts_with(&[0xff, 0xd8, 0xff]) {
        "image/jpeg"
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        "image/gif"
    } else if bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP") {
        "image/webp"
    } else {
        "application/octet-stream"
    }
}

fn url_encode_component(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for byte in raw.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(char::from(byte));
        } else {
            let hi = hex_nibble(byte >> 4);
            let lo = hex_nibble(byte & 0x0f);
            out.push('%');
            out.push(hi);
            out.push(lo);
        }
    }
    out
}

fn hex_nibble(nibble: u8) -> char {
    match nibble {
        0..=9 => char::from(b'0' + nibble),
        10..=15 => char::from(b'A' + (nibble - 10)),
        _ => '0',
    }
}

fn parse_post_list(data: &Value, self_id: &str) -> Vec<SocialFeedPostView> {
    let items = data
        .as_array()
        .or_else(|| data.get("posts").and_then(Value::as_array))
        .or_else(|| data.get("items").and_then(Value::as_array));
    let Some(arr) = items else {
        return Vec::new();
    };
    arr.iter()
        .filter_map(|item| parse_post(item, self_id))
        .collect()
}

fn parse_post(item: &Value, self_id: &str) -> Option<SocialFeedPostView> {
    if let Ok(mut view) = serde_json::from_value::<SocialFeedPostView>(item.clone()) {
        if !self_id.is_empty() && view.author_id == self_id {
            view.is_self = true;
        }
        return Some(view);
    }
    let tid = item
        .get("tid")
        .or_else(|| item.get("id"))
        .and_then(Value::as_str)?
        .trim()
        .to_owned();
    if tid.is_empty() {
        return None;
    }
    let author_id = item
        .get("author_id")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_owned();
    let author_name = item
        .get("author_name")
        .and_then(Value::as_str)
        .unwrap_or(&author_id)
        .trim()
        .to_owned();
    let content = item
        .get("content")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let created_at_sec = item
        .get("created_at_sec")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let image_count = item
        .get("image_count")
        .and_then(Value::as_u64)
        .map(|n| n as usize)
        .unwrap_or(0);
    let comments = item
        .get("comments")
        .and_then(Value::as_array)
        .map(|list| {
            list.iter()
                .filter_map(|c| serde_json::from_value::<SocialFeedCommentView>(c.clone()).ok())
                .collect()
        })
        .unwrap_or_default();
    Some(SocialFeedPostView {
        tid,
        is_self: !self_id.is_empty() && author_id == self_id,
        author_id,
        author_name,
        content,
        created_at_sec,
        image_count,
        comments,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        io::Write,
        net::TcpListener,
        sync::{
            Arc,
            atomic::{AtomicBool, AtomicUsize, Ordering},
        },
        thread,
    };

    #[test]
    fn social_feed_unconfigured_and_outbound_image_containment() {
        let dir = std::env::temp_dir().join(format!("silian-sf-unconf-{}", uuid::Uuid::new_v4()));
        let allowed_dir = dir.join("allowed");
        let outside_dir = dir.join("outside");
        std::fs::create_dir_all(&allowed_dir).unwrap();
        std::fs::create_dir_all(&outside_dir).unwrap();

        let png = [0x89u8, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a];
        let allowed_img = allowed_dir.join("ok.png");
        let outside_img = outside_dir.join("secret.png");
        std::fs::write(&allowed_img, png).unwrap();
        std::fs::write(&outside_img, png).unwrap();

        let token = RedactedToken("TOP_SECRET_BEARER_TOKEN".into());
        let dbg = format!("{token:?}");
        assert!(!dbg.contains("TOP_SECRET_BEARER_TOKEN"));

        let client = SocialFeedClient::new("bot-1".into(), None, None);
        assert!(!client.is_configured());

        let media_cfg = OutboundMediaConfig {
            allowed_outbound_roots: vec![allowed_dir.to_string_lossy().into_owned()],
            ..OutboundMediaConfig::default()
        };

        // Escaped path MUST fail-closed with Invalid even when backend URL is unconfigured.
        assert_eq!(
            client.publish(
                "hello",
                &[outside_img.to_string_lossy().into_owned()],
                &media_cfg,
                2_000,
            ),
            Err(ProtoError::Invalid)
        );

        // Valid image path still cleanly reports Unavailable when unconfigured.
        assert_eq!(
            client.publish(
                "hello",
                &[allowed_img.to_string_lossy().into_owned()],
                &media_cfg,
                2_000,
            ),
            Err(ProtoError::Unavailable)
        );
        assert_eq!(
            client.list_self(5, false, 2_000),
            Err(ProtoError::Unavailable)
        );
        assert_eq!(
            client.view_feed(None, 5, 2_000),
            Err(ProtoError::Unavailable)
        );
        assert_eq!(
            client.delete_post("tid-1", 2_000),
            Err(ProtoError::Unavailable)
        );
        assert_eq!(
            client.reply_comment(SocialFeedReplyParams {
                tid: "tid-1",
                target_id: "user-2",
                comment_id: None,
                content: "nice",
                timeout_ms: 2_000,
            }),
            Err(ProtoError::Unavailable)
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    fn spawn_mock_social_feed_http(
        expected_bearer: &'static str,
        list_hits: Arc<AtomicUsize>,
        posts_state: Arc<Mutex<Vec<Value>>>,
        oversized_feed: Arc<AtomicBool>,
    ) -> (String, Arc<AtomicBool>, thread::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let addr = listener.local_addr().unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = stop.clone();

        let handle = thread::spawn(move || {
            while !stop_bg.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                        let mut req_buf = Vec::new();
                        let mut tmp = [0u8; 4096];
                        let mut content_len = 0usize;
                        let mut header_end = None;
                        while let Ok(n) = stream.read(&mut tmp) {
                            if n == 0 {
                                break;
                            }
                            req_buf.extend_from_slice(&tmp[..n]);
                            if header_end.is_none()
                                && let Some(pos) = req_buf.windows(4).position(|w| w == b"\r\n\r\n")
                            {
                                header_end = Some(pos + 4);
                                let headers = String::from_utf8_lossy(&req_buf[..pos]);
                                for line in headers.lines() {
                                    if let Some((k, v)) = line.split_once(':')
                                        && k.trim().eq_ignore_ascii_case("content-length")
                                    {
                                        content_len = v.trim().parse().unwrap_or(0);
                                    }
                                }
                            }
                            if let Some(end) = header_end
                                && req_buf.len() >= end + content_len
                            {
                                break;
                            }
                        }

                        let req_str = String::from_utf8_lossy(&req_buf);
                        let first_line = req_str.lines().next().unwrap_or("");
                        let auth_ok = req_str.lines().any(|l| {
                            l.eq_ignore_ascii_case(&format!(
                                "authorization: Bearer {expected_bearer}"
                            ))
                        });

                        let (status, body) = if !auth_ok {
                            (
                                "401 Unauthorized",
                                json!({"error": "unauthorized"}).to_string(),
                            )
                        } else if first_line.starts_with("GET /v1/posts") {
                            list_hits.fetch_add(1, Ordering::SeqCst);
                            let posts = posts_state.lock().unwrap().clone();
                            ("200 OK", json!({ "posts": posts }).to_string())
                        } else if first_line.starts_with("POST /v1/posts/")
                            && first_line.contains("/comments")
                        {
                            ("200 OK", json!({ "ok": true }).to_string())
                        } else if first_line.starts_with("POST /v1/posts ") {
                            let body_bytes = header_end.map(|e| &req_buf[e..]).unwrap_or(&[]);
                            let parsed: Value =
                                serde_json::from_slice(body_bytes).unwrap_or(Value::Null);
                            let img_count = parsed
                                .get("images")
                                .and_then(Value::as_array)
                                .map(|a| a.len())
                                .unwrap_or(0);
                            let tid = "sf-post-001".to_owned();
                            posts_state.lock().unwrap().push(json!({
                                "tid": tid,
                                "author_id": parsed["author_id"],
                                "author_name": "Bot",
                                "is_self": true,
                                "content": parsed["content"],
                                "created_at_sec": 1_795_330_800i64,
                                "image_count": img_count,
                                "comments": []
                            }));
                            ("200 OK", json!({ "tid": "sf-post-001" }).to_string())
                        } else if first_line.starts_with("DELETE /v1/posts/") {
                            posts_state.lock().unwrap().clear();
                            ("200 OK", json!({ "deleted": true }).to_string())
                        } else if first_line.starts_with("GET /v1/feed") {
                            if oversized_feed.load(Ordering::SeqCst) {
                                ("200 OK", "A".repeat(MAX_SOCIAL_FEED_RESPONSE_BYTES + 128))
                            } else {
                                let posts = posts_state.lock().unwrap().clone();
                                ("200 OK", json!({ "posts": posts }).to_string())
                            }
                        } else {
                            ("404 Not Found", json!({"error": "not_found"}).to_string())
                        };

                        let resp = format!(
                            "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        );
                        let _ = stream.write_all(resp.as_bytes());
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(10));
                    }
                    Err(_) => break,
                }
            }
        });
        (format!("http://{addr}"), stop, handle)
    }

    #[test]
    fn social_feed_mock_http_roundtrip_cache_and_invalidate() {
        let dir = std::env::temp_dir().join(format!("silian-sf-http-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let png = [0x89u8, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a];
        let allowed_img = dir.join("photo.png");
        std::fs::write(&allowed_img, png).unwrap();

        let list_hits = Arc::new(AtomicUsize::new(0));
        let posts_state = Arc::new(Mutex::new(Vec::new()));
        let oversized = Arc::new(AtomicBool::new(false));
        let (base_url, stop, handle) = spawn_mock_social_feed_http(
            "secret-feed-token",
            list_hits.clone(),
            posts_state.clone(),
            oversized.clone(),
        );

        let media_cfg = OutboundMediaConfig {
            allowed_outbound_roots: vec![dir.to_string_lossy().into_owned()],
            ..OutboundMediaConfig::default()
        };

        // Wrong token returns Unauthorized.
        let bad_client = SocialFeedClient::new(
            "9000".into(),
            Some(base_url.clone()),
            Some("wrong-token".into()),
        );
        assert_eq!(
            bad_client.list_self(5, false, 3_000),
            Err(ProtoError::Unauthorized)
        );

        let client = SocialFeedClient::new(
            "9000".into(),
            Some(base_url),
            Some("secret-feed-token".into()),
        );
        assert!(client.is_configured());

        // 1. Empty list is cached for 6h: second non-refresh call emits 0 HTTP requests.
        assert_eq!(client.list_self(5, false, 3_000).unwrap().len(), 0);
        assert_eq!(list_hits.load(Ordering::SeqCst), 1);
        assert_eq!(client.list_self(5, false, 3_000).unwrap().len(), 0);
        assert_eq!(list_hits.load(Ordering::SeqCst), 1);

        // 2. Explicit invalidate() forces fresh HTTP fetch.
        client.invalidate();
        assert_eq!(client.list_self(5, false, 3_000).unwrap().len(), 0);
        assert_eq!(list_hits.load(Ordering::SeqCst), 2);

        // 3. Publish with validated image sends base64 payload and invalidates cache.
        let tid = client
            .publish(
                "Sunny afternoon walk",
                &[allowed_img.to_string_lossy().into_owned()],
                &media_cfg,
                3_000,
            )
            .unwrap();
        assert_eq!(tid, "sf-post-001");

        let listed = client.list_self(5, false, 3_000).unwrap();
        assert_eq!(list_hits.load(Ordering::SeqCst), 3);
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].tid, "sf-post-001");
        assert_eq!(listed[0].content, "Sunny afternoon walk");
        assert_eq!(listed[0].image_count, 1);
        assert!(listed[0].is_self);

        // 4. Reply comment & view_feed roundtrip.
        client
            .reply_comment(SocialFeedReplyParams {
                tid: "sf-post-001",
                target_id: "1001",
                comment_id: Some("c-1"),
                content: "Thanks!",
                timeout_ms: 3_000,
            })
            .unwrap();
        let feed = client.view_feed(Some("1001"), 5, 3_000).unwrap();
        assert_eq!(feed.len(), 1);

        // 5. Over-2MiB response is rejected cleanly by bounded reader.
        oversized.store(true, Ordering::SeqCst);
        assert_eq!(
            client.view_feed(None, 5, 3_000),
            Err(ProtoError::Unavailable)
        );
        oversized.store(false, Ordering::SeqCst);

        // 6. Delete post clears server state and invalidates self-posts cache.
        client.delete_post("sf-post-001", 3_000).unwrap();
        assert_eq!(client.list_self(5, false, 3_000).unwrap().len(), 0);

        stop.store(true, Ordering::Relaxed);
        let _ = handle.join();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
