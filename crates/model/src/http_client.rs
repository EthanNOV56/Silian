//! Unified outbound HTTP client builder, explicit proxy resolution, and endpoint policy guard (`v19`).
//!
//! Enforces across every outbound Rust HTTP client:
//! - Explicit `connect_timeout` and total `timeout`
//! - Mandatory `redirect(reqwest::redirect::Policy::none())`
//! - Explicit proxy mode (`Direct` / `Env` / `Explicit` with `http`, `https`, `socks5`, `socks5h` & `no_proxy`)
//! - Strict split between `allow_private_data` (privacy) and `allow_private_endpoint` (LAN/container HTTP)
//! - Permanent hard block on cloud metadata & link-local IPs (`169.254.0.0/16`, `fe80::/10`, `0.0.0.0/8`, `::`)

use crate::ConfigError;
use reqwest::{Proxy, Url, blocking::Client, redirect::Policy};
use silian_protocol::{GlobalProxyMode, NetworkProxyConfigDto, ProxyMode};
use std::{
    fmt,
    net::{IpAddr, Ipv4Addr, Ipv6Addr},
    time::Duration,
};

const FORBIDDEN_ENDPOINT_QUERY_KEYS: &[&str] = &[
    "api_key",
    "apikey",
    "key",
    "token",
    "secret",
    "access_token",
    "auth",
];

#[derive(Clone, PartialEq, Eq)]
pub enum EffectiveProxy {
    Direct,
    Env,
    Explicit(String),
}

impl EffectiveProxy {
    pub fn display_redacted(&self) -> String {
        match self {
            Self::Direct => "direct".to_owned(),
            Self::Env => "env".to_owned(),
            Self::Explicit(url) => redact_proxy_url(url),
        }
    }
}

impl fmt::Debug for EffectiveProxy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.display_redacted())
    }
}

#[derive(Clone, Debug)]
pub struct HttpClientSpec {
    pub connect_timeout: Duration,
    pub timeout: Duration,
    pub proxy: EffectiveProxy,
}

impl HttpClientSpec {
    pub fn direct(timeout: Duration) -> Self {
        Self {
            connect_timeout: Duration::from_secs(10).min(timeout),
            timeout,
            proxy: EffectiveProxy::Direct,
        }
    }

    pub fn with_proxy(timeout: Duration, proxy: EffectiveProxy) -> Self {
        Self {
            connect_timeout: Duration::from_secs(10).min(timeout),
            timeout,
            proxy,
        }
    }
}

/// Redact embedded credentials from a proxy URL (`http://user:pass@host:port` -> `http://***@host:port`).
/// Never echoes plaintext passwords or usernames.
pub fn redact_proxy_url(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    if let Ok(parsed) = Url::parse(trimmed) {
        let scheme = parsed.scheme();
        let host = parsed.host_str().unwrap_or("unknown");
        let port = parsed.port().map_or_else(String::new, |p| format!(":{p}"));
        let auth_prefix = if !parsed.username().is_empty() || parsed.password().is_some() {
            "***@"
        } else {
            ""
        };
        return format!("{scheme}://{auth_prefix}{host}{port}");
    }
    if let Some((_, after_at)) = trimmed.rsplit_once('@') {
        return format!("***@{after_at}");
    }
    "<invalid_proxy>".to_owned()
}

/// Validate a proxy URL (`http://`, `https://`, `socks5://`, `socks5h://` with non-empty host).
pub fn validate_proxy_url(raw: &str) -> Result<Url, ConfigError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(ConfigError(
            "proxy_url cannot be empty in explicit mode".into(),
        ));
    }
    let url =
        Url::parse(trimmed).map_err(|_| ConfigError("proxy_url is not a valid URL".into()))?;
    match url.scheme() {
        "http" | "https" | "socks5" | "socks5h" => {}
        other => {
            return Err(ConfigError(format!(
                "unsupported proxy scheme '{other}'; expected http, https, socks5, or socks5h"
            )));
        }
    }
    if url.host().is_none() {
        return Err(ConfigError("proxy_url missing host".into()));
    }
    Ok(url)
}

fn unwrap_ipv4_mapped(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => IpAddr::V4(v4),
            None => IpAddr::V6(v6),
        },
        IpAddr::V4(v4) => IpAddr::V4(v4),
    }
}

