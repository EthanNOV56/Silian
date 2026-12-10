//! Read-only external reality weather anchor client (Open-Meteo, API-key free).
//! Always invoked outside SQLite transactions with strict timeout, size limit, no redirects,
//! and automatic fallback to `silian_world::deterministic_fallback_weather`.

use crate::http_client::{
    HttpClientSpec, build_blocking_client, resolve_effective_proxy, validate_endpoint_with_policy,
};
use serde_json::Value;
use silian_protocol::{ExternalAnchorConfig, NetworkProxyConfigDto, ProxyMode};
use silian_world::{ExternalWeatherSnapshot, deterministic_fallback_weather, wmo_weather_info};
use std::{io::Read, time::Duration};

const MAX_WEATHER_RESPONSE_BYTES: usize = 64 * 1024;

#[derive(Clone, Debug)]
pub struct WeatherFetchOutcome {
    pub snapshot: ExternalWeatherSnapshot,
    pub used_fallback: bool,
    pub error_detail: Option<String>,
}

fn parse_iso_hour(raw: Option<&str>, default_hour: u8) -> u8 {
    let Some(s) = raw else {
        return default_hour;
    };
    let Some((_, tail)) = s.split_once('T') else {
        return default_hour;
    };
    tail.get(0..2)
        .and_then(|h| h.parse::<u8>().ok())
        .filter(|&h| h <= 23)
        .unwrap_or(default_hour)
}

/// Fetch current weather and sunrise/sunset from Open-Meteo (or test loopback endpoint)
/// outside any database transaction. Falls back cleanly to deterministic seasonal weather on error.
#[allow(clippy::too_many_arguments)]
pub fn fetch_open_meteo_weather(
    cfg: &ExternalAnchorConfig,
    anchor_label: &str,
    latitude: f64,
    longitude: f64,
    tz_offset_ms: i64,
    now_ms: i64,
    seed: &str,
) -> WeatherFetchOutcome {
    fetch_open_meteo_weather_with_proxy(
        cfg,
        &NetworkProxyConfigDto::default(),
        anchor_label,
        latitude,
        longitude,
        tz_offset_ms,
        now_ms,
        seed,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn fetch_open_meteo_weather_with_proxy(
    cfg: &ExternalAnchorConfig,
    network: &NetworkProxyConfigDto,
    anchor_label: &str,
    latitude: f64,
    longitude: f64,
    tz_offset_ms: i64,
    now_ms: i64,
    seed: &str,
) -> WeatherFetchOutcome {
    match fetch_open_meteo_inner(cfg, network, anchor_label, latitude, longitude, now_ms) {
        Ok(snapshot) => WeatherFetchOutcome {
            snapshot,
            used_fallback: false,
            error_detail: None,
        },
        Err(err) => WeatherFetchOutcome {
            snapshot: deterministic_fallback_weather(
                now_ms,
                tz_offset_ms,
                anchor_label,
                latitude,
                seed,
            ),
            used_fallback: true,
            error_detail: Some(err),
        },
    }
}

fn fetch_open_meteo_inner(
    cfg: &ExternalAnchorConfig,
    network: &NetworkProxyConfigDto,
    anchor_label: &str,
    latitude: f64,
    longitude: f64,
    now_ms: i64,
) -> Result<ExternalWeatherSnapshot, String> {
    let mut url = validate_endpoint_with_policy(
        "weather",
        cfg.weather_endpoint.trim(),
        cfg.allow_private_endpoint,
    )
    .map_err(|e| format!("weather endpoint rejected: {e}"))?;

    url.query_pairs_mut()
        .append_pair("latitude", &format!("{latitude:.4}"))
        .append_pair("longitude", &format!("{longitude:.4}"))
        .append_pair("current", "temperature_2m,weather_code")
        .append_pair("daily", "sunrise,sunset")
        .append_pair("timezone", "auto")
        .append_pair("forecast_days", "1");

    let proxy = resolve_effective_proxy(network, ProxyMode::Inherit, "", url.as_str())
        .map_err(|e| format!("weather proxy resolution failed: {e}"))?;
    let client = build_blocking_client(&HttpClientSpec::with_proxy(
        Duration::from_millis(cfg.weather_timeout_ms),
        proxy,
    ))
    .map_err(|e| format!("weather http client build failed: {e}"))?;

    let resp = client
        .get(url)
        .header("Accept", "application/json")
        .send()
        .map_err(|e| format!("weather http request failed: {e}"))?;
    if !resp.status().is_success() {
        return Err(format!("weather http status {}", resp.status()));
    }

    let mut buf = Vec::new();
    let mut limited = resp.take((MAX_WEATHER_RESPONSE_BYTES as u64) + 1);
    limited
        .read_to_end(&mut buf)
        .map_err(|e| format!("weather response read failed: {e}"))?;
    if buf.len() > MAX_WEATHER_RESPONSE_BYTES {
        return Err("weather response exceeded 64 KiB limit".into());
    }

    let json: Value =
        serde_json::from_slice(&buf).map_err(|e| format!("weather json parse failed: {e}"))?;
    let current = json
        .get("current")
        .ok_or_else(|| "missing current weather block".to_owned())?;
    let temp_c = current
        .get("temperature_2m")
        .and_then(Value::as_f64)
        .filter(|v| v.is_finite() && (-80.0..=70.0).contains(v))
        .ok_or_else(|| "invalid temperature_2m".to_owned())?;
    let weather_code = current
        .get("weather_code")
        .and_then(Value::as_u64)
        .filter(|&c| c <= 999)
        .ok_or_else(|| "invalid weather_code".to_owned())? as u16;

    let sunrise_raw = json
        .get("daily")
        .and_then(|d| d.get("sunrise"))
        .and_then(Value::as_array)
        .and_then(|a| a.first())
        .and_then(Value::as_str);
    let sunset_raw = json
        .get("daily")
        .and_then(|d| d.get("sunset"))
        .and_then(Value::as_array)
        .and_then(|a| a.first())
        .and_then(Value::as_str);

    let (cond_label, is_rain_or_snow) = wmo_weather_info(weather_code);
    let temp_c_tenths = (temp_c * 10.0).round() as i16;
    Ok(ExternalWeatherSnapshot {
        anchor_label: anchor_label.trim().to_owned(),
        source: "open_meteo".into(),
        weather_code,
        condition_label: cond_label.into(),
        is_rain_or_snow,
        temp_c_tenths,
        sunrise_hour: parse_iso_hour(sunrise_raw, 6),
        sunset_hour: parse_iso_hour(sunset_raw, 18),
        fetched_at_ms: now_ms,
        valid_until_ms: now_ms.saturating_add(cfg.weather_refresh_ms),
    })
}
