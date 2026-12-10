//! Anti-ban HTTP guard: per-platform rate limiting, positive/negative cache,
//! circuit breaker cooldown on anti-bot codes, zero auto-retries, strict SSRF protection,
//! bounded response reads, and opt-in legacy cookie isolation & scrubbing.

use crate::{
    parser::{detect_antibot_html, is_short_url_host},
    types::{MAX_HTML_BYTES, MAX_JSON_BYTES, MediaLifeSettings},
};
use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use chacha20poly1305::{
    ChaCha20Poly1305, Key, Nonce,
    aead::{Aead, KeyInit, OsRng, rand_core::RngCore},
};
use reqwest::{
    Url,
    blocking::Client,
    header::{
        ACCEPT, ACCEPT_LANGUAGE, CONTENT_TYPE, COOKIE, HeaderMap, HeaderValue, LOCATION, REFERER,
        USER_AGENT,
    },
};
use serde_json::Value;
use sha2::{Digest, Sha256};
use silian_model::http_client::{
    EffectiveProxy, HttpClientSpec, build_blocking_client, is_permanently_blocked_ip,
    is_private_or_internal_hostname, is_private_or_loopback_ip,
};
use std::{
    collections::BTreeMap,
    fs,
    io::Read,
    net::{IpAddr, ToSocketAddrs},
    path::Path,
    sync::Mutex,
    thread,
    time::{Duration, Instant},
};
use zeroize::Zeroize;

pub const DEFAULT_DESKTOP_UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) \
     AppleWebKit/537.36 (KHTML, like Gecko) Chrome/126.0.0.0 Safari/537.36";

pub const DEFAULT_MOBILE_H5_UA: &str = "Mozilla/5.0 (iPhone; CPU iPhone OS 17_5 like Mac OS X) \
     AppleWebKit/605.1.15 (KHTML, like Gecko) Version/17.5 Mobile/15E148 Safari/604.1";

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FetchError {
    SsrfBlocked(String),
    CooldownActive(String),
    AntiBot { status: u16, detail: String },
    HttpStatus(u16),
    TooLarge,
    Network(String),
    InvalidPayload,
}

#[derive(Clone, Debug)]
struct CachedJson {
    expires_at: Instant,
    value: Option<Value>,
}

#[derive(Default)]
struct GuardState {
    last_req: BTreeMap<String, Instant>,
    cooldown_until: BTreeMap<String, Instant>,
    json_cache: BTreeMap<String, CachedJson>,
}

pub struct AntiBanHttpClient {
    client: Client,
    min_interval: Duration,
    cooldown: Duration,
    cache_ttl: Duration,
    upstream_base_urls: BTreeMap<String, String>,
    state: Mutex<GuardState>,
}

impl AntiBanHttpClient {
    pub fn from_settings(settings: &MediaLifeSettings) -> Result<Self, String> {
        let timeout = Duration::from_secs_f64(settings.effective_timeout_secs());
        let client =
            build_blocking_client(&HttpClientSpec::with_proxy(timeout, EffectiveProxy::Env))
                .map_err(|e| format!("build media http client failed: {e}"))?;
        let upstream_base_urls = settings
            .upstream_base_urls
            .iter()
            .filter_map(|(k, v)| {
                let clean = v.trim().trim_end_matches('/').to_owned();
                if clean.is_empty() {
                    None
                } else {
                    Some((k.trim().to_ascii_lowercase(), clean))
                }
            })
            .collect();
        Ok(Self {
            client,
            min_interval: Duration::from_millis(settings.min_request_interval_ms.min(10_000)),
            cooldown: Duration::from_secs(settings.rate_limit_cooldown_secs.clamp(5, 3600)),
            cache_ttl: Duration::from_secs(settings.cache_ttl_secs.clamp(5, 3600)),
            upstream_base_urls,
            state: Mutex::new(GuardState::default()),
        })
    }

    pub fn upstream_base(&self, platform: &str, default_base: &str) -> String {
        self.upstream_base_urls
            .get(platform)
            .cloned()
            .unwrap_or_else(|| default_base.to_owned())
    }

    pub fn has_upstream_override(&self, platform: &str) -> bool {
        self.upstream_base_urls.contains_key(platform)
    }

    pub fn is_in_cooldown(&self, platform: &str) -> bool {
        let now = Instant::now();
        let g = self.state.lock().unwrap_or_else(|e| e.into_inner());
        g.cooldown_until
            .get(platform)
            .is_some_and(|&until| until > now)
    }