fn is_permanently_blocked_v4(ip: Ipv4Addr) -> bool {
    let oct = ip.octets();
    // 0.0.0.0/8 (this network / unspecified)
    if oct[0] == 0 {
        return true;
    }
    // 169.254.0.0/16 (link-local & cloud instance metadata 169.254.169.254)
    if oct[0] == 169 && oct[1] == 254 {
        return true;
    }
    // 224.0.0.0/4 multicast & 240.0.0.0/4 reserved/broadcast
    if oct[0] >= 224 {
        return true;
    }
    false
}

fn is_permanently_blocked_v6(ip: Ipv6Addr) -> bool {
    if ip.is_unspecified() || ip.is_multicast() {
        return true;
    }
    // fe80::/10 link-local
    let seg0 = ip.segments()[0];
    (seg0 & 0xffc0) == 0xfe80
}

/// Permanently forbidden IPs regardless of `allow_private_endpoint`.
pub fn is_permanently_blocked_ip(ip: IpAddr) -> bool {
    match unwrap_ipv4_mapped(ip) {
        IpAddr::V4(v4) => is_permanently_blocked_v4(v4),
        IpAddr::V6(v6) => is_permanently_blocked_v6(v6),
    }
}

fn is_private_or_loopback_v4(ip: Ipv4Addr) -> bool {
    let oct = ip.octets();
    ip.is_loopback()
        || ip.is_private()
        // CGNAT 100.64.0.0/10
        || (oct[0] == 100 && (oct[1] & 0xc0) == 64)
}

fn is_private_or_loopback_v6(ip: Ipv6Addr) -> bool {
    if ip.is_loopback() {
        return true;
    }
    // fc00::/7 Unique Local Address (ULA)
    let seg0 = ip.segments()[0];
    (seg0 & 0xfe00) == 0xfc00
}

pub fn is_private_or_loopback_ip(ip: IpAddr) -> bool {
    match unwrap_ipv4_mapped(ip) {
        IpAddr::V4(v4) => is_private_or_loopback_v4(v4),
        IpAddr::V6(v6) => is_private_or_loopback_v6(v6),
    }
}

pub fn is_private_or_internal_hostname(host: &str) -> bool {
    let low = host.trim().trim_end_matches('.').to_ascii_lowercase();
    if low.is_empty() {
        return true;
    }
    if low == "localhost"
        || low.ends_with(".localhost")
        || low == "host.docker.internal"
        || low.ends_with(".local")
        || low.ends_with(".internal")
    {
        return true;
    }
    // Single-label container/LAN hostname (no dot, not an IP literal)
    !low.contains('.')
}

/// Returns true if `raw_url` points to `http://127.0.0.1...` or `http://[::1]...`.
pub fn is_loopback_http_url(raw_url: &str) -> bool {
    Url::parse(raw_url.trim())
        .is_ok_and(|u| u.scheme() == "http" && matches!(u.host_str(), Some("127.0.0.1" | "[::1]")))
}

/// Validate an endpoint URL against `allow_private_endpoint` and permanent cloud-metadata hard blocks.
pub fn validate_endpoint_with_policy(
    label: &str,
    raw_url: &str,
    allow_private_endpoint: bool,
) -> Result<Url, ConfigError> {
    let trimmed = raw_url.trim();
    if trimmed.is_empty() {
        return Err(ConfigError(format!("{label}: endpoint is empty")));
    }
    let url = Url::parse(trimmed)
        .map_err(|_| ConfigError(format!("{label}: endpoint is not a valid URL")))?;
    if !url.username().is_empty() || url.password().is_some() {
        return Err(ConfigError(format!(
            "{label}: endpoint must not contain embedded userinfo credentials"
        )));
    }
    for (k, _) in url.query_pairs() {
        let low = k.to_ascii_lowercase();
        if FORBIDDEN_ENDPOINT_QUERY_KEYS.iter().any(|f| *f == low) {
            return Err(ConfigError(format!(
                "{label}: endpoint must not carry secret query parameters"
            )));
        }
    }

    let Some(host_str) = url.host_str() else {
        return Err(ConfigError(format!("{label}: endpoint missing host")));
    };
    let clean_host = host_str.trim_matches(['[', ']']);
    let is_private_host = if let Ok(ip) = clean_host.parse::<IpAddr>() {
        if is_permanently_blocked_ip(ip) {
            return Err(ConfigError(format!(
                "{label}: endpoint IP is permanently blocked (metadata/link-local/reserved)"
            )));
        }
        is_private_or_loopback_ip(ip)
    } else {
        is_private_or_internal_hostname(clean_host)
    };

    if is_private_host && !allow_private_endpoint {
        return Err(ConfigError(format!(
            "{label}: private/loopback/internal endpoint requires allow_private_endpoint=true"
        )));
    }

    match url.scheme() {
        "https" => Ok(url),
        "http" => {
            if allow_private_endpoint {
                Ok(url)
            } else {
                Err(ConfigError(format!(
                    "{label}: http:// endpoint requires allow_private_endpoint=true"
                )))
            }
        }
        other => Err(ConfigError(format!(
            "{label}: unsupported endpoint scheme '{other}'"
        ))),
    }
}

/// Match a target host against a comma-separated `no_proxy` list (exact, `.domain`, or `*`).
pub fn host_matches_no_proxy(target_host: &str, no_proxy: &str) -> bool {
    let target = target_host
        .trim()
        .trim_matches(['[', ']'])
        .trim_end_matches('.')
        .to_ascii_lowercase();
    if target.is_empty() {
        return false;
    }
    for raw_entry in no_proxy.split([',', ' ', ';', '\t', '\n']) {
        let entry = raw_entry.trim().to_ascii_lowercase();
        if entry.is_empty() {
            continue;
        }
        if entry == "*" {
            return true;
        }
        let host_part = if let Some(rest) = entry.strip_prefix('[') {
            rest.split(']').next().unwrap_or(rest)
        } else if entry.matches(':').count() == 1 {
            entry.split(':').next().unwrap_or(&entry)
        } else {
            entry.as_str()
        };
        let norm = host_part.trim_end_matches('.');
        if norm.is_empty() {
            continue;
        }
        if let Some(suffix) = norm.strip_prefix('.') {
            if target == suffix || target.ends_with(norm) {
                return true;
            }
        } else if target == norm || target.ends_with(&format!(".{norm}")) {
            return true;
        }
    }
    false
}

/// Resolve the effective proxy for a request by combining Source override > Global config + `no_proxy`.
pub fn resolve_effective_proxy(
    global: &NetworkProxyConfigDto,
    source_mode: ProxyMode,
    source_proxy_url: &str,
    target_url: &str,
) -> Result<EffectiveProxy, ConfigError> {
    let (resolved_mode, resolved_url) = match source_mode {
        ProxyMode::Inherit => (global.default_proxy_mode, global.default_proxy_url.as_str()),
        ProxyMode::Direct => (GlobalProxyMode::Direct, ""),
        ProxyMode::Env => (GlobalProxyMode::Env, ""),
        ProxyMode::Explicit => (GlobalProxyMode::Explicit, source_proxy_url),
    };

    match resolved_mode {
        GlobalProxyMode::Direct => Ok(EffectiveProxy::Direct),
        GlobalProxyMode::Env => Ok(EffectiveProxy::Env),
        GlobalProxyMode::Explicit => {
            let trimmed_proxy = resolved_url.trim();
            let _ = validate_proxy_url(trimmed_proxy)?;
            let target_host = Url::parse(target_url.trim())
                .ok()
                .and_then(|u| u.host_str().map(str::to_owned))
                .unwrap_or_else(|| target_url.trim().to_owned());
            if host_matches_no_proxy(&target_host, &global.no_proxy) {
                return Ok(EffectiveProxy::Direct);
            }
            Ok(EffectiveProxy::Explicit(trimmed_proxy.to_owned()))
        }
    }
}