    pub fn trigger_cooldown(&self, platform: &str) {
        let until = Instant::now() + self.cooldown;
        let mut g = self.state.lock().unwrap_or_else(|e| e.into_inner());
        g.cooldown_until.insert(platform.to_owned(), until);
    }

    fn check_cooldown_and_pace(
        &self,
        platform: &str,
        is_whitelisted_test: bool,
    ) -> Result<(), FetchError> {
        let sleep_dur = {
            let now = Instant::now();
            let mut g = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(&until) = g.cooldown_until.get(platform)
                && until > now
            {
                return Err(FetchError::CooldownActive(platform.to_owned()));
            }
            if is_whitelisted_test || self.min_interval.is_zero() {
                g.last_req.insert(platform.to_owned(), now);
                Duration::ZERO
            } else if let Some(&prev) = g.last_req.get(platform) {
                let elapsed = now.saturating_duration_since(prev);
                if elapsed < self.min_interval {
                    let wait = self.min_interval.saturating_sub(elapsed);
                    g.last_req.insert(platform.to_owned(), now + wait);
                    wait
                } else {
                    g.last_req.insert(platform.to_owned(), now);
                    Duration::ZERO
                }
            } else {
                g.last_req.insert(platform.to_owned(), now);
                Duration::ZERO
            }
        };
        if !sleep_dur.is_zero() {
            thread::sleep(sleep_dur);
        }
        Ok(())
    }

    fn cache_get_json(&self, key: &str) -> Option<Option<Value>> {
        let now = Instant::now();
        let g = self.state.lock().unwrap_or_else(|e| e.into_inner());
        g.json_cache
            .get(key)
            .filter(|e| e.expires_at > now)
            .map(|e| e.value.clone())
    }

    fn cache_put_json(&self, key: String, val: Option<Value>) {
        let now = Instant::now();
        let mut g = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if g.json_cache.len() >= 256 {
            g.json_cache.retain(|_, v| v.expires_at > now);
            if g.json_cache.len() >= 256 {
                g.json_cache.clear();
            }
        }
        g.json_cache.insert(
            key,
            CachedJson {
                expires_at: now + self.cache_ttl,
                value: val,
            },
        );
    }

    /// Safely expand known short URLs with SSRF validation on every redirect hop (max 5 hops).
    pub fn expand_short_url(&self, raw_url: &str) -> String {
        let Ok(mut current) = validate_outbound_url(raw_url, &self.upstream_base_urls) else {
            return raw_url.to_owned();
        };
        let host = current.host_str().unwrap_or("");
        if !is_short_url_host(host) {
            return raw_url.to_owned();
        }
        for _ in 0..5 {
            let mut headers = HeaderMap::new();
            if let Ok(ua) = HeaderValue::from_str(DEFAULT_MOBILE_H5_UA) {
                headers.insert(USER_AGENT, ua);
            }
            let Ok(resp) = self.client.get(current.as_str()).headers(headers).send() else {
                break;
            };
            if resp.status().is_redirection()
                && let Some(loc) = resp.headers().get(LOCATION).and_then(|v| v.to_str().ok())
                && let Ok(next_url) = current.join(loc)
                && let Ok(validated) =
                    validate_outbound_url(next_url.as_str(), &self.upstream_base_urls)
            {
                current = validated;
                continue;
            }
            break;
        }
        current.to_string()
    }

    /// Follow up to 4 redirects manually with SSRF validation at every hop and zero retries.
    fn send_get_following_safe_redirects(
        &self,
        url: &Url,
        headers: &HeaderMap,
        max_hops: usize,
    ) -> Result<(String, reqwest::blocking::Response), FetchError> {
        let mut current = url.clone();
        for hop in 0..=max_hops {
            let resp = self
                .client
                .get(current.as_str())
                .headers(headers.clone())
                .send()
                .map_err(|e| FetchError::Network(e.to_string()))?;
            if resp.status().is_redirection()
                && hop < max_hops
                && let Some(loc) = resp.headers().get(LOCATION).and_then(|v| v.to_str().ok())
            {
                let joined = current.join(loc).map_err(|_| FetchError::InvalidPayload)?;
                current = validate_outbound_url(joined.as_str(), &self.upstream_base_urls)
                    .map_err(FetchError::SsrfBlocked)?;
                continue;
            }
            return Ok((current.to_string(), resp));
        }
        Err(FetchError::Network("too many redirects".into()))
    }

    pub fn get_bytes(
        &self,
        platform: &str,
        raw_url: &str,
        max_bytes: usize,
        cookie: &str,
        referer: &str,
        ua: &str,
    ) -> Result<(String, String, Vec<u8>), FetchError> {
        let url = validate_outbound_url(raw_url, &self.upstream_base_urls)
            .map_err(FetchError::SsrfBlocked)?;
        let whitelisted = is_whitelisted_upstream(&url, &self.upstream_base_urls);
        self.check_cooldown_and_pace(platform, whitelisted)?;

        let headers = build_request_headers(ua, referer, cookie, None);
        let (final_url, resp) = self.send_get_following_safe_redirects(&url, &headers, 4)?;
        let status = resp.status().as_u16();
        if matches!(status, 403 | 412 | 429 | 461 | 471) {
            self.trigger_cooldown(platform);
            return Err(FetchError::AntiBot {
                status,
                detail: format!("http_{status}"),
            });
        }
        if !(200..=299).contains(&status) {
            return Err(FetchError::HttpStatus(status));
        }
        let ctype = resp
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .split(';')
            .next()
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        let mut buf = Vec::new();
        resp.take((max_bytes as u64).saturating_add(1))
            .read_to_end(&mut buf)
            .map_err(|e| FetchError::Network(e.to_string()))?;
        if buf.len() > max_bytes {
            return Err(FetchError::TooLarge);
        }
        Ok((final_url, ctype, buf))
    }

    pub fn get_json(
        &self,
        platform: &str,
        raw_url: &str,
        cookie: &str,
        referer: &str,
    ) -> Result<Value, FetchError> {
        let cache_key = format!("json:{platform}:{raw_url}:{}", !cookie.is_empty());
        if let Some(hit) = self.cache_get_json(&cache_key) {
            return hit.ok_or_else(|| FetchError::AntiBot {
                status: 412,
                detail: "negative_cache".into(),
            });
        }
        let url = validate_outbound_url(raw_url, &self.upstream_base_urls)
            .map_err(FetchError::SsrfBlocked)?;
        let whitelisted = is_whitelisted_upstream(&url, &self.upstream_base_urls);
        self.check_cooldown_and_pace(platform, whitelisted)?;

        let headers = build_request_headers(
            DEFAULT_DESKTOP_UA,
            referer,
            cookie,
            Some("application/json"),
        );
        let (_, resp) = self.send_get_following_safe_redirects(&url, &headers, 4)?;
        let status = resp.status().as_u16();
        if matches!(status, 403 | 412 | 429 | 461 | 471) {
            self.trigger_cooldown(platform);
            self.cache_put_json(cache_key, None);
            return Err(FetchError::AntiBot {
                status,
                detail: format!("http_{status}"),
            });
        }
        if !(200..=299).contains(&status) {
            return Err(FetchError::HttpStatus(status));
        }
        let mut buf = Vec::new();
        resp.take((MAX_JSON_BYTES as u64).saturating_add(1))
            .read_to_end(&mut buf)
            .map_err(|e| FetchError::Network(e.to_string()))?;
        if buf.len() > MAX_JSON_BYTES {
            return Err(FetchError::TooLarge);
        }
        let val: Value = serde_json::from_slice(&buf).map_err(|_| FetchError::InvalidPayload)?;
        if let Some(code) = val.get("code").and_then(Value::as_i64)
            && ((platform == "bilibili" && matches!(code, -352 | -412))
                || (platform == "netease" && matches!(code, -460 | 406)))
        {
            self.trigger_cooldown(platform);
            self.cache_put_json(cache_key, None);
            return Err(FetchError::AntiBot {
                status: 412,
                detail: format!("api_code_{code}"),
            });
        }
        self.cache_put_json(cache_key, Some(val.clone()));
        Ok(val)
    }