/// Build a production-hardened blocking `reqwest::blocking::Client`:
/// - Always sets `redirect(Policy::none())`
/// - Always sets `connect_timeout` and total `timeout`
/// - Applies explicit `Direct`, `Env` (system-proxy), or `Explicit(http/https/socks5/socks5h)` proxy
pub fn build_blocking_client(spec: &HttpClientSpec) -> Result<Client, ConfigError> {
    let total = spec.timeout.max(Duration::from_millis(500));
    let connect = spec
        .connect_timeout
        .min(total)
        .max(Duration::from_millis(200));
    let mut builder = Client::builder()
        .redirect(Policy::none())
        .connect_timeout(connect)
        .timeout(total);

    match &spec.proxy {
        EffectiveProxy::Direct => {
            builder = builder.no_proxy();
        }
        EffectiveProxy::Env => {
            // Keep reqwest `system-proxy` enabled so HTTP_PROXY/HTTPS_PROXY/ALL_PROXY/NO_PROXY apply.
        }
        EffectiveProxy::Explicit(proxy_url) => {
            let _ = validate_proxy_url(proxy_url)?;
            let proxy = Proxy::all(proxy_url.as_str()).map_err(|_| {
                ConfigError(format!(
                    "failed to configure explicit proxy '{}'",
                    redact_proxy_url(proxy_url)
                ))
            })?;
            builder = builder.no_proxy().proxy(proxy);
        }
    }

    builder
        .build()
        .map_err(|_| ConfigError("failed to initialize outbound HTTP client".into()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn endpoint_policy_matrix_and_permanent_metadata_block() {
        // Public https allowed regardless of flag
        assert!(validate_endpoint_with_policy("t", "https://api.openai.com/v1", false).is_ok());
        assert!(validate_endpoint_with_policy("t", "https://api.openai.com/v1", true).is_ok());

        // Private/loopback/container rejected when allow_private_endpoint=false
        for url in [
            "http://127.0.0.1:8080/v1",
            "http://[::1]:8080/v1",
            "http://localhost:11434/v1",
            "http://host.docker.internal:11434/v1",
            "http://192.168.1.10:8000/v1",
            "https://10.0.0.5/v1",
            "http://vllm-service:8000/v1",
        ] {
            assert!(
                validate_endpoint_with_policy("t", url, false).is_err(),
                "must reject {url} when allow_private_endpoint=false"
            );
            assert!(
                validate_endpoint_with_policy("t", url, true).is_ok(),
                "must allow {url} when allow_private_endpoint=true"
            );
        }

        // Permanent hard-blocks even when allow_private_endpoint=true
        for blocked in [
            "http://169.254.169.254/latest/meta-data/",
            "https://169.254.169.254/latest/meta-data/",
            "http://[::ffff:169.254.169.254]/latest/meta-data/",
            "http://[fe80::1]:8080/v1",
            "http://0.0.0.0:8080/v1",
            "http://[::]:8080/v1",
            "https://user:pass@api.openai.com/v1",
            "https://api.openai.com/v1?api_key=sk-secret",
        ] {
            assert!(
                validate_endpoint_with_policy("t", blocked, true).is_err(),
                "must ALWAYS reject {blocked}"
            );
        }
    }

    #[test]
    fn proxy_resolution_no_proxy_socks5_and_redaction() {
        assert_eq!(
            redact_proxy_url("socks5h://alice:supersecret@127.0.0.1:1080"),
            "socks5h://***@127.0.0.1:1080"
        );
        assert_eq!(
            redact_proxy_url("http://proxy.internal:7890"),
            "http://proxy.internal:7890"
        );

        let global = NetworkProxyConfigDto {
            default_proxy_mode: GlobalProxyMode::Explicit,
            default_proxy_url: "socks5h://127.0.0.1:1080".into(),
            no_proxy: "127.0.0.1,localhost,.internal".into(),
            sidecar_forward_env: true,
            updated_at_ms: 0,
            updated_by: "test".into(),
        };

        // Public host uses explicit socks5h proxy
        let eff_pub =
            resolve_effective_proxy(&global, ProxyMode::Inherit, "", "https://api.openai.com/v1")
                .unwrap();
        assert_eq!(
            eff_pub,
            EffectiveProxy::Explicit("socks5h://127.0.0.1:1080".into())
        );

        // Build client with socks5h proxy succeeds!
        let spec = HttpClientSpec::with_proxy(Duration::from_secs(5), eff_pub);
        assert!(build_blocking_client(&spec).is_ok());

        // no_proxy match downgrades to Direct
        let eff_bypass = resolve_effective_proxy(
            &global,
            ProxyMode::Inherit,
            "",
            "http://host.docker.internal:11434/v1",
        )
        .unwrap();
        assert_eq!(eff_bypass, EffectiveProxy::Direct);

        // Source-level Direct override bypasses global Explicit
        let eff_src =
            resolve_effective_proxy(&global, ProxyMode::Direct, "", "https://api.openai.com/v1")
                .unwrap();
        assert_eq!(eff_src, EffectiveProxy::Direct);
    }
}