    pub fn get_html(
        &self,
        platform: &str,
        raw_url: &str,
        cookie: &str,
        referer: &str,
        mobile_ua: bool,
    ) -> Result<(String, String), FetchError> {
        let url = validate_outbound_url(raw_url, &self.upstream_base_urls)
            .map_err(FetchError::SsrfBlocked)?;
        let whitelisted = is_whitelisted_upstream(&url, &self.upstream_base_urls);
        self.check_cooldown_and_pace(platform, whitelisted)?;

        let ua = if mobile_ua {
            DEFAULT_MOBILE_H5_UA
        } else {
            DEFAULT_DESKTOP_UA
        };
        let headers = build_request_headers(
            ua,
            referer,
            cookie,
            Some("text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8"),
        );
        let (final_url, resp) = self.send_get_following_safe_redirects(&url, &headers, 4)?;
        let status = resp.status().as_u16();
        if matches!(status, 403 | 412 | 429 | 461 | 471) {
            self.trigger_cooldown(platform);
            return Err(FetchError::AntiBot {
                status,
                detail: format!("http_{status}"),
            });
        }
        if !(200..=299).contains(&status) {
            return Err(FetchError::HttpStatus(status));
        }
        let mut buf = Vec::new();
        resp.take((MAX_HTML_BYTES as u64).saturating_add(1))
            .read_to_end(&mut buf)
            .map_err(|e| FetchError::Network(e.to_string()))?;
        if buf.len() > MAX_HTML_BYTES {
            return Err(FetchError::TooLarge);
        }
        let html = String::from_utf8_lossy(&buf).into_owned();
        if detect_antibot_html(&html) {
            self.trigger_cooldown(platform);
            return Err(FetchError::AntiBot {
                status,
                detail: "html_antibot_gate".into(),
            });
        }
        Ok((final_url, html))
    }

    /// Bounded `application/x-www-form-urlencoded` POST returning JSON (zero retries, full anti-ban & SSRF).
    pub fn post_form_json(
        &self,
        platform: &str,
        raw_url: &str,
        form_body: &str,
        cookie: &str,
        referer: &str,
    ) -> Result<Value, FetchError> {
        let url = validate_outbound_url(raw_url, &self.upstream_base_urls)
            .map_err(FetchError::SsrfBlocked)?;
        let whitelisted = is_whitelisted_upstream(&url, &self.upstream_base_urls);
        self.check_cooldown_and_pace(platform, whitelisted)?;

        let mut headers = build_request_headers(
            DEFAULT_DESKTOP_UA,
            referer,
            cookie,
            Some("application/json"),
        );
        headers.insert(
            CONTENT_TYPE,
            HeaderValue::from_static("application/x-www-form-urlencoded"),
        );
        let resp = self
            .client
            .post(url.as_str())
            .headers(headers)
            .body(form_body.to_owned())
            .send()
            .map_err(|e| FetchError::Network(e.to_string()))?;
        let status = resp.status().as_u16();
        if matches!(status, 403 | 412 | 429 | 461 | 471) {
            self.trigger_cooldown(platform);
            return Err(FetchError::AntiBot {
                status,
                detail: format!("http_{status}"),
            });
        }
        if !(200..=299).contains(&status) {
            return Err(FetchError::HttpStatus(status));
        }
        let mut buf = Vec::new();
        resp.take((MAX_JSON_BYTES as u64).saturating_add(1))
            .read_to_end(&mut buf)
            .map_err(|e| FetchError::Network(e.to_string()))?;
        if buf.len() > MAX_JSON_BYTES {
            return Err(FetchError::TooLarge);
        }
        let val: Value = serde_json::from_slice(&buf).map_err(|_| FetchError::InvalidPayload)?;
        if let Some(code) = val.get("code").and_then(Value::as_i64)
            && platform == "netease"
            && matches!(code, -460 | 406)
        {
            self.trigger_cooldown(platform);
            return Err(FetchError::AntiBot {
                status: 412,
                detail: format!("api_code_{code}"),
            });
        }
        Ok(val)
    }

    /// Call an optional isolated private/loopback collector container (`external_resolver_url`).
    pub fn post_external_resolver(
        &self,
        resolver_url: &str,
        payload: &Value,
    ) -> Result<Value, FetchError> {
        let validated =
            validate_external_resolver_url(resolver_url).map_err(FetchError::SsrfBlocked)?;
        let resp = self
            .client
            .post(validated.as_str())
            .header(USER_AGENT, DEFAULT_DESKTOP_UA)
            .json(payload)
            .send()
            .map_err(|e| FetchError::Network(e.to_string()))?;
        let status = resp.status().as_u16();
        if !(200..=299).contains(&status) {
            return Err(FetchError::HttpStatus(status));
        }
        let mut buf = Vec::new();
        resp.take((MAX_JSON_BYTES as u64).saturating_add(1))
            .read_to_end(&mut buf)
            .map_err(|e| FetchError::Network(e.to_string()))?;
        if buf.len() > MAX_JSON_BYTES {
            return Err(FetchError::TooLarge);
        }
        serde_json::from_slice(&buf).map_err(|_| FetchError::InvalidPayload)
    }
}

fn build_request_headers(ua: &str, referer: &str, cookie: &str, accept: Option<&str>) -> HeaderMap {
    let mut headers = HeaderMap::new();
    if let Ok(v) = HeaderValue::from_str(ua) {
        headers.insert(USER_AGENT, v);
    }
    if let Some(a) = accept
        && let Ok(v) = HeaderValue::from_str(a)
    {
        headers.insert(ACCEPT, v);
    }
    headers.insert(
        ACCEPT_LANGUAGE,
        HeaderValue::from_static("zh-CN,zh;q=0.9,en;q=0.8"),
    );
    if !referer.is_empty()
        && let Ok(v) = HeaderValue::from_str(referer)
    {
        headers.insert(REFERER, v);
    }
    if !cookie.is_empty()
        && let Ok(v) = HeaderValue::from_str(cookie)
    {
        headers.insert(COOKIE, v);
    }
    headers
}

fn is_whitelisted_upstream(url: &Url, allowed_base_urls: &BTreeMap<String, String>) -> bool {
    let host = url.host_str().unwrap_or("");
    let port = url.port_or_known_default();
    allowed_base_urls.values().any(|base| {
        Url::parse(base).is_ok_and(|bu| {
            bu.scheme() == url.scheme()
                && bu.host_str() == Some(host)
                && bu.port_or_known_default() == port
        })
    })
}

/// Strict outbound SSRF guard.
/// Public URLs must never resolve to loopback, private, link-local, or cloud-metadata IPs.
/// Offline mock servers are only permitted when explicitly listed in `upstream_base_urls`.
pub fn validate_outbound_url(
    raw_url: &str,
    allowed_base_urls: &BTreeMap<String, String>,
) -> Result<Url, String> {
    let trimmed = raw_url.trim();
    let url = Url::parse(trimmed).map_err(|_| "invalid url".to_owned())?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err("unsupported scheme".into());
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err("userinfo in url is forbidden".into());
    }
    let host = url
        .host_str()
        .ok_or_else(|| "url missing host".to_owned())?;
    let clean_host = host.trim_matches(['[', ']']);

    if let Ok(ip) = clean_host.parse::<IpAddr>() {
        if is_permanently_blocked_ip(ip) {
            return Err("permanently blocked ip".into());
        }
        if is_private_or_loopback_ip(ip) && !is_whitelisted_upstream(&url, allowed_base_urls) {
            return Err("private or loopback ip rejected".into());
        }
        return Ok(url);
    }

    if is_whitelisted_upstream(&url, allowed_base_urls) {
        return Ok(url);
    }

    if is_private_or_internal_hostname(clean_host) {
        return Err("internal hostname rejected".into());
    }

    let port = url.port_or_known_default().unwrap_or(80);
    if let Ok(addrs) = (clean_host, port).to_socket_addrs() {
        for addr in addrs {
            let ip = addr.ip();
            if is_permanently_blocked_ip(ip) || is_private_or_loopback_ip(ip) {
                return Err("dns resolved to private or blocked ip".into());
            }
        }
    }
    Ok(url)
}

/// Opposite guard for `external_resolver_url` (sidecar-style isolated collector):
/// strictly requires loopback or private/Docker-internal address and rejects public endpoints.
pub fn validate_external_resolver_url(raw_url: &str) -> Result<Url, String> {
    let trimmed = raw_url.trim();
    let url = Url::parse(trimmed).map_err(|_| "invalid external_resolver_url".to_owned())?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err("external_resolver_url must use http or https".into());
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err("external_resolver_url must not contain userinfo".into());
    }
    let host = url
        .host_str()
        .ok_or_else(|| "external_resolver_url missing host".to_owned())?;
    let clean_host = host.trim_matches(['[', ']']);
    if let Ok(ip) = clean_host.parse::<IpAddr>() {
        if is_permanently_blocked_ip(ip) || !is_private_or_loopback_ip(ip) {
            return Err("external_resolver_url must target loopback or private ip".into());
        }
        return Ok(url);
    }
    if !is_private_or_internal_hostname(clean_host) {
        return Err("external_resolver_url must target loopback or private internal host".into());
    }
    let port = url.port_or_known_default().unwrap_or(80);
    let addrs: Vec<_> = (clean_host, port)
        .to_socket_addrs()
        .map_err(|_| "external_resolver_url hostname could not resolve".to_owned())?
        .collect();
    if addrs.is_empty()
        || addrs
            .iter()
            .any(|a| is_permanently_blocked_ip(a.ip()) || !is_private_or_loopback_ip(a.ip()))
    {
        return Err("external_resolver_url resolved outside private/loopback range".into());
    }
    Ok(url)
}

// ------------------------------------------------------------------
// Opt-in legacy cookie file loader & token-level secret scrubber
// ------------------------------------------------------------------

fn select_cookie_value(entry: &Value) -> String {
    if let Some(raw) = entry.as_str() {
        return raw.trim().to_owned();
    }
    let Some(obj) = entry.as_object() else {
        return String::new();
    };
    if let Some(ck) = obj.get("cookie").and_then(Value::as_str) {
        let status = obj
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or("active");
        return if status == "active" {
            ck.trim().to_owned()
        } else {
            String::new()
        };
    }
    for preferred in ["default", "owner_vip"] {
        if let Some(row) = obj.get(preferred).and_then(Value::as_object)
            && row
                .get("status")
                .and_then(Value::as_str)
                .unwrap_or("active")
                == "active"
            && let Some(val) = row.get("cookie").and_then(Value::as_str)
            && !val.trim().is_empty()
        {
            return val.trim().to_owned();
        }
    }
    for row_val in obj.values() {
        if let Some(row) = row_val.as_object()
            && row
                .get("status")
                .and_then(Value::as_str)
                .unwrap_or("active")
                == "active"
            && let Some(val) = row.get("cookie").and_then(Value::as_str)
            && !val.trim().is_empty()
        {
            return val.trim().to_owned();
        }
    }
    String::new()
}

/// Load cookies ONLY when `allow_legacy_cookie_file == true`.
/// When disabled (the default), always returns an empty map so zero cookies are read or sent.
pub fn load_legacy_cookies(
    allow_legacy_cookie_file: bool,
    cookie_file: &str,
) -> BTreeMap<String, String> {
    if !allow_legacy_cookie_file {
        return BTreeMap::new();
    }
    let resolved = if !cookie_file.trim().is_empty() {
        cookie_file.trim().to_owned()
    } else {
        std::env::var("SILIAN_MEDIA_COOKIE_FILE")
            .ok()
            .map(|s| s.trim().to_owned())
            .unwrap_or_default()
    };
    if resolved.is_empty() {
        return BTreeMap::new();
    }
    let Ok(text) = fs::read_to_string(Path::new(&resolved)) else {
        return BTreeMap::new();
    };
    let Ok(parsed) = serde_json::from_str::<Value>(&text) else {
        return BTreeMap::new();
    };
    let Some(obj) = parsed.as_object() else {
        return BTreeMap::new();
    };
    let mut out = BTreeMap::new();
    for plat in ["bilibili", "netease", "xiaohongshu"] {
        if let Some(entry) = obj.get(plat) {
            let val = select_cookie_value(entry);
            if !val.is_empty() {
                out.insert(plat.to_owned(), val);
            }
        }
    }
    out
}

pub fn scrub_secrets(
    text: &str,
    cookies: &BTreeMap<String, String>,
    extra_secrets: &[String],
) -> String {
    let mut clean = text.to_owned();
    for val in cookies.values() {
        if val.is_empty() {
            continue;
        }
        if clean.contains(val.as_str()) {
            clean = clean.replace(val.as_str(), "[REDACTED]");
        }
        for part in val.split(';') {
            let tok = part.trim();
            if tok.len() >= 8 && clean.contains(tok) {
                clean = clean.replace(tok, "[REDACTED]");
            }
            if let Some((_, subval)) = tok.split_once('=') {
                let sv = subval.trim();
                if sv.len() >= 8 && clean.contains(sv) {
                    clean = clean.replace(sv, "[REDACTED]");
                }
            }
        }
    }
    for secret in extra_secrets {
        let s = secret.trim();
        if !s.is_empty() && clean.contains(s) {
            clean = clean.replace(s, "[REDACTED]");
        }
    }
    clean
}

// ------------------------------------------------------------------
// NetEase-only VIP cookie parser (Netscape cookies.txt / JSON / raw) & ChaCha20-Poly1305 envelope
// ------------------------------------------------------------------

const CRED_ENVELOPE_PREFIX: &str = "SLML1:";

/// Parse a NetEase Cloud Music cookie from any of:
/// 1. Browser-exported Netscape `cookies.txt` (strictly filtering domain `music.163.com`
///    and extracting ONLY `MUSIC_U` and `__csrf`, discarding every other site!)
/// 2. JSON (`cookies.json` / `media_accounts.json`)
/// 3. Raw HTTP `Cookie:` header string (extracting ONLY `MUSIC_U` and `__csrf`)
/// 4. Bare `MUSIC_U` token value (`>= 32` non-whitespace chars)
pub fn parse_netease_cookie_input(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }

    // 1. JSON format (`{"netease": ...}` or `{"cookie": "..."}`)
    if trimmed.starts_with('{')
        && let Ok(parsed) = serde_json::from_str::<Value>(trimmed)
    {
        if let Some(ne) = parsed.get("netease") {
            let sel = select_cookie_value(ne);
            if !sel.is_empty() {
                return extract_netease_tokens_from_header(&sel);
            }
        }
        let sel = select_cookie_value(&parsed);
        if !sel.is_empty() {
            return extract_netease_tokens_from_header(&sel);
        }
    }

    // 2. Netscape `cookies.txt` format (7 tab-separated columns)
    let mut music_u = String::new();
    let mut csrf = String::new();
    let mut saw_netscape = false;
    for line in trimmed.lines() {
        let l = line.trim();
        if l.is_empty() || (l.starts_with('#') && !l.starts_with("#HttpOnly_")) {
            continue;
        }
        let clean_line = l.strip_prefix("#HttpOnly_").unwrap_or(l);
        let cols: Vec<&str> = clean_line.split('\t').collect();
        if cols.len() >= 7 {
            saw_netscape = true;
            let domain = cols
                .first()
                .copied()
                .unwrap_or("")
                .trim()
                .trim_start_matches('.')
                .to_ascii_lowercase();
            let is_netease_domain = domain == "music.163.com" || domain.ends_with(".music.163.com");
            if !is_netease_domain {
                continue;
            }
            let name = cols.get(5).copied().unwrap_or("").trim();
            let val = cols.get(6).copied().unwrap_or("").trim();
            if name == "MUSIC_U" && !val.is_empty() {
                music_u = val.to_owned();
            } else if name == "__csrf" && !val.is_empty() {
                csrf = val.to_owned();
            }
        }
    }
    if saw_netscape {
        return format_netease_cookie_pair(&music_u, &csrf);
    }

    // 3. Raw Cookie header (`MUSIC_U=...; __csrf=...`)
    let from_header = extract_netease_tokens_from_header(trimmed);
    if !from_header.is_empty() {
        return from_header;
    }

    // 4. Bare MUSIC_U token (no spaces/semicolons/equals, >= 32 printable ASCII chars)
    if trimmed.len() >= 32
        && trimmed
            .bytes()
            .all(|b| b.is_ascii_graphic() && !matches!(b, b';' | b'=' | b'"' | b'\''))
    {
        return format!("MUSIC_U={trimmed}");
    }
    String::new()
}

fn extract_netease_tokens_from_header(header: &str) -> String {
    let mut music_u = String::new();
    let mut csrf = String::new();
    for part in header.split(';') {
        let tok = part.trim();
        let Some((k, v)) = tok.split_once('=') else {
            continue;
        };
        let key = k.trim();
        let val = v.trim();
        if key == "MUSIC_U" && !val.is_empty() {
            music_u = val.to_owned();
        } else if key == "__csrf" && !val.is_empty() {
            csrf = val.to_owned();
        }
    }
    format_netease_cookie_pair(&music_u, &csrf)
}

fn format_netease_cookie_pair(music_u: &str, csrf: &str) -> String {
    if music_u.is_empty() {
        return String::new();
    }
    if csrf.is_empty() {
        format!("MUSIC_U={music_u}")
    } else {
        format!("MUSIC_U={music_u}; __csrf={csrf}")
    }
}

/// Load a dedicated NetEase VIP cookie (priority: encrypted DB -> `netease_cookie_file` ->
/// `SILIAN_NETEASE_COOKIE_FILE` -> `netease_cookie_env` -> opt-in legacy `cookie_file`).
pub fn resolve_netease_cookie(
    settings: &MediaLifeSettings,
    encrypted_db_cookie: Option<String>,
    legacy_cookie: Option<&str>,
) -> (String, &'static str) {
    if let Some(db_ck) = encrypted_db_cookie {
        let norm = parse_netease_cookie_input(&db_ck);
        if !norm.is_empty() {
            return (norm, "encrypted_db");
        }
    }
    let file_path = if !settings.netease_cookie_file.trim().is_empty() {
        settings.netease_cookie_file.trim().to_owned()
    } else {
        std::env::var("SILIAN_NETEASE_COOKIE_FILE")
            .ok()
            .map(|s| s.trim().to_owned())
            .unwrap_or_default()
    };
    if !file_path.is_empty()
        && let Ok(raw) = fs::read_to_string(Path::new(&file_path))
    {
        let norm = parse_netease_cookie_input(&raw);
        if !norm.is_empty() {
            return (norm, "cookie_file");
        }
    }
    let env_name = settings.netease_cookie_env.trim();
    if !env_name.is_empty()
        && let Ok(raw) = std::env::var(env_name)
    {
        let norm = parse_netease_cookie_input(&raw);
        if !norm.is_empty() {
            return (norm, "env");
        }
    }
    if let Some(leg) = legacy_cookie
        && !leg.trim().is_empty()
    {
        return (leg.trim().to_owned(), "legacy");
    }
    (String::new(), "guest")
}

fn load_or_create_cred_key(data_dir: &Path, key_env_name: &str) -> Result<[u8; 32], String> {
    let env_name = key_env_name.trim();
    if !env_name.is_empty()
        && let Ok(pass) = std::env::var(env_name)
        && !pass.trim().is_empty()
    {
        let mut hasher = Sha256::new();
        hasher.update(b"silian-media-cred-v1:");
        hasher.update(pass.trim().as_bytes());
        let digest = hasher.finalize();
        let mut out = [0u8; 32];
        out.copy_from_slice(&digest);
        return Ok(out);
    }

    let key_path = data_dir.join("media_cred.key");
    if let Ok(raw) = fs::read_to_string(&key_path)
        && let Ok(decoded) = BASE64.decode(raw.trim())
        && decoded.len() == 32
    {
        let mut out = [0u8; 32];
        out.copy_from_slice(&decoded);
        return Ok(out);
    }

    let mut key = [0u8; 32];
    OsRng.fill_bytes(&mut key);
    let encoded = BASE64.encode(key);
    fs::write(&key_path, encoded).map_err(|e| format!("write media_cred.key failed: {e}"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&key_path, fs::Permissions::from_mode(0o600));
    }
    Ok(key)
}

pub fn encrypt_credential(
    data_dir: &Path,
    key_env_name: &str,
    plaintext: &str,
) -> Result<String, String> {
    let mut key_bytes = load_or_create_cred_key(data_dir, key_env_name)?;
    let cipher = ChaCha20Poly1305::new(Key::from_slice(&key_bytes));
    key_bytes.zeroize();
    let mut nonce_bytes = [0u8; 12];
    OsRng.fill_bytes(&mut nonce_bytes);
    let nonce = Nonce::from_slice(&nonce_bytes);
    let ct = cipher
        .encrypt(nonce, plaintext.as_bytes())
        .map_err(|_| "credential encryption failed".to_owned())?;
    let mut blob = Vec::with_capacity(12 + ct.len());
    blob.extend_from_slice(&nonce_bytes);
    blob.extend_from_slice(&ct);
    Ok(format!("{CRED_ENVELOPE_PREFIX}{}", BASE64.encode(&blob)))
}

pub fn decrypt_credential(
    data_dir: &Path,
    key_env_name: &str,
    envelope: &str,
) -> Result<String, String> {
    let b64 = envelope
        .trim()
        .strip_prefix(CRED_ENVELOPE_PREFIX)
        .ok_or_else(|| "unsupported credential envelope".to_owned())?;
    let blob = BASE64
        .decode(b64)
        .map_err(|_| "corrupt credential base64".to_owned())?;
    let Some(nonce_bytes) = blob.get(..12) else {
        return Err("corrupt credential nonce".into());
    };
    let Some(ct) = blob.get(12..) else {
        return Err("corrupt credential ciphertext".into());
    };
    let mut key_bytes = load_or_create_cred_key(data_dir, key_env_name)?;
    let cipher = ChaCha20Poly1305::new(Key::from_slice(&key_bytes));
    key_bytes.zeroize();
    let mut plain = cipher
        .decrypt(Nonce::from_slice(nonce_bytes), ct)
        .map_err(|_| "credential decryption failed".to_owned())?;
    let text =
        String::from_utf8(plain.clone()).map_err(|_| "credential utf8 decode failed".to_owned())?;
    plain.zeroize();
    Ok(text)
}
