//! Embedded lightweight Admin WebUI server (`silian-admin`).
//! Decoupled from SQLite/model details via `silian_protocol::AdminPort`.
//! Enforces loopback-only binding, constant-time Admin Token authentication,
//! HttpOnly SameSite=Strict session cookies, and same-origin CSRF checks on mutations.
use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, Path, Query, Request, State},
    handler::Handler,
    http::{HeaderMap, HeaderValue, Method, StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{delete, get, patch, post, put},
};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
pub use silian_protocol::constant_time_eq;
use silian_protocol::*;
use std::{
    collections::HashMap,
    fmt::Write as _,
    net::SocketAddr,
    sync::{Arc, Mutex},
    time::{SystemTime, UNIX_EPOCH},
};
use tokio::{net::TcpListener, sync::oneshot};
use uuid::Uuid;

const SESSION_COOKIE: &str = "silian_admin_sid";
const SESSION_TTL_SECS: u64 = 30 * 24 * 60 * 60;
const SESSION_TTL_MS: i64 = (SESSION_TTL_SECS as i64) * 1000;
const SESSION_RENEW_INTERVAL_MS: i64 = 24 * 60 * 60 * 1000;
const MAX_ADMIN_SESSIONS: usize = 128;
const MAX_ADMIN_BODY_BYTES: usize = 4 * 1024 * 1024;
const MAX_VISUAL_UPLOAD_BODY_BYTES: usize = 16 * 1024 * 1024;

#[derive(Clone)]
pub struct AdminServerConfig {
    pub listen: SocketAddr,
    pub token: String,
}

struct PortReleaseSignal(Option<oneshot::Sender<()>>);

impl Drop for PortReleaseSignal {
    fn drop(&mut self) {
        if let Some(tx) = self.0.take() {
            let _ = tx.send(());
        }
    }
}

/// Wrapper around `Arc<dyn AdminPort>` whose field drop order guarantees the underlying
/// `Arc<dyn AdminPort>` is dropped BEFORE the release signal fires.
///
/// `axum::serve(...).with_graceful_shutdown(...)` drops its internal `close_rx` watch
/// receiver before dropping the per-connection `conn` future (which owns a cloned `Router`
/// -> `AppState` -> `AdminPort`). Tracking every `AdminPort` clone inside `silian-admin`
/// ensures `AdminServerHandle::shutdown()` never returns while the server still holds a
/// strong reference to `AdminPort`.
#[derive(Clone)]
struct TrackedPort {
    port: Arc<dyn AdminPort>,
    // Rust drops struct fields in declaration order (RFC 1857): `_released` MUST stay
    // after `port` so `self.port` is fully dropped before `PortReleaseSignal::drop` runs.
    _released: Option<Arc<PortReleaseSignal>>,
}

impl std::ops::Deref for TrackedPort {
    type Target = dyn AdminPort;

    fn deref(&self) -> &Self::Target {
        &*self.port
    }
}

#[derive(Clone)]
struct AppState {
    port: TrackedPort,
    token: String,
    token_fingerprint: String,
    /// Fallback in-memory session store used only when `AdminPort` does not implement
    /// SQLite session persistence (e.g. lightweight unit test stubs returning `Error::Unavailable`).
    fallback_sessions: Arc<Mutex<HashMap<String, AdminSessionRecord>>>,
}

pub struct AdminServerHandle {
    pub local_addr: SocketAddr,
    shutdown_tx: Option<oneshot::Sender<()>>,
    join: Option<tokio::task::JoinHandle<()>>,
    port_released_rx: Option<oneshot::Receiver<()>>,
}

impl AdminServerHandle {
    pub async fn shutdown(mut self) {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(());
        }
        if let Some(j) = self.join.take() {
            let _ = j.await;
        }
        if let Some(rx) = self.port_released_rx.take() {
            let _ = rx.await;
        }
    }
}

fn sha256_prefixed_hex(prefix: &str, value: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(prefix.as_bytes());
    hasher.update(value.as_bytes());
    let digest = hasher.finalize();
    let mut out = String::with_capacity(digest.len() * 2);
    for b in digest {
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

fn hash_session_id(sid: &str) -> String {
    sha256_prefixed_hex("silian-admin-sid-v1:", sid)
}

fn fingerprint_admin_token(token: &str) -> String {
    sha256_prefixed_hex("silian-admin-token-v1:", token.trim())
}

fn now_epoch_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|d| i64::try_from(d.as_millis()).ok())
        .unwrap_or(0)
}

fn session_cookie_header(sid: &str) -> String {
    format!("{SESSION_COOKIE}={sid}; HttpOnly; SameSite=Strict; Path=/; Max-Age={SESSION_TTL_SECS}")
}

fn clear_session_cookie_header() -> String {
    format!("{SESSION_COOKIE}=; HttpOnly; SameSite=Strict; Path=/; Max-Age=0")
}

fn prune_fallback_sessions(
    map: &mut HashMap<String, AdminSessionRecord>,
    now_ms: i64,
    token_fingerprint: &str,
) {
    map.retain(|_, rec| {
        rec.expires_at_ms > now_ms
            && constant_time_eq(
                rec.token_fingerprint.as_bytes(),
                token_fingerprint.as_bytes(),
            )
    });
}

fn insert_fallback_session(
    map: &mut HashMap<String, AdminSessionRecord>,
    rec: AdminSessionRecord,
    now_ms: i64,
) {
    prune_fallback_sessions(map, now_ms, &rec.token_fingerprint);
    while map.len() >= MAX_ADMIN_SESSIONS {
        let Some(oldest_key) = map
            .iter()
            .min_by_key(|(_, r)| (r.last_seen_at_ms, r.created_at_ms))
            .map(|(k, _)| k.clone())
        else {
            break;
        };
        map.remove(&oldest_key);
    }
    map.insert(rec.sid_hash.clone(), rec);
}

fn verify_fallback_session(
    map: &mut HashMap<String, AdminSessionRecord>,
    sid_hash: &str,
    token_fingerprint: &str,
    now_ms: i64,
) -> Option<bool> {
    prune_fallback_sessions(map, now_ms, token_fingerprint);
    let rec = map.get_mut(sid_hash)?;
    if now_ms.saturating_sub(rec.last_seen_at_ms) >= SESSION_RENEW_INTERVAL_MS {
        rec.last_seen_at_ms = now_ms;
        rec.expires_at_ms = now_ms.saturating_add(SESSION_TTL_MS);
        return Some(true);
    }
    Some(false)
}

fn new_session_id() -> String {
    // 256-bit random session token composed from two v4 UUIDs.
    format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple())
}

fn extract_cookie<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    let raw = headers.get(header::COOKIE)?.to_str().ok()?;
    for part in raw.split(';') {
        let trimmed = part.trim();
        if let Some((k, v)) = trimmed.split_once('=')
            && k.trim() == name
        {
            return Some(v.trim());
        }
    }
    None
}

fn extract_bearer(headers: &HeaderMap) -> Option<&str> {
    let raw = headers.get(header::AUTHORIZATION)?.to_str().ok()?.trim();
    raw.strip_prefix("Bearer ").map(str::trim)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum AuthKind {
    Bearer,
    Cookie,
}

async fn verify_auth_async(
    state: &AppState,
    headers: &HeaderMap,
) -> Option<(AuthKind, Option<String>)> {
    if let Some(bearer) = extract_bearer(headers)
        && constant_time_eq(bearer.as_bytes(), state.token.as_bytes())
    {
        return Some((AuthKind::Bearer, None));
    }
    let sid = extract_cookie(headers, SESSION_COOKIE)?.trim().to_owned();
    if sid.is_empty() {
        return None;
    }
    let sid_hash = hash_session_id(&sid);
    let now_ms = now_epoch_ms();
    let port = state.port.clone();
    let fp = state.token_fingerprint.clone();
    let hash_for_port = sid_hash.clone();
    let port_res = tokio::task::spawn_blocking(move || {
        port.verify_and_touch_admin_session(
            &hash_for_port,
            &fp,
            now_ms,
            SESSION_RENEW_INTERVAL_MS,
            SESSION_TTL_MS,
        )
    })
    .await
    .ok()?;
    match port_res {
        Ok(Some(renewed)) => Some((AuthKind::Cookie, renewed.then_some(sid))),
        Ok(None) => None,
        Err(Error::Unavailable) => {
            let mut map = state.fallback_sessions.lock().ok()?;
            let renewed =
                verify_fallback_session(&mut map, &sid_hash, &state.token_fingerprint, now_ms)?;
            Some((AuthKind::Cookie, renewed.then_some(sid)))
        }
        Err(_) => None,
    }
}

fn same_origin_ok(headers: &HeaderMap) -> bool {
    let Some(host) = headers.get(header::HOST).and_then(|v| v.to_str().ok()) else {
        return false;
    };
    let expected_http = format!("http://{host}");
    let expected_https = format!("https://{host}");
    if let Some(origin) = headers.get(header::ORIGIN).and_then(|v| v.to_str().ok()) {
        return origin == expected_http || origin == expected_https;
    }
    if let Some(referer) = headers.get(header::REFERER).and_then(|v| v.to_str().ok()) {
        return referer.starts_with(&format!("{expected_http}/"))
            || referer == expected_http
            || referer.starts_with(&format!("{expected_https}/"))
            || referer == expected_https;
    }
    // Cookie-authenticated browser mutations without Origin or Referer are rejected conservatively.
    false
}

async fn admin_auth_middleware(
    State(state): State<AppState>,
    req: Request,
    next: Next,
) -> Response {
    let Some((kind, renewed_sid)) = verify_auth_async(&state, req.headers()).await else {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({"error": "unauthorized"})),
        )
            .into_response();
    };
    let is_mutation = matches!(
        *req.method(),
        Method::POST | Method::PUT | Method::PATCH | Method::DELETE
    );
    if is_mutation && kind == AuthKind::Cookie && !same_origin_ok(req.headers()) {
        return (
            StatusCode::FORBIDDEN,
            Json(json!({"error": "csrf_origin_mismatch"})),
        )
            .into_response();
    }
    let mut resp = next.run(req).await;
    if let Some(sid) = renewed_sid
        && let Ok(val) = HeaderValue::from_str(&session_cookie_header(&sid))
    {
        resp.headers_mut().append(header::SET_COOKIE, val);
    }
    resp
}

fn map_port_err(err: Error) -> Response {
    let status = match err {
        Error::Invalid => StatusCode::BAD_REQUEST,
        Error::Unauthorized => StatusCode::UNAUTHORIZED,
        Error::Missing => StatusCode::NOT_FOUND,
        Error::Conflict => StatusCode::CONFLICT,
        Error::Unavailable => StatusCode::SERVICE_UNAVAILABLE,
    };
    (status, Json(json!({"error": format!("{err:?}")}))).into_response()
}

fn ok_json(res: Result<Value, Error>) -> Response {
    match res {
        Ok(val) => (StatusCode::OK, Json(val)).into_response(),
        Err(e) => map_port_err(e),
    }
}

async fn run_blocking<F>(f: F) -> Response
where
    F: FnOnce() -> Result<Value, Error> + Send + 'static,
{
    match tokio::task::spawn_blocking(f).await {
        Ok(res) => ok_json(res),
        Err(_) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"error": "internal_join_error"})),
        )
            .into_response(),
    }
}

fn parse_json_body<T: serde::de::DeserializeOwned>(raw: Value) -> Option<T> {
    serde_json::from_value(raw).ok()
}

mod embedded_assets {
    include!(concat!(env!("OUT_DIR"), "/embedded_assets.rs"));
}

pub use embedded_assets::{EMBEDDED_ASSET_PATHS, INDEX_HTML};

async fn index_page() -> Response {
    (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, "text/html; charset=utf-8"),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
            (header::CACHE_CONTROL, "no-cache"),
        ],
        embedded_assets::INDEX_HTML,
    )
        .into_response()
}

fn serve_embedded_path(rel_path: &str) -> Response {
    let Some((content_type, body, is_immutable)) = embedded_assets::lookup_asset(rel_path) else {
        return (StatusCode::NOT_FOUND, Json(json!({"error": "not_found"}))).into_response();
    };
    let cache_control = if is_immutable {
        "public, max-age=31536000, immutable"
    } else {
        "no-cache"
    };
    (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, content_type),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
            (header::CACHE_CONTROL, cache_control),
        ],
        body,
    )
        .into_response()
}

async fn get_asset(Path(path): Path<String>) -> Response {
    let trimmed = path.trim_start_matches('/');
    serve_embedded_path(&format!("assets/{trimmed}"))
}

async fn get_favicon() -> Response {
    serve_embedded_path("favicon.svg")
}

async fn auth_status(State(state): State<AppState>, headers: HeaderMap) -> Response {
    let auth = verify_auth_async(&state, &headers).await;
    let authenticated = auth.is_some();
    let mut resp = (
        StatusCode::OK,
        Json(json!({ "authenticated": authenticated })),
    )
        .into_response();
    if let Some((_, Some(sid))) = auth
        && let Ok(val) = HeaderValue::from_str(&session_cookie_header(&sid))
    {
        resp.headers_mut().append(header::SET_COOKIE, val);
    }
    resp
}

#[derive(Deserialize)]
struct LoginReq {
    token: String,
}

async fn auth_login(State(state): State<AppState>, Json(req): Json<LoginReq>) -> Response {
    if !constant_time_eq(req.token.trim().as_bytes(), state.token.as_bytes()) {
        tracing::warn!(event = "admin_login_failed", "invalid admin login token");
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({ "error": "invalid_token" })),
        )
            .into_response();
    }
    let sid = new_session_id();
    let sid_hash = hash_session_id(&sid);
    let now_ms = now_epoch_ms();
    let rec = AdminSessionRecord {
        sid_hash,
        token_fingerprint: state.token_fingerprint.clone(),
        created_at_ms: now_ms,
        last_seen_at_ms: now_ms,
        expires_at_ms: now_ms.saturating_add(SESSION_TTL_MS),
    };
    let port = state.port.clone();
    let rec_for_port = rec.clone();
    let persist_res = tokio::task::spawn_blocking(move || {
        port.insert_admin_session(&rec_for_port, MAX_ADMIN_SESSIONS, now_ms)
    })
    .await;
    match persist_res {
        Ok(Ok(())) => {}
        Ok(Err(Error::Unavailable)) => {
            if let Ok(mut map) = state.fallback_sessions.lock() {
                insert_fallback_session(&mut map, rec, now_ms);
            }
        }
        Ok(Err(err)) => {
            tracing::warn!(event = "admin_login_persist_error", error = ?err, "failed to persist admin session");
            return map_port_err(err);
        }
        Err(_) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": "internal_join_error" })),
            )
                .into_response();
        }
    }
    tracing::info!(event = "admin_login_ok", "admin session issued");
    let cookie = session_cookie_header(&sid);
    let mut resp = (StatusCode::OK, Json(json!({ "authenticated": true }))).into_response();
    if let Ok(val) = HeaderValue::from_str(&cookie) {
        resp.headers_mut().insert(header::SET_COOKIE, val);
    }
    resp
}

async fn auth_logout(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if extract_cookie(&headers, SESSION_COOKIE).is_some() && !same_origin_ok(&headers) {
        return (
            StatusCode::FORBIDDEN,
            Json(json!({"error": "csrf_origin_mismatch"})),
        )
            .into_response();
    }
    if let Some(sid) = extract_cookie(&headers, SESSION_COOKIE) {
        let sid_hash = hash_session_id(sid.trim());
        if let Ok(mut map) = state.fallback_sessions.lock() {
            map.remove(&sid_hash);
        }
        let port = state.port.clone();
        let _ = tokio::task::spawn_blocking(move || port.delete_admin_session(&sid_hash)).await;
    }
    let cookie = clear_session_cookie_header();
    let mut resp = (StatusCode::OK, Json(json!({ "authenticated": false }))).into_response();
    if let Ok(val) = HeaderValue::from_str(&cookie) {
        resp.headers_mut().insert(header::SET_COOKIE, val);
    }
    resp
}

// ---------- 0. Unauthenticated Read-Only Health Probe ----------

async fn get_healthz(State(state): State<AppState>) -> Response {
    let port = state.port.clone();
    match tokio::task::spawn_blocking(move || port.healthz()).await {
        Ok(val) => (StatusCode::OK, Json(val)).into_response(),
        Err(_) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"ok": false, "error": "healthz_worker_failed"})),
        )
            .into_response(),
    }
}

// ---------- 1. Overview & Logs ----------

async fn get_overview(State(state): State<AppState>) -> Response {
    let port = state.port.clone();
    run_blocking(move || port.overview()).await
}

async fn get_logs(State(state): State<AppState>, Query(q): Query<AdminLogQuery>) -> Response {
    let port = state.port.clone();
    run_blocking(move || port.logs(&q)).await
}

async fn get_audits(State(state): State<AppState>, Query(q): Query<AdminAuditQuery>) -> Response {
    let port = state.port.clone();
    run_blocking(move || port.audits(&q)).await
}

#[derive(Deserialize, Default)]
struct LimitQuery {
    limit: Option<usize>,
}

async fn get_anomalies(State(state): State<AppState>, Query(q): Query<LimitQuery>) -> Response {
    let port = state.port.clone();
    let lim = q.limit.unwrap_or(100);
    run_blocking(move || port.anomalies(lim)).await
}

#[derive(Deserialize, Default)]
struct DeliveriesQuery {
    state: Option<String>,
    limit: Option<usize>,
}

async fn get_deliveries(
    State(state): State<AppState>,
    Query(q): Query<DeliveriesQuery>,
) -> Response {
    let port = state.port.clone();
    let lim = q.limit.unwrap_or(100);
    run_blocking(move || port.deliveries(q.state.as_deref().filter(|s| !s.is_empty()), lim)).await
}

async fn get_segmented_reply(State(state): State<AppState>) -> Response {
    let port = state.port.clone();
    run_blocking(move || port.get_segmented_reply_config()).await
}

async fn put_segmented_reply(
    State(state): State<AppState>,
    Json(body): Json<SegmentedReplyConfig>,
) -> Response {
    let port = state.port.clone();
    run_blocking(move || port.update_segmented_reply_config(&body)).await
}

async fn post_segmented_reply_preview(
    State(state): State<AppState>,
    Json(body): Json<SegmentedReplyPreviewReq>,
) -> Response {
    let port = state.port.clone();
    run_blocking(move || port.preview_segmented_reply(&body)).await
}

// ---------- 2. Access & Safety ----------

async fn get_access(State(state): State<AppState>) -> Response {
    let port = state.port.clone();
    run_blocking(move || port.access_snapshot()).await
}

async fn patch_access_policy(
    State(state): State<AppState>,
    Json(body): Json<AccessPolicyPatch>,
) -> Response {
    let port = state.port.clone();
    run_blocking(move || port.patch_access_policy(&body)).await
}

#[derive(Deserialize)]
struct OwnerAddReq {
    user_id: String,
}

async fn post_owner(State(state): State<AppState>, Json(body): Json<OwnerAddReq>) -> Response {
    let port = state.port.clone();
    run_blocking(move || port.add_owner(&body.user_id)).await
}

async fn delete_owner(State(state): State<AppState>, Path(uid): Path<String>) -> Response {
    let port = state.port.clone();
    run_blocking(move || port.remove_owner(&uid)).await
}

async fn post_private_allow(
    State(state): State<AppState>,
    Json(body): Json<PrivateAllowUpsert>,
) -> Response {
    let port = state.port.clone();
    run_blocking(move || port.upsert_private_allow(&body)).await
}

async fn delete_private_allow(
    State(state): State<AppState>,
    Path((uid, feature)): Path<(String, String)>,
) -> Response {
    let port = state.port.clone();
    run_blocking(move || port.remove_private_allow(&uid, &feature)).await
}

async fn post_group_allow(
    State(state): State<AppState>,
    Json(body): Json<GroupAllowUpsert>,
) -> Response {
    let port = state.port.clone();
    run_blocking(move || port.upsert_group_allow(&body)).await
}

async fn patch_group_allow(
    State(state): State<AppState>,
    Path(gid): Path<String>,
    Json(body): Json<GroupAllowPatch>,
) -> Response {
    let port = state.port.clone();
    run_blocking(move || port.patch_group_allow(&gid, &body)).await
}

async fn delete_group_allow(State(state): State<AppState>, Path(gid): Path<String>) -> Response {
    let port = state.port.clone();
    run_blocking(move || port.remove_group_allow(&gid)).await
}

async fn post_group_refresh(State(state): State<AppState>, Path(gid): Path<String>) -> Response {
    let port = state.port.clone();
    run_blocking(move || port.refresh_group_members(&gid)).await
}

async fn post_request_approve(
    State(state): State<AppState>,
    Path((kind, peer_id)): Path<(String, String)>,
) -> Response {
    let port = state.port.clone();
    run_blocking(move || port.approve_access_request(&kind, &peer_id)).await
}

async fn post_request_ignore(
    State(state): State<AppState>,
    Path((kind, peer_id)): Path<(String, String)>,
) -> Response {
    let port = state.port.clone();
    run_blocking(move || port.ignore_access_request(&kind, &peer_id)).await
}

async fn get_safety_actors(State(state): State<AppState>) -> Response {
    let port = state.port.clone();
    run_blocking(move || port.safety_actors()).await
}

async fn post_safety_block(
    State(state): State<AppState>,
    Json(body): Json<ActorSafetyBlockReq>,
) -> Response {
    let port = state.port.clone();
    run_blocking(move || port.block_safety_actor(&body)).await
}

async fn post_safety_clear(
    State(state): State<AppState>,
    Path(actor_id): Path<String>,
) -> Response {
    let port = state.port.clone();
    run_blocking(move || port.clear_safety_actor(&actor_id)).await
}

// ---------- 3. Persona & Worldbook ----------

async fn get_persona(State(state): State<AppState>) -> Response {
    let port = state.port.clone();
    run_blocking(move || port.get_persona()).await
}

async fn put_persona(State(state): State<AppState>, Json(body): Json<Value>) -> Response {
    let port = state.port.clone();
    run_blocking(move || port.update_persona(&body)).await
}

async fn post_persona_preview(State(state): State<AppState>, Json(body): Json<Value>) -> Response {
    let port = state.port.clone();
    run_blocking(move || port.preview_persona(&body)).await
}

async fn get_worldbook(State(state): State<AppState>) -> Response {
    let port = state.port.clone();
    run_blocking(move || port.list_worldbook()).await
}

async fn post_worldbook(State(state): State<AppState>, Json(body): Json<Value>) -> Response {
    let port = state.port.clone();
    run_blocking(move || port.upsert_worldbook(&body)).await
}

async fn patch_worldbook(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Response {
    let port = state.port.clone();
    run_blocking(move || port.patch_worldbook(&id, &body)).await
}

// ---------- 4. Memory ----------

async fn get_memory_sources(
    State(state): State<AppState>,
    Query(q): Query<AdminMemoryQuery>,
) -> Response {
    let port = state.port.clone();
    run_blocking(move || port.memory_sources(&q)).await
}

#[derive(Deserialize, Default)]
struct RoomLimitQuery {
    room: Option<String>,
    limit: Option<usize>,
}

async fn get_memory_summaries(
    State(state): State<AppState>,
    Query(q): Query<RoomLimitQuery>,
) -> Response {
    let port = state.port.clone();
    let lim = q.limit.unwrap_or(50);
    run_blocking(move || port.memory_summaries(q.room.as_deref(), lim)).await
}

#[derive(Deserialize, Default)]
struct SearchLimitQuery {
    q: Option<String>,
    limit: Option<usize>,
}

async fn get_memory_relations(
    State(state): State<AppState>,
    Query(q): Query<SearchLimitQuery>,
) -> Response {
    let port = state.port.clone();
    let lim = q.limit.unwrap_or(100);
    run_blocking(move || port.memory_relations(q.q.as_deref(), lim)).await
}

async fn get_memory_stats(State(state): State<AppState>) -> Response {
    let port = state.port.clone();
    run_blocking(move || port.memory_stats()).await
}

async fn post_memory_reindex(State(state): State<AppState>) -> Response {
    let port = state.port.clone();
    run_blocking(move || port.memory_reindex()).await
}

async fn post_memory_forget(
    State(state): State<AppState>,
    Json(body): Json<AdminMemoryForgetReq>,
) -> Response {
    let port = state.port.clone();
    run_blocking(move || port.memory_forget(&body)).await
}

async fn post_memory_correct(
    State(state): State<AppState>,
    Json(body): Json<AdminMemoryCorrectReq>,
) -> Response {
    let port = state.port.clone();
    run_blocking(move || port.memory_correct(&body)).await
}

async fn post_memory_archive(
    State(state): State<AppState>,
    Json(body): Json<AdminMemoryTargetReq>,
) -> Response {
    let port = state.port.clone();
    run_blocking(move || port.memory_archive(&body)).await
}

async fn post_memory_restore(
    State(state): State<AppState>,
    Json(body): Json<AdminMemoryTargetReq>,
) -> Response {
    let port = state.port.clone();
    run_blocking(move || port.memory_restore(&body)).await
}

async fn post_memory_pin(
    State(state): State<AppState>,
    Json(body): Json<AdminMemoryPinReq>,
) -> Response {
    let port = state.port.clone();
    run_blocking(move || port.memory_pin(&body)).await
}

async fn get_memory_index_status(State(state): State<AppState>) -> Response {
    let port = state.port.clone();
    run_blocking(move || port.memory_index_status()).await
}

async fn post_memory_reindex_fts(State(state): State<AppState>) -> Response {
    let port = state.port.clone();
    run_blocking(move || port.memory_reindex_fts()).await
}

async fn get_memory_graph(
    State(state): State<AppState>,
    Query(q): Query<SearchLimitQuery>,
) -> Response {
    let port = state.port.clone();
    let lim = q.limit.unwrap_or(100);
    run_blocking(move || port.memory_graph(q.q.as_deref(), lim)).await
}

// ---------- 5. Social ----------

async fn get_social_states(State(state): State<AppState>) -> Response {
    let port = state.port.clone();
    run_blocking(move || port.social_states()).await
}

async fn get_social_bindings(State(state): State<AppState>) -> Response {
    let port = state.port.clone();
    run_blocking(move || port.social_bindings()).await
}

async fn put_social_binding(
    State(state): State<AppState>,
    Json(body): Json<SocialBindingUpsert>,
) -> Response {
    let port = state.port.clone();
    run_blocking(move || port.upsert_social_binding(&body)).await
}

async fn delete_social_binding(
    State(state): State<AppState>,
    Path(actor): Path<String>,
) -> Response {
    let port = state.port.clone();
    run_blocking(move || port.delete_social_binding(&actor)).await
}

async fn put_social_baseline(
    State(state): State<AppState>,
    Json(body): Json<SocialBaselineUpsert>,
) -> Response {
    let port = state.port.clone();
    run_blocking(move || port.upsert_social_baseline(&body)).await
}

#[derive(Deserialize, Default)]
struct ObsQuery {
    person_id: Option<String>,
    kind: Option<String>,
    retracted: Option<String>,
    limit: Option<usize>,
    offset: Option<usize>,
}

async fn get_social_observations(
    State(state): State<AppState>,
    Query(q): Query<ObsQuery>,
) -> Response {
    let port = state.port.clone();
    let retracted = match q
        .retracted
        .as_deref()
        .map(|s| s.trim().to_ascii_lowercase())
        .as_deref()
    {
        Some("active" | "false" | "0") => Some(false),
        Some("retracted" | "true" | "1") => Some(true),
        _ => None,
    };
    let filter = SocialObservationsFilter {
        person_id: q.person_id,
        kind: q.kind,
        retracted,
        limit: q.limit.unwrap_or(100),
        offset: q.offset.unwrap_or(0),
    };
    run_blocking(move || port.social_observations_filtered(&filter)).await
}

async fn post_retract_observation(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Response {
    let port = state.port.clone();
    run_blocking(move || port.retract_social_observation(&id)).await
}

async fn get_global_social_config(State(state): State<AppState>) -> Response {
    let port = state.port.clone();
    run_blocking(move || port.get_global_social_config()).await
}

async fn put_global_social_config(
    State(state): State<AppState>,
    Json(body): Json<GlobalSocialConfig>,
) -> Response {
    let port = state.port.clone();
    run_blocking(move || port.update_global_social_config(&body)).await
}

async fn get_social_disclosures(
    State(state): State<AppState>,
    Query(q): Query<AdminDisclosureQuery>,
) -> Response {
    let port = state.port.clone();
    run_blocking(move || port.social_disclosures(&q)).await
}

async fn put_social_disclosure(
    State(state): State<AppState>,
    Json(body): Json<MemoryDisclosureUpsert>,
) -> Response {
    let port = state.port.clone();
    run_blocking(move || port.upsert_memory_disclosure(&body)).await
}

// ---------- 6. World & Life ----------

async fn get_world_overview(State(state): State<AppState>) -> Response {
    let port = state.port.clone();
    run_blocking(move || port.world_overview()).await
}

async fn post_world_activity(
    State(state): State<AppState>,
    Json(body): Json<WorldActivityCreate>,
) -> Response {
    let port = state.port.clone();
    run_blocking(move || port.create_world_activity(&body)).await
}

async fn post_pause_activity(State(state): State<AppState>, Path(id): Path<String>) -> Response {
    let port = state.port.clone();
    run_blocking(move || port.pause_world_activity(&id)).await
}

async fn post_resume_activity(State(state): State<AppState>, Path(id): Path<String>) -> Response {
    let port = state.port.clone();
    run_blocking(move || port.resume_world_activity(&id)).await
}

async fn get_world_commitments(State(state): State<AppState>) -> Response {
    let port = state.port.clone();
    run_blocking(move || port.world_commitments()).await
}

async fn get_world_events(State(state): State<AppState>, Query(q): Query<LimitQuery>) -> Response {
    let port = state.port.clone();
    let lim = q.limit.unwrap_or(100);
    run_blocking(move || port.world_events(lim)).await
}

async fn put_world_proactive(
    State(state): State<AppState>,
    Json(body): Json<ProactiveConfigUpdate>,
) -> Response {
    let port = state.port.clone();
    run_blocking(move || port.update_proactive(&body)).await
}

async fn get_tools(State(state): State<AppState>) -> Response {
    let port = state.port.clone();
    run_blocking(move || port.tool_registry_summary()).await
}

async fn get_tools_config(State(state): State<AppState>) -> Response {
    let port = state.port.clone();
    run_blocking(move || port.get_tool_config()).await
}

async fn put_tools_config(State(state): State<AppState>, Json(body): Json<ToolConfig>) -> Response {
    let port = state.port.clone();
    run_blocking(move || port.update_tool_config(&body)).await
}

async fn get_tools_audits(
    State(state): State<AppState>,
    Query(q): Query<ToolAuditQuery>,
) -> Response {
    let port = state.port.clone();
    run_blocking(move || port.tool_audits(&q)).await
}

async fn get_vision(State(state): State<AppState>) -> Response {
    let port = state.port.clone();
    run_blocking(move || port.get_vision_overview()).await
}

async fn put_vision_config(
    State(state): State<AppState>,
    Json(body): Json<VisionConfig>,
) -> Response {
    let port = state.port.clone();
    run_blocking(move || port.update_vision_config(&body)).await
}

async fn get_vision_assets(
    State(state): State<AppState>,
    Query(q): Query<AdminVisionAssetsQuery>,
) -> Response {
    let port = state.port.clone();
    run_blocking(move || port.vision_assets(&q)).await
}

async fn delete_vision_asset(
    State(state): State<AppState>,
    Path(asset_id): Path<String>,
) -> Response {
    let port = state.port.clone();
    run_blocking(move || port.delete_vision_asset(&asset_id)).await
}

async fn get_vision_audits(
    State(state): State<AppState>,
    Query(q): Query<AdminVisionAuditsQuery>,
) -> Response {
    let port = state.port.clone();
    run_blocking(move || port.vision_audits(&q)).await
}

// ---------- 9. World Life Rhythm ----------

async fn get_world_life(State(state): State<AppState>) -> Response {
    let port = state.port.clone();
    run_blocking(move || port.get_world_life_overview()).await
}

async fn put_world_life_config(
    State(state): State<AppState>,
    Json(body): Json<WorldLifeConfig>,
) -> Response {
    let port = state.port.clone();
    run_blocking(move || port.update_world_life_config(&body)).await
}

async fn post_world_life_wake_pending(
    State(state): State<AppState>,
    Json(body): Json<AdminWorldLifeWakeReq>,
) -> Response {
    let port = state.port.clone();
    run_blocking(move || port.wake_world_life_pending(&body)).await
}

async fn post_world_life_external_lock(
    State(state): State<AppState>,
    Json(body): Json<ExternalActivityLockReq>,
) -> Response {
    let port = state.port.clone();
    run_blocking(move || port.acquire_external_activity_lock(&body)).await
}

async fn delete_world_life_external_lock(
    State(state): State<AppState>,
    Path(lock_id): Path<String>,
) -> Response {
    let port = state.port.clone();
    run_blocking(move || port.release_external_activity_lock(&lock_id)).await
}

async fn get_world_life_shared_events(
    State(state): State<AppState>,
    Query(q): Query<SharedWorldEventsQuery>,
) -> Response {
    let port = state.port.clone();
    run_blocking(move || port.list_shared_world_events(&q)).await
}

async fn post_world_life_shared_events_import(
    State(state): State<AppState>,
    Json(body): Json<SharedWorldEventsImportReq>,
) -> Response {
    let port = state.port.clone();
    run_blocking(move || port.import_shared_world_events(&body)).await
}

async fn post_world_life_step_daily(State(state): State<AppState>) -> Response {
    let port = state.port.clone();
    run_blocking(move || port.step_world_life_daily()).await
}

// ---------- 9b. Group Chat Keyword & Probability Light Gate ----------

async fn get_group_gate(State(state): State<AppState>) -> Response {
    let port = state.port.clone();
    run_blocking(move || port.get_group_gate_overview()).await
}

async fn put_group_gate_config(
    State(state): State<AppState>,
    Json(body): Json<GroupGateConfig>,
) -> Response {
    let port = state.port.clone();
    run_blocking(move || port.update_group_gate_config(&body)).await
}

async fn put_group_gate_override(
    State(state): State<AppState>,
    Path(group_id): Path<String>,
    Json(body): Json<GroupGateOverride>,
) -> Response {
    let port = state.port.clone();
    run_blocking(move || port.upsert_group_gate_override(&group_id, &body)).await
}

async fn delete_group_gate_override(
    State(state): State<AppState>,
    Path(group_id): Path<String>,
) -> Response {
    let port = state.port.clone();
    run_blocking(move || port.delete_group_gate_override(&group_id)).await
}

// ---------- 10. Proactive Companion ----------

async fn get_proactive_companion(State(state): State<AppState>) -> Response {
    let port = state.port.clone();
    run_blocking(move || port.get_proactive_companion_overview()).await
}

async fn put_proactive_companion_config(
    State(state): State<AppState>,
    Json(body): Json<ProactiveCompanionConfig>,
) -> Response {
    let port = state.port.clone();
    run_blocking(move || port.update_proactive_companion_config(&body)).await
}

async fn post_proactive_candidate(
    State(state): State<AppState>,
    Json(body): Json<ProactiveCandidateCreateReq>,
) -> Response {
    let port = state.port.clone();
    run_blocking(move || port.create_proactive_candidate(&body)).await
}

async fn post_proactive_companion_step(State(state): State<AppState>) -> Response {
    let port = state.port.clone();
    run_blocking(move || port.step_proactive_companion_now()).await
}

async fn delete_proactive_candidate(
    State(state): State<AppState>,
    Path(candidate_id): Path<String>,
) -> Response {
    let port = state.port.clone();
    run_blocking(move || port.cancel_proactive_candidate(&candidate_id)).await
}

// ---------- 11. Channel Group Admin & Social Feed ----------

async fn get_channel_admin(State(state): State<AppState>) -> Response {
    let port = state.port.clone();
    run_blocking(move || port.get_channel_admin_overview()).await
}

async fn put_channel_admin_config(
    State(state): State<AppState>,
    Json(body): Json<ChannelAdminConfig>,
) -> Response {
    let port = state.port.clone();
    run_blocking(move || port.update_channel_admin_config(&body)).await
}

async fn get_channel_admin_audits(
    State(state): State<AppState>,
    Query(query): Query<AdminChannelAdminAuditsQuery>,
) -> Response {
    let port = state.port.clone();
    run_blocking(move || port.channel_admin_audits(&query)).await
}

async fn get_social_feed(State(state): State<AppState>) -> Response {
    let port = state.port.clone();
    run_blocking(move || port.get_social_feed_overview()).await
}

async fn put_social_feed_config(
    State(state): State<AppState>,
    Json(body): Json<SocialFeedConfig>,
) -> Response {
    let port = state.port.clone();
    run_blocking(move || port.update_social_feed_config(&body)).await
}

async fn post_social_feed_preview(
    State(state): State<AppState>,
    Json(body): Json<AdminSocialFeedPreviewReq>,
) -> Response {
    let port = state.port.clone();
    run_blocking(move || port.preview_social_feed_post(&body)).await
}

async fn get_social_feed_audits(
    State(state): State<AppState>,
    Query(query): Query<AdminSocialFeedAuditsQuery>,
) -> Response {
    let port = state.port.clone();
    run_blocking(move || port.social_feed_audits(&query)).await
}

// ---------- 12. Hybrid Plugin Runtime & Sidecar Supervision (Tab 11) ----------

async fn get_plugins(State(state): State<AppState>) -> Response {
    let port = state.port.clone();
    run_blocking(move || port.list_plugins()).await
}

async fn put_plugin_config(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(raw): Json<Value>,
) -> Response {
    let Ok(body) = serde_json::from_value::<PluginHotConfigUpdate>(raw) else {
        return map_port_err(Error::Invalid);
    };
    let port = state.port.clone();
    run_blocking(move || port.update_plugin_config(&id, &body)).await
}

async fn post_plugin_start(State(state): State<AppState>, Path(id): Path<String>) -> Response {
    let port = state.port.clone();
    run_blocking(move || port.start_plugin(&id)).await
}

async fn post_plugin_stop(State(state): State<AppState>, Path(id): Path<String>) -> Response {
    let port = state.port.clone();
    run_blocking(move || port.stop_plugin(&id)).await
}

async fn post_plugin_restart(State(state): State<AppState>, Path(id): Path<String>) -> Response {
    let port = state.port.clone();
    run_blocking(move || port.restart_plugin(&id)).await
}

async fn get_plugin_audits(
    State(state): State<AppState>,
    Query(query): Query<AdminPluginAuditsQuery>,
) -> Response {
    let port = state.port.clone();
    run_blocking(move || port.plugin_audits(&query)).await
}

// ---------- 13. Provider Hub & Outbound Network Proxy ----------

async fn get_providers_overview(State(state): State<AppState>) -> Response {
    let port = state.port.clone();
    run_blocking(move || port.providers_overview()).await
}

async fn post_provider_source(State(state): State<AppState>, Json(raw): Json<Value>) -> Response {
    let Some(body) = parse_json_body::<ProviderSourceUpsertReq>(raw) else {
        return map_port_err(Error::Invalid);
    };
    let port = state.port.clone();
    run_blocking(move || port.create_provider_source(&body)).await
}

async fn put_provider_source(
    State(state): State<AppState>,
    Path(source_id): Path<String>,
    Json(raw): Json<Value>,
) -> Response {
    let Some(body) = parse_json_body::<ProviderSourceUpsertReq>(raw) else {
        return map_port_err(Error::Invalid);
    };
    let port = state.port.clone();
    run_blocking(move || port.update_provider_source(&source_id, &body)).await
}

async fn delete_provider_source(
    State(state): State<AppState>,
    Path(source_id): Path<String>,
) -> Response {
    let port = state.port.clone();
    run_blocking(move || port.delete_provider_source(&source_id)).await
}

async fn post_model_instance(State(state): State<AppState>, Json(raw): Json<Value>) -> Response {
    let Some(body) = parse_json_body::<ModelInstanceUpsertReq>(raw) else {
        return map_port_err(Error::Invalid);
    };
    let port = state.port.clone();
    run_blocking(move || port.create_model_instance(&body)).await
}

async fn put_model_instance(
    State(state): State<AppState>,
    Path(model_id): Path<String>,
    Json(raw): Json<Value>,
) -> Response {
    let Some(body) = parse_json_body::<ModelInstanceUpsertReq>(raw) else {
        return map_port_err(Error::Invalid);
    };
    let port = state.port.clone();
    run_blocking(move || port.update_model_instance(&model_id, &body)).await
}

async fn delete_model_instance(
    State(state): State<AppState>,
    Path(model_id): Path<String>,
) -> Response {
    let port = state.port.clone();
    run_blocking(move || port.delete_model_instance(&model_id)).await
}

async fn put_model_routing(State(state): State<AppState>, Json(raw): Json<Value>) -> Response {
    let Some(body) = parse_json_body::<RoutingUpdateReq>(raw) else {
        return map_port_err(Error::Invalid);
    };
    let port = state.port.clone();
    run_blocking(move || port.update_model_routing(&body)).await
}

async fn post_provider_test(State(state): State<AppState>, Json(raw): Json<Value>) -> Response {
    let Some(body) = parse_json_body::<ProviderTestReq>(raw) else {
        return map_port_err(Error::Invalid);
    };
    let port = state.port.clone();
    run_blocking(move || port.test_provider_connection(&body)).await
}

async fn get_network_proxy(State(state): State<AppState>) -> Response {
    let port = state.port.clone();
    run_blocking(move || port.get_network_proxy()).await
}

async fn put_network_proxy(State(state): State<AppState>, Json(raw): Json<Value>) -> Response {
    let Some(body) = parse_json_body::<NetworkProxyConfigDto>(raw) else {
        return map_port_err(Error::Invalid);
    };
    let port = state.port.clone();
    run_blocking(move || port.update_network_proxy(&body)).await
}

// ---------- 14. Milestone 2: Protection Gates, Persistent Mood, Living Self, Visual Assets ----------

async fn get_social_protection_gates(State(state): State<AppState>) -> Response {
    let port = state.port.clone();
    run_blocking(move || port.list_protection_gates()).await
}

async fn put_social_protection_gate(
    State(state): State<AppState>,
    Path(person_id): Path<String>,
    Json(raw): Json<Value>,
) -> Response {
    let Some(body) = parse_json_body::<ProtectionGateUpdateReq>(raw) else {
        return map_port_err(Error::Invalid);
    };
    let port = state.port.clone();
    run_blocking(move || port.update_protection_gate(&person_id, &body)).await
}

async fn get_persona_mood(State(state): State<AppState>) -> Response {
    let port = state.port.clone();
    run_blocking(move || port.get_persona_mood()).await
}

async fn get_living_self(State(state): State<AppState>) -> Response {
    let port = state.port.clone();
    run_blocking(move || port.get_living_self_overview()).await
}

async fn post_living_self_evolve(State(state): State<AppState>) -> Response {
    let port = state.port.clone();
    run_blocking(move || port.trigger_living_self_evolve()).await
}

async fn post_living_self_rollback(
    State(state): State<AppState>,
    Json(raw): Json<Value>,
) -> Response {
    let Some(body) = parse_json_body::<LivingSelfRollbackReq>(raw) else {
        return map_port_err(Error::Invalid);
    };
    let port = state.port.clone();
    run_blocking(move || port.rollback_living_self(body.target_version)).await
}

async fn put_living_self_pins(State(state): State<AppState>, Json(raw): Json<Value>) -> Response {
    let Some(body) = parse_json_body::<LivingSelfPinsReq>(raw) else {
        return map_port_err(Error::Invalid);
    };
    let port = state.port.clone();
    run_blocking(move || port.update_living_self_pins(&body)).await
}

async fn put_living_self_manual(State(state): State<AppState>, Json(raw): Json<Value>) -> Response {
    let Some(body) = parse_json_body::<LivingSelfManualUpdateReq>(raw) else {
        return map_port_err(Error::Invalid);
    };
    let port = state.port.clone();
    run_blocking(move || port.update_living_self_manual(&body)).await
}

async fn get_visual_assets(State(state): State<AppState>) -> Response {
    let port = state.port.clone();
    run_blocking(move || port.list_visual_assets()).await
}

async fn get_visual_asset_file(
    State(state): State<AppState>,
    Path(asset_id): Path<String>,
) -> Response {
    let port = state.port.clone();
    match tokio::task::spawn_blocking(move || port.get_visual_asset_file(&asset_id)).await {
        Ok(Ok(blob)) => {
            let content_type = HeaderValue::from_str(blob.mime_type.trim())
                .unwrap_or_else(|_| HeaderValue::from_static("application/octet-stream"));
            let mut resp = (StatusCode::OK, blob.bytes).into_response();
            let resp_headers = resp.headers_mut();
            resp_headers.insert(header::CONTENT_TYPE, content_type);
            resp_headers.insert(
                header::X_CONTENT_TYPE_OPTIONS,
                HeaderValue::from_static("nosniff"),
            );
            resp_headers.insert(
                header::CACHE_CONTROL,
                HeaderValue::from_static("private, no-store"),
            );
            resp
        }
        Ok(Err(e)) => map_port_err(e),
        Err(_) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"error": "internal_join_error"})),
        )
            .into_response(),
    }
}

async fn post_visual_asset(State(state): State<AppState>, Json(raw): Json<Value>) -> Response {
    let Some(body) = parse_json_body::<VisualAssetCreateReq>(raw) else {
        return map_port_err(Error::Invalid);
    };
    let port = state.port.clone();
    run_blocking(move || port.create_visual_asset(&body)).await
}

async fn put_visual_asset(
    State(state): State<AppState>,
    Path(asset_id): Path<String>,
    Json(raw): Json<Value>,
) -> Response {
    let Some(body) = parse_json_body::<VisualAssetUpdateReq>(raw) else {
        return map_port_err(Error::Invalid);
    };
    let port = state.port.clone();
    run_blocking(move || port.update_visual_asset(&asset_id, &body)).await
}

async fn delete_visual_asset(
    State(state): State<AppState>,
    Path(asset_id): Path<String>,
) -> Response {
    let port = state.port.clone();
    run_blocking(move || port.delete_visual_asset(&asset_id)).await
}

async fn get_runtime_settings(State(state): State<AppState>) -> Response {
    let port = state.port.clone();
    run_blocking(move || port.get_runtime_settings()).await
}

async fn put_runtime_memory_settings(
    State(state): State<AppState>,
    Json(raw): Json<Value>,
) -> Response {
    let Some(body) = parse_json_body::<MemoryInfraConfig>(raw) else {
        return map_port_err(Error::Invalid);
    };
    let port = state.port.clone();
    run_blocking(move || port.update_runtime_memory_config(&body)).await
}

async fn put_runtime_onebot_settings(
    State(state): State<AppState>,
    Json(raw): Json<Value>,
) -> Response {
    let Some(body) = parse_json_body::<OneBotBehaviorConfig>(raw) else {
        return map_port_err(Error::Invalid);
    };
    let port = state.port.clone();
    run_blocking(move || port.update_runtime_onebot_config(&body)).await
}

async fn put_runtime_logging_settings(
    State(state): State<AppState>,
    Json(raw): Json<Value>,
) -> Response {
    let Some(body) = parse_json_body::<LoggingRuntimeConfig>(raw) else {
        return map_port_err(Error::Invalid);
    };
    let port = state.port.clone();
    run_blocking(move || port.update_runtime_logging_config(&body)).await
}

async fn put_runtime_outbound_media_settings(
    State(state): State<AppState>,
    Json(raw): Json<Value>,
) -> Response {
    let Some(body) = parse_json_body::<OutboundMediaHotConfig>(raw) else {
        return map_port_err(Error::Invalid);
    };
    let port = state.port.clone();
    run_blocking(move || port.update_runtime_outbound_media_config(&body)).await
}

// ---------- 16. Generic Domain Knowledge Base & External Rules (v24) ----------

async fn get_kb_namespaces(State(state): State<AppState>) -> Response {
    let port = state.port.clone();
    run_blocking(move || port.list_kb_namespaces()).await
}

async fn get_kb_notes(
    State(state): State<AppState>,
    Query(query): Query<AdminKbNotesQuery>,
) -> Response {
    let port = state.port.clone();
    run_blocking(move || port.list_kb_notes(&query)).await
}

async fn post_kb_note(State(state): State<AppState>, Json(req): Json<KbUpsertReq>) -> Response {
    let port = state.port.clone();
    run_blocking(move || port.upsert_kb_note(&req)).await
}

async fn delete_kb_note(State(state): State<AppState>, Path(note_id): Path<String>) -> Response {
    let port = state.port.clone();
    run_blocking(move || port.delete_kb_note(&note_id)).await
}

async fn get_kb_note_revisions(
    State(state): State<AppState>,
    Path(note_id): Path<String>,
) -> Response {
    let port = state.port.clone();
    run_blocking(move || port.list_kb_note_revisions(&note_id)).await
}

async fn post_kb_note_rollback(
    State(state): State<AppState>,
    Path(note_id): Path<String>,
    Json(req): Json<AdminKbRollbackReq>,
) -> Response {
    let port = state.port.clone();
    run_blocking(move || port.rollback_kb_note(&note_id, req.version)).await
}

async fn post_kb_rules_reload(State(state): State<AppState>) -> Response {
    let port = state.port.clone();
    run_blocking(move || port.reload_kb_rules()).await
}

pub fn build_router(port: Arc<dyn AdminPort>, token: String) -> Router {
    build_router_with_release(
        TrackedPort {
            port,
            _released: None,
        },
        token,
    )
}

fn build_router_with_release(port: TrackedPort, token: String) -> Router {
    let token_fingerprint = fingerprint_admin_token(&token);
    let state = AppState {
        port,
        token,
        token_fingerprint,
        fallback_sessions: Arc::new(Mutex::new(HashMap::new())),
    };
    let protected = Router::new()
        // 1. Overview & Logs
        .route("/api/admin/overview", get(get_overview))
        .route("/api/admin/logs", get(get_logs))
        .route("/api/admin/audits", get(get_audits))
        .route("/api/admin/anomalies", get(get_anomalies))
        .route("/api/admin/deliveries", get(get_deliveries))
        .route(
            "/api/admin/delivery/segmented-reply",
            get(get_segmented_reply).put(put_segmented_reply),
        )
        .route(
            "/api/admin/delivery/segmented-reply/preview",
            post(post_segmented_reply_preview),
        )
        // 2. Access & Safety
        .route("/api/admin/access", get(get_access))
        .route("/api/admin/access/policy", patch(patch_access_policy))
        .route("/api/admin/access/owners", post(post_owner))
        .route("/api/admin/access/owners/{uid}", delete(delete_owner))
        .route("/api/admin/access/private", post(post_private_allow))
        .route(
            "/api/admin/access/private/{uid}/{feature}",
            delete(delete_private_allow),
        )
        .route("/api/admin/access/groups", post(post_group_allow))
        .route(
            "/api/admin/access/groups/{gid}",
            patch(patch_group_allow).delete(delete_group_allow),
        )
        .route(
            "/api/admin/access/groups/{gid}/refresh",
            post(post_group_refresh),
        )
        .route(
            "/api/admin/access/requests/{kind}/{peer_id}/approve",
            post(post_request_approve),
        )
        .route(
            "/api/admin/access/requests/{kind}/{peer_id}/ignore",
            post(post_request_ignore),
        )
        .route("/api/admin/safety/actors", get(get_safety_actors))
        .route("/api/admin/safety/actors/block", post(post_safety_block))
        .route(
            "/api/admin/safety/actors/{actor_id}/clear",
            post(post_safety_clear),
        )
        // 3. Persona & Worldbook
        .route("/api/admin/persona", get(get_persona).put(put_persona))
        .route("/api/admin/persona/preview", post(post_persona_preview))
        .route(
            "/api/admin/worldbook",
            get(get_worldbook).post(post_worldbook),
        )
        .route("/api/admin/worldbook/{id}", patch(patch_worldbook))
        // 4. Memory
        .route("/api/admin/memory/sources", get(get_memory_sources))
        .route("/api/admin/memory/summaries", get(get_memory_summaries))
        .route("/api/admin/memory/relations", get(get_memory_relations))
        .route("/api/admin/memory/stats", get(get_memory_stats))
        .route("/api/admin/memory/reindex", post(post_memory_reindex))
        .route("/api/admin/memory/forget", post(post_memory_forget))
        .route("/api/admin/memory/correct", post(post_memory_correct))
        .route("/api/admin/memory/archive", post(post_memory_archive))
        .route("/api/admin/memory/restore", post(post_memory_restore))
        .route("/api/admin/memory/pin", post(post_memory_pin))
        .route(
            "/api/admin/memory/index-status",
            get(get_memory_index_status),
        )
        .route(
            "/api/admin/memory/reindex-fts",
            post(post_memory_reindex_fts),
        )
        .route("/api/admin/memory/graph", get(get_memory_graph))
        // 5. Social
        .route("/api/admin/social/states", get(get_social_states))
        .route(
            "/api/admin/social/bindings",
            get(get_social_bindings).put(put_social_binding),
        )
        .route(
            "/api/admin/social/bindings/{actor}",
            delete(delete_social_binding),
        )
        .route("/api/admin/social/baselines", put(put_social_baseline))
        .route(
            "/api/admin/social/observations",
            get(get_social_observations),
        )
        .route(
            "/api/admin/social/observations/{id}/retract",
            post(post_retract_observation),
        )
        .route(
            "/api/admin/social/config",
            get(get_global_social_config).put(put_global_social_config),
        )
        .route(
            "/api/admin/social/disclosures",
            get(get_social_disclosures).put(put_social_disclosure),
        )
        // 6. World & Life
        .route("/api/admin/world/overview", get(get_world_overview))
        .route("/api/admin/world/activities", post(post_world_activity))
        .route(
            "/api/admin/world/activities/{id}/pause",
            post(post_pause_activity),
        )
        .route(
            "/api/admin/world/activities/{id}/resume",
            post(post_resume_activity),
        )
        .route("/api/admin/world/commitments", get(get_world_commitments))
        .route("/api/admin/world/events", get(get_world_events))
        .route("/api/admin/world/proactive", put(put_world_proactive))
        // 7. Tools & Web Search
        .route("/api/admin/tools", get(get_tools))
        .route(
            "/api/admin/tools/config",
            get(get_tools_config).put(put_tools_config),
        )
        .route("/api/admin/tools/audits", get(get_tools_audits))
        // 8. Vision & Media
        .route("/api/admin/vision", get(get_vision))
        .route("/api/admin/vision/config", put(put_vision_config))
        .route("/api/admin/vision/assets", get(get_vision_assets))
        .route(
            "/api/admin/vision/assets/{asset_id}",
            delete(delete_vision_asset),
        )
        .route("/api/admin/vision/audits", get(get_vision_audits))
        // 9. World Life Rhythm
        .route("/api/admin/world-life", get(get_world_life))
        .route("/api/admin/world-life/config", put(put_world_life_config))
        .route(
            "/api/admin/world-life/wake-pending",
            post(post_world_life_wake_pending),
        )
        .route(
            "/api/admin/world-life/external-lock",
            post(post_world_life_external_lock),
        )
        .route(
            "/api/admin/world-life/external-lock/{lock_id}",
            delete(delete_world_life_external_lock),
        )
        .route(
            "/api/admin/world-life/shared-events",
            get(get_world_life_shared_events),
        )
        .route(
            "/api/admin/world-life/shared-events/import",
            post(post_world_life_shared_events_import),
        )
        .route(
            "/api/admin/world-life/step-daily",
            post(post_world_life_step_daily),
        )
        // 9b. Group Chat Keyword & Probability Light Gate
        .route("/api/admin/group-gate", get(get_group_gate))
        .route("/api/admin/group-gate/config", put(put_group_gate_config))
        .route(
            "/api/admin/group-gate/groups/{group_id}",
            put(put_group_gate_override).delete(delete_group_gate_override),
        )
        // 10. Proactive Companion
        .route(
            "/api/admin/proactive-companion",
            get(get_proactive_companion),
        )
        .route(
            "/api/admin/proactive-companion/config",
            put(put_proactive_companion_config),
        )
        .route(
            "/api/admin/proactive-companion/candidates",
            post(post_proactive_candidate),
        )
        .route(
            "/api/admin/proactive-companion/step",
            post(post_proactive_companion_step),
        )
        .route(
            "/api/admin/proactive-companion/candidates/{candidate_id}",
            delete(delete_proactive_candidate),
        )
        // 11. Channel Group Admin & Social Feed
        .route("/api/admin/channel-admin", get(get_channel_admin))
        .route(
            "/api/admin/channel-admin/config",
            put(put_channel_admin_config),
        )
        .route(
            "/api/admin/channel-admin/audits",
            get(get_channel_admin_audits),
        )
        .route("/api/admin/social-feed", get(get_social_feed))
        .route("/api/admin/social-feed/config", put(put_social_feed_config))
        .route(
            "/api/admin/social-feed/preview",
            post(post_social_feed_preview),
        )
        .route("/api/admin/social-feed/audits", get(get_social_feed_audits))
        // 12. Hybrid Plugin Runtime & Sidecar Supervision (Tab 11)
        .route("/api/admin/plugins", get(get_plugins))
        .route("/api/admin/plugins/audits", get(get_plugin_audits))
        .route("/api/admin/plugins/{id}/config", put(put_plugin_config))
        .route("/api/admin/plugins/{id}/start", post(post_plugin_start))
        .route("/api/admin/plugins/{id}/stop", post(post_plugin_stop))
        .route("/api/admin/plugins/{id}/restart", post(post_plugin_restart))
        // 13. Provider Hub & Outbound Network Proxy
        .route("/api/admin/providers", get(get_providers_overview))
        .route("/api/admin/providers/overview", get(get_providers_overview))
        .route("/api/admin/providers/sources", post(post_provider_source))
        .route(
            "/api/admin/providers/sources/{source_id}",
            put(put_provider_source).delete(delete_provider_source),
        )
        .route("/api/admin/providers/models", post(post_model_instance))
        .route(
            "/api/admin/providers/models/{model_id}",
            put(put_model_instance).delete(delete_model_instance),
        )
        .route("/api/admin/providers/routing", put(put_model_routing))
        .route("/api/admin/providers/test", post(post_provider_test))
        .route(
            "/api/admin/network",
            get(get_network_proxy).put(put_network_proxy),
        )
        // 14. Milestone 2: Protection Gates, Persistent Mood, Living Self, Visual Assets
        .route(
            "/api/admin/social/protection-gates",
            get(get_social_protection_gates),
        )
        .route(
            "/api/admin/social/protection-gates/{person_id}",
            put(put_social_protection_gate),
        )
        .route("/api/admin/persona/mood", get(get_persona_mood))
        .route(
            "/api/admin/persona/living-self",
            get(get_living_self).put(put_living_self_manual),
        )
        .route(
            "/api/admin/persona/living-self/evolve",
            post(post_living_self_evolve),
        )
        .route(
            "/api/admin/persona/living-self/rollback",
            post(post_living_self_rollback),
        )
        .route(
            "/api/admin/persona/living-self/pins",
            put(put_living_self_pins),
        )
        .route(
            "/api/admin/visual-assets",
            get(get_visual_assets)
                .post(post_visual_asset.layer(DefaultBodyLimit::max(MAX_VISUAL_UPLOAD_BODY_BYTES))),
        )
        .route(
            "/api/admin/visual-assets/{asset_id}",
            put(put_visual_asset).delete(delete_visual_asset),
        )
        .route(
            "/api/admin/visual-assets/{asset_id}/file",
            get(get_visual_asset_file),
        )
        // 15. Milestone 3: Persisted Runtime Settings Hot Management (v21)
        .route("/api/admin/runtime-settings", get(get_runtime_settings))
        .route(
            "/api/admin/runtime-settings/memory",
            put(put_runtime_memory_settings),
        )
        .route(
            "/api/admin/runtime-settings/onebot",
            put(put_runtime_onebot_settings),
        )
        .route(
            "/api/admin/runtime-settings/logging",
            put(put_runtime_logging_settings),
        )
        .route(
            "/api/admin/runtime-settings/outbound-media",
            put(put_runtime_outbound_media_settings),
        )
        // 16. Generic Domain Knowledge Base & External Rules (v24)
        .route("/api/admin/kb/namespaces", get(get_kb_namespaces))
        .route("/api/admin/kb/notes", get(get_kb_notes).post(post_kb_note))
        .route("/api/admin/kb/notes/{note_id}", delete(delete_kb_note))
        .route(
            "/api/admin/kb/notes/{note_id}/revisions",
            get(get_kb_note_revisions),
        )
        .route(
            "/api/admin/kb/notes/{note_id}/rollback",
            post(post_kb_note_rollback),
        )
        .route("/api/admin/kb/rules/reload", post(post_kb_rules_reload))
        .layer(middleware::from_fn_with_state(
            state.clone(),
            admin_auth_middleware,
        ));

    Router::new()
        .route("/", get(index_page))
        .route("/favicon.svg", get(get_favicon))
        .route("/assets/{*path}", get(get_asset))
        .route("/healthz", get(get_healthz))
        .route("/api/admin/auth/status", get(auth_status))
        .route("/api/admin/auth/login", post(auth_login))
        .route("/api/admin/auth/logout", post(auth_logout))
        .merge(protected)
        .layer(DefaultBodyLimit::max(MAX_ADMIN_BODY_BYTES))
        .with_state(state)
}

/// Start the embedded Admin WebUI server. Strictly rejects non-loopback addresses and short tokens.
pub async fn start(
    cfg: AdminServerConfig,
    port: Arc<dyn AdminPort>,
) -> std::io::Result<AdminServerHandle> {
    start_with_options(cfg, false, port).await
}

/// Start the embedded Admin WebUI server with an explicit opt-in for container non-loopback bind
/// (e.g. `0.0.0.0:8174` inside an isolated Docker namespace whose host port mapping stays `127.0.0.1`).
pub async fn start_with_options(
    cfg: AdminServerConfig,
    allow_non_loopback: bool,
    port: Arc<dyn AdminPort>,
) -> std::io::Result<AdminServerHandle> {
    if !allow_non_loopback && !cfg.listen.ip().is_loopback() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "admin server only permits loopback listen addresses (127.0.0.1 / ::1)",
        ));
    }
    if cfg.token.trim().len() < 16 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "admin token must be at least 16 non-whitespace bytes",
        ));
    }
    let listener = TcpListener::bind(cfg.listen).await?;
    let local_addr = listener.local_addr()?;
    let (port_released_tx, port_released_rx) = oneshot::channel::<()>();
    let tracked_port = TrackedPort {
        port,
        _released: Some(Arc::new(PortReleaseSignal(Some(port_released_tx)))),
    };
    let prune_port = tracked_port.clone();
    let prune_fp = fingerprint_admin_token(&cfg.token);
    let _ = tokio::task::spawn_blocking(move || {
        let _ = prune_port.prune_admin_sessions(now_epoch_ms(), &prune_fp);
    })
    .await;
    let router = build_router_with_release(tracked_port, cfg.token);
    let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();
    let join = tokio::spawn(async move {
        let server = axum::serve(listener, router).with_graceful_shutdown(async {
            let _ = shutdown_rx.await;
        });
        let _ = server.await;
    });
    tracing::info!(addr = %local_addr, "embedded admin WebUI listening");
    Ok(AdminServerHandle {
        local_addr,
        shutdown_tx: Some(shutdown_tx),
        join: Some(join),
        port_released_rx: Some(port_released_rx),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn admin_session_ttl_prunes_expired_entries() {
        let now_ms = 1_800_000_000_000_i64;
        let fp = fingerprint_admin_token("token-a-0123456789abcdef");
        let other_fp = fingerprint_admin_token("token-b-0123456789abcdef");
        let mut sessions = HashMap::new();
        sessions.insert(
            "fresh".to_owned(),
            AdminSessionRecord {
                sid_hash: "fresh".to_owned(),
                token_fingerprint: fp.clone(),
                created_at_ms: now_ms,
                last_seen_at_ms: now_ms,
                expires_at_ms: now_ms + SESSION_TTL_MS,
            },
        );
        sessions.insert(
            "expired".to_owned(),
            AdminSessionRecord {
                sid_hash: "expired".to_owned(),
                token_fingerprint: fp.clone(),
                created_at_ms: now_ms - SESSION_TTL_MS - 1_000,
                last_seen_at_ms: now_ms - SESSION_TTL_MS - 1_000,
                expires_at_ms: now_ms - 1,
            },
        );
        sessions.insert(
            "wrong_token".to_owned(),
            AdminSessionRecord {
                sid_hash: "wrong_token".to_owned(),
                token_fingerprint: other_fp,
                created_at_ms: now_ms,
                last_seen_at_ms: now_ms,
                expires_at_ms: now_ms + SESSION_TTL_MS,
            },
        );
        prune_fallback_sessions(&mut sessions, now_ms, &fp);
        assert!(sessions.contains_key("fresh"));
        assert!(!sessions.contains_key("expired"));
        assert!(!sessions.contains_key("wrong_token"));
    }

    #[test]
    fn admin_ui_distinguishes_approved_requests_and_allows_reenabling_groups() {
        let access_vue = include_str!("../web/src/views/AccessView.vue");
        assert!(access_vue.contains("已放行") && access_vue.contains("已生效"));
        assert!(access_vue.contains("重新放行"));
        assert!(access_vue.contains("enableGroup") && access_vue.contains("重新启用"));
    }

    #[test]
    fn admin_webui_assets_have_zero_inline_handlers() {
        for rel in EMBEDDED_ASSET_PATHS {
            if let Some((ctype, bytes, _)) = embedded_assets::lookup_asset(rel)
                && (ctype.contains("html") || ctype.contains("javascript"))
            {
                let lower = String::from_utf8_lossy(bytes).to_ascii_lowercase();
                for pat in ["onclick=", "onchange=", "onsubmit="] {
                    assert!(
                        !lower.contains(pat),
                        "inline handler '{pat}' found in embedded asset {rel}"
                    );
                }
            }
        }
    }

    #[test]
    fn admin_webui_nav_has_14_unique_tabs_and_channels_settings() {
        let routes_ts = include_str!("../web/src/lib/routes.ts");
        let mut ids = Vec::new();
        let mut labels = Vec::new();
        let in_items = routes_ts
            .split("export const NAV_ITEMS")
            .nth(1)
            .and_then(|s| s.split("] as const;").next())
            .unwrap_or("");
        for line in in_items.lines() {
            let trimmed = line.trim();
            if let Some(rest) = trimmed.strip_prefix("id: '")
                && let Some(id) = rest.strip_suffix("',")
            {
                ids.push(id.to_owned());
            }
            if let Some(rest) = trimmed.strip_prefix("label: '")
                && let Some(label) = rest.strip_suffix("',")
            {
                labels.push(label.to_owned());
            }
        }
        assert_eq!(ids.len(), 14, "expected 14 nav ids, got: {ids:?}");
        assert_eq!(labels.len(), 14, "expected 14 nav labels, got: {labels:?}");
        let unique_ids: std::collections::BTreeSet<&String> = ids.iter().collect();
        let unique_labels: std::collections::BTreeSet<&String> = labels.iter().collect();
        assert_eq!(unique_ids.len(), 14, "duplicate nav ids found: {ids:?}");
        assert_eq!(
            unique_labels.len(),
            14,
            "duplicate nav labels found: {labels:?}"
        );
        assert_eq!(
            labels.iter().filter(|l| l.contains("世界与生活")).count(),
            1,
            "expected exactly one 世界与生活 nav item"
        );
        assert!(ids.iter().any(|id| id == "knowledge"));
        assert!(ids.iter().any(|id| id == "channels"));
        assert!(ids.iter().any(|id| id == "settings"));
        assert!(!ids.iter().any(|id| id == "world"));
    }

    struct StubAdminPort;

    impl AdminPort for StubAdminPort {
        fn healthz(&self) -> Value {
            json!({
                "ok": true,
                "schema_version": CURRENT_SCHEMA_VERSION,
                "providers_configured": false,
                "ready_for_chat": false,
                "degraded": true,
                "master_key_status": "ok",
                "degraded_reasons": ["core_roles_unconfigured"]
            })
        }
        fn overview(&self) -> Result<Value, Error> {
            Ok(json!({"ok": true}))
        }
        fn logs(&self, _: &AdminLogQuery) -> Result<Value, Error> {
            Ok(json!({"logs": []}))
        }
        fn audits(&self, _: &AdminAuditQuery) -> Result<Value, Error> {
            Ok(json!({"audits": []}))
        }
        fn anomalies(&self, _: usize) -> Result<Value, Error> {
            Ok(json!({"anomalies": []}))
        }
        fn deliveries(&self, _: Option<&str>, _: usize) -> Result<Value, Error> {
            Ok(json!({"deliveries": []}))
        }
        fn access_snapshot(&self) -> Result<Value, Error> {
            Ok(json!({}))
        }
        fn patch_access_policy(&self, _: &AccessPolicyPatch) -> Result<Value, Error> {
            Ok(json!({}))
        }
        fn add_owner(&self, _: &str) -> Result<Value, Error> {
            Ok(json!({}))
        }
        fn remove_owner(&self, _: &str) -> Result<Value, Error> {
            Ok(json!({}))
        }
        fn upsert_private_allow(&self, _: &PrivateAllowUpsert) -> Result<Value, Error> {
            Ok(json!({}))
        }
        fn remove_private_allow(&self, _: &str, _: &str) -> Result<Value, Error> {
            Ok(json!({}))
        }
        fn upsert_group_allow(&self, _: &GroupAllowUpsert) -> Result<Value, Error> {
            Ok(json!({}))
        }
        fn patch_group_allow(&self, _: &str, _: &GroupAllowPatch) -> Result<Value, Error> {
            Ok(json!({}))
        }
        fn remove_group_allow(&self, _: &str) -> Result<Value, Error> {
            Ok(json!({}))
        }
        fn refresh_group_members(&self, _: &str) -> Result<Value, Error> {
            Ok(json!({}))
        }
        fn approve_access_request(&self, _: &str, _: &str) -> Result<Value, Error> {
            Ok(json!({}))
        }
        fn ignore_access_request(&self, _: &str, _: &str) -> Result<Value, Error> {
            Ok(json!({}))
        }
        fn safety_actors(&self) -> Result<Value, Error> {
            Ok(json!({}))
        }
        fn block_safety_actor(&self, _: &ActorSafetyBlockReq) -> Result<Value, Error> {
            Ok(json!({}))
        }
        fn clear_safety_actor(&self, _: &str) -> Result<Value, Error> {
            Ok(json!({}))
        }
        fn get_persona(&self) -> Result<Value, Error> {
            Ok(json!({}))
        }
        fn update_persona(&self, _: &Value) -> Result<Value, Error> {
            Ok(json!({}))
        }
        fn preview_persona(&self, _: &Value) -> Result<Value, Error> {
            Ok(json!({}))
        }
        fn list_worldbook(&self) -> Result<Value, Error> {
            Ok(json!({}))
        }
        fn upsert_worldbook(&self, _: &Value) -> Result<Value, Error> {
            Ok(json!({}))
        }
        fn patch_worldbook(&self, _: &str, _: &Value) -> Result<Value, Error> {
            Ok(json!({}))
        }
        fn memory_sources(&self, _: &AdminMemoryQuery) -> Result<Value, Error> {
            Ok(json!({}))
        }
        fn memory_summaries(&self, _: Option<&str>, _: usize) -> Result<Value, Error> {
            Ok(json!({}))
        }
        fn memory_relations(&self, _: Option<&str>, _: usize) -> Result<Value, Error> {
            Ok(json!({}))
        }
        fn memory_stats(&self) -> Result<Value, Error> {
            Ok(json!({}))
        }
        fn memory_reindex(&self) -> Result<Value, Error> {
            Ok(json!({}))
        }
        fn memory_forget(&self, _: &AdminMemoryForgetReq) -> Result<Value, Error> {
            Ok(json!({}))
        }
        fn memory_correct(&self, _: &AdminMemoryCorrectReq) -> Result<Value, Error> {
            Ok(json!({}))
        }
        fn social_states(&self) -> Result<Value, Error> {
            Ok(json!({}))
        }
        fn social_bindings(&self) -> Result<Value, Error> {
            Ok(json!({}))
        }
        fn upsert_social_binding(&self, _: &SocialBindingUpsert) -> Result<Value, Error> {
            Ok(json!({}))
        }
        fn delete_social_binding(&self, _: &str) -> Result<Value, Error> {
            Ok(json!({}))
        }
        fn upsert_social_baseline(&self, _: &SocialBaselineUpsert) -> Result<Value, Error> {
            Ok(json!({}))
        }
        fn social_observations(&self, _: Option<&str>, _: usize) -> Result<Value, Error> {
            Ok(json!({}))
        }
        fn retract_social_observation(&self, _: &str) -> Result<Value, Error> {
            Ok(json!({}))
        }
        fn world_overview(&self) -> Result<Value, Error> {
            Ok(json!({}))
        }
        fn create_world_activity(&self, _: &WorldActivityCreate) -> Result<Value, Error> {
            Ok(json!({}))
        }
        fn pause_world_activity(&self, _: &str) -> Result<Value, Error> {
            Ok(json!({}))
        }
        fn resume_world_activity(&self, _: &str) -> Result<Value, Error> {
            Ok(json!({}))
        }
        fn world_commitments(&self) -> Result<Value, Error> {
            Ok(json!({}))
        }
        fn world_events(&self, _: usize) -> Result<Value, Error> {
            Ok(json!({}))
        }
        fn update_proactive(&self, _: &ProactiveConfigUpdate) -> Result<Value, Error> {
            Ok(json!({}))
        }
        fn providers_overview(&self) -> Result<Value, Error> {
            Ok(json!({
                "health": self.healthz(),
                "sources": [],
                "models": [],
                "routing": [],
                "limits": {
                    "turn_timeout_ms": 60000,
                    "max_calls_per_turn": 12,
                    "max_calls_per_run": 0
                },
                "calls_used": 0,
                "network": {
                    "default_proxy_mode": "direct",
                    "default_proxy_url": "",
                    "no_proxy": "127.0.0.1,localhost,::1,host.docker.internal",
                    "sidecar_forward_env": true
                }
            }))
        }
        fn create_provider_source(&self, req: &ProviderSourceUpsertReq) -> Result<Value, Error> {
            Ok(json!({ "source_id": req.source_id, "ok": true }))
        }
        fn update_provider_source(
            &self,
            source_id: &str,
            _: &ProviderSourceUpsertReq,
        ) -> Result<Value, Error> {
            Ok(json!({ "source_id": source_id, "updated": true }))
        }
        fn delete_provider_source(&self, source_id: &str) -> Result<Value, Error> {
            if source_id == "in_use" {
                return Err(Error::Conflict);
            }
            Ok(json!({ "ok": true, "source_id": source_id }))
        }
        fn create_model_instance(&self, req: &ModelInstanceUpsertReq) -> Result<Value, Error> {
            Ok(json!({ "model_id": req.model_id, "ok": true }))
        }
        fn update_model_instance(
            &self,
            model_id: &str,
            _: &ModelInstanceUpsertReq,
        ) -> Result<Value, Error> {
            Ok(json!({ "model_id": model_id, "updated": true }))
        }
        fn delete_model_instance(&self, model_id: &str) -> Result<Value, Error> {
            if model_id == "bound_model" {
                return Err(Error::Conflict);
            }
            Ok(json!({ "ok": true, "model_id": model_id }))
        }
        fn update_model_routing(&self, _: &RoutingUpdateReq) -> Result<Value, Error> {
            Ok(json!({ "ok": true }))
        }
        fn test_provider_connection(&self, req: &ProviderTestReq) -> Result<Value, Error> {
            Ok(json!({
                "ok": true,
                "status_code": 200,
                "latency_ms": 12,
                "resolved_model": req.model_id,
                "proxy_used": "direct"
            }))
        }
        fn get_network_proxy(&self) -> Result<Value, Error> {
            Ok(json!({
                "default_proxy_mode": "direct",
                "default_proxy_url": "",
                "no_proxy": DEFAULT_NO_PROXY,
                "sidecar_forward_env": true
            }))
        }
        fn update_network_proxy(&self, cfg: &NetworkProxyConfigDto) -> Result<Value, Error> {
            serde_json::to_value(cfg).map_err(|_| Error::Invalid)
        }
        fn list_protection_gates(&self) -> Result<Value, Error> {
            Ok(json!({ "gates": [] }))
        }
        fn update_protection_gate(
            &self,
            person_id: &str,
            req: &ProtectionGateUpdateReq,
        ) -> Result<Value, Error> {
            Ok(json!({
                "ok": true,
                "person_id": person_id,
                "gate_level": req.gate_level,
                "gates": []
            }))
        }
        fn get_persona_mood(&self) -> Result<Value, Error> {
            Ok(json!({
                "valence_bp": 1500,
                "arousal_bp": 4500,
                "stress_carry_bp": 1000,
                "last_event_tag": "init",
                "updated_at_ms": 0,
                "projected_mood": "calm_steady",
                "mood_guidance": "平稳"
            }))
        }
        fn get_living_self_overview(&self) -> Result<Value, Error> {
            Ok(json!({
                "active_version": 1,
                "state": {
                    "preferences": {},
                    "recent_focus": [],
                    "speech_nuances": [],
                    "self_notes": []
                },
                "pinned_keys": [],
                "last_auto_evolved_day": "",
                "updated_at_ms": 0,
                "updated_by": "init",
                "versions": [],
                "pending_evidence": [],
                "recent_evidence": []
            }))
        }
        fn trigger_living_self_evolve(&self) -> Result<Value, Error> {
            Ok(json!({
                "evolved": false,
                "applied_changes": 0,
                "evidence_count": 0,
                "blocked_reasons": [],
                "skipped_reason": "insufficient_evidence"
            }))
        }
        fn rollback_living_self(&self, target_version: i64) -> Result<Value, Error> {
            Ok(json!({ "ok": true, "rolled_back_to": target_version }))
        }
        fn update_living_self_pins(&self, req: &LivingSelfPinsReq) -> Result<Value, Error> {
            Ok(json!({ "ok": true, "pinned_keys": req.pinned_keys }))
        }
        fn update_living_self_manual(
            &self,
            req: &LivingSelfManualUpdateReq,
        ) -> Result<Value, Error> {
            Ok(json!({ "ok": true, "summary": req.summary }))
        }
        fn list_visual_assets(&self) -> Result<Value, Error> {
            Ok(json!({ "assets": [] }))
        }
        fn get_visual_asset_file(&self, asset_id: &str) -> Result<VisualAssetFileBlob, Error> {
            if asset_id == "missing" {
                return Err(Error::Missing);
            }
            Ok(VisualAssetFileBlob {
                mime_type: "image/png".to_owned(),
                bytes: vec![0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a],
            })
        }
        fn create_visual_asset(&self, req: &VisualAssetCreateReq) -> Result<Value, Error> {
            Ok(json!({
                "asset_id": req.asset_id.clone().unwrap_or_else(|| "auto_1".to_owned()),
                "category": req.category,
                "display_name": req.display_name,
                "payload_len": req.image_base64.len()
            }))
        }
        fn update_visual_asset(
            &self,
            asset_id: &str,
            req: &VisualAssetUpdateReq,
        ) -> Result<Value, Error> {
            Ok(json!({
                "asset_id": asset_id,
                "display_name": req.display_name
            }))
        }
        fn delete_visual_asset(&self, asset_id: &str) -> Result<Value, Error> {
            Ok(json!({ "ok": true, "asset_id": asset_id }))
        }
        fn get_runtime_settings(&self) -> Result<Value, Error> {
            Ok(json!({
                "memory": {
                    "config": MemoryInfraConfig::default(),
                    "locked": {},
                    "updated_at": 0,
                    "updated_by": "config"
                },
                "onebot": {
                    "config": OneBotBehaviorConfig::default(),
                    "locked": {
                        "instance": "qq",
                        "listen": "127.0.0.1:8173",
                        "path": "/onebot/v11/ws",
                        "self_id": "10001",
                        "token_env": "SILIAN_ONEBOT_TOKEN",
                        "owner_ids": [],
                        "client_role": "Universal",
                        "action_timeout_ms": 20000,
                        "max_pending_frames": 64,
                        "max_frame_bytes": 262144
                    },
                    "updated_at": 0,
                    "updated_by": "config"
                },
                "logging": {
                    "config": LoggingRuntimeConfig::default(),
                    "locked": {
                        "dir": null,
                        "max_file_bytes": 20971520,
                        "max_files": 7
                    },
                    "updated_at": 0,
                    "updated_by": "config"
                },
                "outbound_media": {
                    "config": OutboundMediaHotConfig::default(),
                    "locked": { "allowed_outbound_roots": [] },
                    "updated_at": 0,
                    "updated_by": "config"
                }
            }))
        }
        fn update_runtime_memory_config(&self, cfg: &MemoryInfraConfig) -> Result<Value, Error> {
            cfg.validate().map_err(|_| Error::Invalid)?;
            Ok(json!({ "config": cfg, "locked": {}, "updated_at": 1, "updated_by": "admin" }))
        }
        fn update_runtime_onebot_config(&self, cfg: &OneBotBehaviorConfig) -> Result<Value, Error> {
            cfg.validate().map_err(|_| Error::Invalid)?;
            Ok(json!({ "config": cfg, "locked": {}, "updated_at": 1, "updated_by": "admin" }))
        }
        fn update_runtime_logging_config(
            &self,
            cfg: &LoggingRuntimeConfig,
        ) -> Result<Value, Error> {
            cfg.validate().map_err(|_| Error::Invalid)?;
            Ok(
                json!({ "config": cfg.normalized(), "locked": {}, "updated_at": 1, "updated_by": "admin" }),
            )
        }
        fn update_runtime_outbound_media_config(
            &self,
            cfg: &OutboundMediaHotConfig,
        ) -> Result<Value, Error> {
            cfg.validate().map_err(|_| Error::Invalid)?;
            Ok(json!({
                "config": cfg.normalized(),
                "locked": { "allowed_outbound_roots": [] },
                "updated_at": 1,
                "updated_by": "admin"
            }))
        }
        fn list_kb_namespaces(&self) -> Result<Value, Error> {
            Ok(json!({
                "enabled": true,
                "rules_dir": "/data/silian-db/knowledge",
                "namespaces": [
                    {
                        "namespace": "minecraft",
                        "exists": true,
                        "bytes": 512,
                        "loaded_at_ms": 1_764_600_000_000_i64,
                        "digest": "Basic survival tips",
                        "active_notes": 2
                    }
                ]
            }))
        }
        fn list_kb_notes(&self, query: &AdminKbNotesQuery) -> Result<Value, Error> {
            Ok(json!({
                "namespace": query.namespace,
                "query": query.query,
                "limit": query.limit,
                "notes": [
                    {
                        "note_id": "kb-demo-1",
                        "namespace": query.namespace.clone().unwrap_or_else(|| "minecraft".to_owned()),
                        "slug": "torch-prep",
                        "title": "Prepare torches before exploring",
                        "summary": "Bring torches and food",
                        "body": "Always carry torches and cooked food.",
                        "tags": ["survival"],
                        "source": "admin",
                        "confidence": "verified",
                        "version": 2,
                        "pinned": true,
                        "use_count": 3,
                        "last_used_at": 1_764_600_000_000_i64,
                        "created_at": 1_764_590_000_000_i64,
                        "updated_at": 1_764_600_000_000_i64
                    }
                ]
            }))
        }
        fn upsert_kb_note(&self, req: &KbUpsertReq) -> Result<Value, Error> {
            let ns = validate_kb_namespace(&req.namespace).map_err(|_| Error::Invalid)?;
            let slug = match req.slug.as_deref() {
                Some(raw) => validate_kb_slug(raw).map_err(|_| Error::Invalid)?,
                None => derive_kb_slug(&req.title),
            };
            Ok(json!({
                "note": {
                    "note_id": "kb-demo-1",
                    "namespace": ns,
                    "slug": slug,
                    "title": req.title,
                    "summary": req.summary,
                    "body": req.body,
                    "tags": req.tags,
                    "source": "admin",
                    "confidence": req.confidence,
                    "version": 1,
                    "pinned": req.pinned.unwrap_or(false),
                    "use_count": 0,
                    "last_used_at": 0,
                    "created_at": 1_764_600_000_000_i64,
                    "updated_at": 1_764_600_000_000_i64
                }
            }))
        }
        fn delete_kb_note(&self, note_id: &str) -> Result<Value, Error> {
            if note_id == "missing" {
                return Err(Error::Missing);
            }
            Ok(json!({ "ok": true, "deleted": true, "note_id": note_id }))
        }
        fn list_kb_note_revisions(&self, note_id: &str) -> Result<Value, Error> {
            if note_id == "missing" {
                return Err(Error::Missing);
            }
            Ok(json!({
                "note_id": note_id,
                "revisions": [
                    {
                        "revision_id": "rev-2",
                        "note_id": note_id,
                        "namespace": "minecraft",
                        "version": 2,
                        "title": "Prepare torches before exploring",
                        "summary": "Bring torches and food",
                        "body": "Always carry torches and cooked food.",
                        "tags": ["survival"],
                        "confidence": "verified",
                        "change_reason": "verified in session",
                        "updated_by": "admin",
                        "created_at": 1_764_600_000_000_i64
                    },
                    {
                        "revision_id": "rev-1",
                        "note_id": note_id,
                        "namespace": "minecraft",
                        "version": 1,
                        "title": "Prepare torches",
                        "summary": "Bring torches",
                        "body": "Carry torches.",
                        "tags": ["survival"],
                        "confidence": "tentative",
                        "change_reason": "initial",
                        "updated_by": "self",
                        "created_at": 1_764_590_000_000_i64
                    }
                ]
            }))
        }
        fn rollback_kb_note(&self, note_id: &str, version: i64) -> Result<Value, Error> {
            if note_id == "missing" || version <= 0 {
                return Err(Error::Missing);
            }
            Ok(json!({
                "ok": true,
                "note_id": note_id,
                "rolled_back_to": version,
                "version": version + 2
            }))
        }
        fn reload_kb_rules(&self) -> Result<Value, Error> {
            Ok(json!({ "ok": true, "reloaded": 1 }))
        }
    }

    fn raw_http_request(
        addr: SocketAddr,
        method: &str,
        path: &str,
        headers: &[(&str, &str)],
        body: Option<&str>,
    ) -> (u16, String, String) {
        use std::io::{Read, Write};
        let mut stream = std::net::TcpStream::connect(addr).unwrap();
        let body_str = body.unwrap_or("");
        let mut req = format!("{method} {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n");
        for (k, v) in headers {
            req.push_str(&format!("{k}: {v}\r\n"));
        }
        if !body_str.is_empty() {
            req.push_str("Content-Type: application/json\r\n");
            req.push_str(&format!("Content-Length: {}\r\n", body_str.len()));
        }
        req.push_str("\r\n");
        req.push_str(body_str);
        stream.write_all(req.as_bytes()).unwrap();
        let mut raw = String::new();
        stream.read_to_string(&mut raw).unwrap();
        let (head, resp_body) = raw.split_once("\r\n\r\n").unwrap_or((raw.as_str(), ""));
        let status = head
            .lines()
            .next()
            .and_then(|l| l.split_whitespace().nth(1))
            .and_then(|s| s.parse::<u16>().ok())
            .unwrap_or(0);
        (status, head.to_owned(), resp_body.to_owned())
    }

    #[test]
    fn static_assets_headers_and_path_traversal_404() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let token = "test-admin-token-0123456789abcdef";
        let handle = rt
            .block_on(start(
                AdminServerConfig {
                    listen: "127.0.0.1:0".parse().unwrap(),
                    token: token.to_owned(),
                },
                Arc::new(StubAdminPort),
            ))
            .unwrap();
        let addr = handle.local_addr;

        // Root HTML serves the Vue 3 SPA shell with built /assets/* references
        let (st, head, html) = raw_http_request(addr, "GET", "/", &[], None);
        assert_eq!(st, 200);
        let head_lower = head.to_ascii_lowercase();
        assert!(head_lower.contains("x-content-type-options: nosniff"));
        assert!(head_lower.contains("cache-control: no-cache"));
        assert!(html.contains("<div id=\"app\"></div>"));
        assert!(html.contains("/assets/"));

        // Favicon returns 200 image/svg+xml
        let (st, fav_head, fav_body) = raw_http_request(addr, "GET", "/favicon.svg", &[], None);
        assert_eq!(st, 200);
        assert!(fav_head.to_ascii_lowercase().contains("image/svg+xml"));
        assert!(!fav_body.is_empty());

        // Every embedded built asset under assets/ returns proper Content-Type + security + immutable headers without auth
        let mut checked_assets = 0usize;
        for rel in EMBEDDED_ASSET_PATHS {
            if !rel.starts_with("assets/") {
                continue;
            }
            let path = format!("/{rel}");
            let (st, head, body) = raw_http_request(addr, "GET", &path, &[], None);
            assert_eq!(st, 200, "asset {path} must return 200");
            let head_lower = head.to_ascii_lowercase();
            if rel.ends_with(".css") {
                assert!(
                    head_lower.contains("content-type: text/css; charset=utf-8"),
                    "wrong content-type for {path}: {head}"
                );
            } else if rel.ends_with(".js") {
                assert!(
                    head_lower.contains("content-type: text/javascript; charset=utf-8"),
                    "wrong content-type for {path}: {head}"
                );
            }
            assert!(head_lower.contains("x-content-type-options: nosniff"));
            assert!(head_lower.contains("immutable"));
            assert!(!body.is_empty());
            checked_assets += 1;
        }
        assert!(checked_assets >= 2, "expected embedded JS and CSS assets");

        // Unknown assets & path traversal attempts return 404
        for bad in [
            "/assets/unknown.js",
            "/assets/../src/lib.rs",
            "/assets/tabs/../../Cargo.toml",
            "/assets/%2e%2e/src/lib.rs",
        ] {
            let (st, _, _) = raw_http_request(addr, "GET", bad, &[], None);
            assert_eq!(st, 404, "bad asset path {bad} must return 404");
        }

        // Healthz exposes hub readiness/degraded fields without auth
        let (st, _, hz_body) = raw_http_request(addr, "GET", "/healthz", &[], None);
        assert_eq!(st, 200);
        let hz: Value = serde_json::from_str(&hz_body).unwrap();
        assert_eq!(hz["schema_version"], CURRENT_SCHEMA_VERSION);
        assert_eq!(hz["providers_configured"], false);
        assert_eq!(hz["ready_for_chat"], false);
        assert_eq!(hz["degraded"], true);
        assert!(hz["degraded_reasons"].is_array());

        rt.block_on(handle.shutdown());
    }

    #[test]
    fn provider_and_network_routes_enforce_auth_csrf_and_conflict() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let token = "test-admin-token-0123456789abcdef";
        let handle = rt
            .block_on(start(
                AdminServerConfig {
                    listen: "127.0.0.1:0".parse().unwrap(),
                    token: token.to_owned(),
                },
                Arc::new(StubAdminPort),
            ))
            .unwrap();
        let addr = handle.local_addr;
        let auth_hdr = format!("Bearer {token}");

        // 1. Unauthenticated requests rejected with 401
        for (m, p) in [
            ("GET", "/api/admin/providers/overview"),
            ("GET", "/api/admin/providers"),
            ("GET", "/api/admin/network"),
            ("POST", "/api/admin/providers/sources"),
            ("POST", "/api/admin/providers/models"),
            ("PUT", "/api/admin/providers/routing"),
            ("POST", "/api/admin/providers/test"),
            ("PUT", "/api/admin/network"),
        ] {
            let body = if m == "GET" { None } else { Some("{}") };
            let (st, _, _) = raw_http_request(addr, m, p, &[], body);
            assert_eq!(st, 401, "{m} {p} without auth must return 401");
        }

        // 2. Cookie login + CSRF enforcement on mutations
        let (st, head, _) = raw_http_request(
            addr,
            "POST",
            "/api/admin/auth/login",
            &[],
            Some(&format!("{{\"token\":\"{token}\"}}")),
        );
        assert_eq!(st, 200);
        let cookie = head
            .lines()
            .find(|l| l.to_ascii_lowercase().starts_with("set-cookie:"))
            .and_then(|l| l.split_once(':'))
            .map(|(_, v)| v.trim().split(';').next().unwrap_or("").to_owned())
            .unwrap();
        assert!(cookie.starts_with(SESSION_COOKIE));

        let src_body = serde_json::to_string(&json!({
            "source_id": "s1",
            "display_name": "Source 1",
            "protocol": "openai_compatible",
            "base_url": "https://api.example.com/v1",
            "auth_mode": "none"
        }))
        .unwrap();

        // Cross-origin cookie mutation -> 403 CSRF
        let (st, _, _) = raw_http_request(
            addr,
            "POST",
            "/api/admin/providers/sources",
            &[("Cookie", &cookie), ("Origin", "http://evil.example")],
            Some(&src_body),
        );
        assert_eq!(st, 403);

        // Same-origin cookie mutation -> 200
        let same_origin = format!("http://{addr}");
        let (st, _, _) = raw_http_request(
            addr,
            "POST",
            "/api/admin/providers/sources",
            &[("Cookie", &cookie), ("Origin", &same_origin)],
            Some(&src_body),
        );
        assert_eq!(st, 200);

        // 3. Bearer CRUD, conflict 409, routing, test, network
        let (st, _, _) = raw_http_request(
            addr,
            "GET",
            "/api/admin/providers/overview",
            &[("Authorization", &auth_hdr)],
            None,
        );
        assert_eq!(st, 200);

        let (st, _, _) = raw_http_request(
            addr,
            "DELETE",
            "/api/admin/providers/sources/in_use",
            &[("Authorization", &auth_hdr)],
            None,
        );
        assert_eq!(st, 409);

        let (st, _, _) = raw_http_request(
            addr,
            "DELETE",
            "/api/admin/providers/models/bound_model",
            &[("Authorization", &auth_hdr)],
            None,
        );
        assert_eq!(st, 409);

        let (st, _, test_body) = raw_http_request(
            addr,
            "POST",
            "/api/admin/providers/test",
            &[("Authorization", &auth_hdr)],
            Some(r#"{"source_id":"s1","model_id":"m1"}"#),
        );
        assert_eq!(st, 200);
        let tv: Value = serde_json::from_str(&test_body).unwrap();
        assert_eq!(tv["ok"], true);
        assert_eq!(tv["latency_ms"], 12);

        let (st, _, _) = raw_http_request(
            addr,
            "PUT",
            "/api/admin/network",
            &[("Authorization", &auth_hdr)],
            Some(
                r#"{"default_proxy_mode":"direct","default_proxy_url":"","no_proxy":"127.0.0.1","sidecar_forward_env":true}"#,
            ),
        );
        assert_eq!(st, 200);

        rt.block_on(handle.shutdown());
    }

    fn raw_http_request_bytes(
        addr: SocketAddr,
        method: &str,
        path: &str,
        headers: &[(&str, &str)],
        body: Option<&[u8]>,
    ) -> (u16, String, Vec<u8>) {
        use std::io::{Read, Write};
        let mut stream = std::net::TcpStream::connect(addr).unwrap();
        let body_bytes = body.unwrap_or(&[]);
        let mut req = format!("{method} {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n");
        for (k, v) in headers {
            req.push_str(&format!("{k}: {v}\r\n"));
        }
        if !body_bytes.is_empty() {
            req.push_str("Content-Type: application/json\r\n");
            req.push_str(&format!("Content-Length: {}\r\n", body_bytes.len()));
        }
        req.push_str("\r\n");
        stream.write_all(req.as_bytes()).unwrap();
        if !body_bytes.is_empty() {
            stream.write_all(body_bytes).unwrap();
        }
        let mut raw = Vec::new();
        stream.read_to_end(&mut raw).unwrap();
        let split = raw
            .windows(4)
            .position(|w| w == b"\r\n\r\n")
            .unwrap_or(raw.len());
        let head = String::from_utf8_lossy(&raw[..split]).into_owned();
        let resp_body = if split + 4 <= raw.len() {
            raw[split + 4..].to_vec()
        } else {
            Vec::new()
        };
        let status = head
            .lines()
            .next()
            .and_then(|l| l.split_whitespace().nth(1))
            .and_then(|s| s.parse::<u16>().ok())
            .unwrap_or(0);
        (status, head, resp_body)
    }

    #[test]
    fn m2_routes_auth_csrf_binary_preview_and_body_limits() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let token = "test-admin-token-0123456789abcdef";
        let handle = rt
            .block_on(start(
                AdminServerConfig {
                    listen: "127.0.0.1:0".parse().unwrap(),
                    token: token.to_owned(),
                },
                Arc::new(StubAdminPort),
            ))
            .unwrap();
        let addr = handle.local_addr;
        let auth_hdr = format!("Bearer {token}");

        // 1. All M2 routes require authentication (401 without token/cookie)
        for (m, p) in [
            ("GET", "/api/admin/social/protection-gates"),
            ("PUT", "/api/admin/social/protection-gates/owner"),
            ("GET", "/api/admin/persona/mood"),
            ("GET", "/api/admin/persona/living-self"),
            ("POST", "/api/admin/persona/living-self/evolve"),
            ("POST", "/api/admin/persona/living-self/rollback"),
            ("PUT", "/api/admin/persona/living-self/pins"),
            ("PUT", "/api/admin/persona/living-self"),
            ("GET", "/api/admin/visual-assets"),
            ("GET", "/api/admin/visual-assets/body_1/file"),
            ("POST", "/api/admin/visual-assets"),
            ("PUT", "/api/admin/visual-assets/body_1"),
            ("DELETE", "/api/admin/visual-assets/body_1"),
        ] {
            let body = if matches!(m, "GET" | "DELETE") || p.ends_with("/evolve") {
                None
            } else {
                Some("{}")
            };
            let (st, _, _) = raw_http_request(addr, m, p, &[], body);
            assert_eq!(st, 401, "{m} {p} without auth must return 401");
        }

        // 2. Cookie CSRF enforcement on M2 mutations
        let (st, head, _) = raw_http_request(
            addr,
            "POST",
            "/api/admin/auth/login",
            &[],
            Some(&format!("{{\"token\":\"{token}\"}}")),
        );
        assert_eq!(st, 200);
        let cookie = head
            .lines()
            .find(|l| l.to_ascii_lowercase().starts_with("set-cookie:"))
            .and_then(|l| l.split_once(':'))
            .map(|(_, v)| v.trim().split(';').next().unwrap_or("").to_owned())
            .unwrap();
        let same_origin = format!("http://{addr}");

        let (st, _, _) = raw_http_request(
            addr,
            "PUT",
            "/api/admin/social/protection-gates/owner",
            &[("Cookie", &cookie), ("Origin", "http://evil.example")],
            Some(r#"{"gate_level":"none","reason":"unblock"}"#),
        );
        assert_eq!(st, 403);

        let (st, _, _) = raw_http_request(
            addr,
            "PUT",
            "/api/admin/social/protection-gates/owner",
            &[("Cookie", &cookie), ("Origin", &same_origin)],
            Some(r#"{"gate_level":"none","reason":"unblock"}"#),
        );
        assert_eq!(st, 200);

        let (st, _, _) = raw_http_request(
            addr,
            "POST",
            "/api/admin/persona/living-self/evolve",
            &[("Cookie", &cookie), ("Origin", "http://evil.example")],
            None,
        );
        assert_eq!(st, 403);

        let (st, _, _) = raw_http_request(
            addr,
            "POST",
            "/api/admin/persona/living-self/evolve",
            &[("Cookie", &cookie), ("Origin", &same_origin)],
            None,
        );
        assert_eq!(st, 200);

        // 3. Binary file preview returns exact Content-Type, nosniff, private no-store, and raw bytes
        let (st, head, body) = raw_http_request_bytes(
            addr,
            "GET",
            "/api/admin/visual-assets/body_1/file",
            &[("Authorization", &auth_hdr)],
            None,
        );
        assert_eq!(st, 200);
        let head_lower = head.to_ascii_lowercase();
        assert!(head_lower.contains("content-type: image/png"), "{head}");
        assert!(
            head_lower.contains("x-content-type-options: nosniff"),
            "{head}"
        );
        assert!(
            head_lower.contains("cache-control: private, no-store"),
            "{head}"
        );
        assert_eq!(body, vec![0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a]);

        let (st, _, _) = raw_http_request_bytes(
            addr,
            "GET",
            "/api/admin/visual-assets/missing/file",
            &[("Authorization", &auth_hdr)],
            None,
        );
        assert_eq!(st, 404);

        // 4. Route-level 16 MiB body limit on POST /api/admin/visual-assets vs 4 MiB default elsewhere
        let big_b64 = "A".repeat(5 * 1024 * 1024);
        let visual_upload_payload = format!(
            r#"{{"asset_id":"big_1","category":"body_3view","display_name":"Big Test","image_base64":"{big_b64}"}}"#
        );
        let (st, _, resp_bytes) = raw_http_request_bytes(
            addr,
            "POST",
            "/api/admin/visual-assets",
            &[("Authorization", &auth_hdr)],
            Some(visual_upload_payload.as_bytes()),
        );
        assert_eq!(
            st,
            200,
            "POST /api/admin/visual-assets must allow >4 MiB up to 16 MiB; body={}",
            String::from_utf8_lossy(&resp_bytes)
        );
        let v: Value = serde_json::from_slice(&resp_bytes).unwrap();
        assert_eq!(v["asset_id"], "big_1");
        assert_eq!(v["payload_len"], 5 * 1024 * 1024);

        let oversized_other_payload = format!(r#"{{"summary":"{big_b64}","state":{{}}}}"#);
        let (st, _, _) = raw_http_request_bytes(
            addr,
            "PUT",
            "/api/admin/persona/living-self",
            &[("Authorization", &auth_hdr)],
            Some(oversized_other_payload.as_bytes()),
        );
        assert_eq!(
            st, 413,
            "non-upload admin routes must keep 4 MiB DefaultBodyLimit"
        );

        // 5. Remaining M2 routes happy-path smoke
        for (m, p, b) in [
            ("GET", "/api/admin/social/protection-gates", None),
            ("GET", "/api/admin/persona/mood", None),
            ("GET", "/api/admin/persona/living-self", None),
            (
                "POST",
                "/api/admin/persona/living-self/rollback",
                Some(r#"{"target_version":1}"#),
            ),
            (
                "PUT",
                "/api/admin/persona/living-self/pins",
                Some(r#"{"pinned_keys":["recent_focus"]}"#),
            ),
            (
                "PUT",
                "/api/admin/persona/living-self",
                Some(r#"{"state":{"preferences":{"tea":"oolong"}},"summary":"manual"}"#),
            ),
            ("GET", "/api/admin/visual-assets", None),
            (
                "PUT",
                "/api/admin/visual-assets/big_1",
                Some(r#"{"display_name":"Updated","enabled":true}"#),
            ),
            ("DELETE", "/api/admin/visual-assets/big_1", None),
        ] {
            let (st, _, _) = raw_http_request(addr, m, p, &[("Authorization", &auth_hdr)], b);
            assert_eq!(st, 200, "{m} {p} must return 200");
        }

        rt.block_on(handle.shutdown());
    }

    #[test]
    fn kb_routes_enforce_auth_csrf_and_routing() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let token = "test-admin-token-0123456789abcdef";
        let handle = rt
            .block_on(start(
                AdminServerConfig {
                    listen: "127.0.0.1:0".parse().unwrap(),
                    token: token.to_owned(),
                },
                Arc::new(StubAdminPort),
            ))
            .unwrap();
        let addr = handle.local_addr;
        let auth_hdr = format!("Bearer {token}");

        // 1. All 7 KB routes require authentication (401 without token/cookie)
        for (m, p, b) in [
            ("GET", "/api/admin/kb/namespaces", None),
            ("GET", "/api/admin/kb/notes", None),
            ("POST", "/api/admin/kb/notes", Some("{}")),
            ("DELETE", "/api/admin/kb/notes/kb-demo-1", None),
            ("GET", "/api/admin/kb/notes/kb-demo-1/revisions", None),
            (
                "POST",
                "/api/admin/kb/notes/kb-demo-1/rollback",
                Some(r#"{"version":1}"#),
            ),
            ("POST", "/api/admin/kb/rules/reload", None),
        ] {
            let (st, _, _) = raw_http_request(addr, m, p, &[], b);
            assert_eq!(st, 401, "{m} {p} without auth must return 401");
        }

        // 2. Cookie login + same-origin CSRF enforcement on KB mutations
        let (st, head, _) = raw_http_request(
            addr,
            "POST",
            "/api/admin/auth/login",
            &[],
            Some(&format!("{{\"token\":\"{token}\"}}")),
        );
        assert_eq!(st, 200);
        let cookie = head
            .lines()
            .find(|l| l.to_ascii_lowercase().starts_with("set-cookie:"))
            .and_then(|l| l.split_once(':'))
            .map(|(_, v)| v.trim().split(';').next().unwrap_or("").to_owned())
            .unwrap();
        let same_origin = format!("http://{addr}");

        let upsert_body = serde_json::to_string(&json!({
            "namespace": "minecraft",
            "slug": "torch-prep",
            "title": "Prepare torches",
            "summary": "Bring torches",
            "body": "Always carry torches before cave trips.",
            "tags": ["survival", "cave"],
            "confidence": "verified",
            "pinned": true,
            "change_reason": "admin test"
        }))
        .unwrap();

        // Cross-origin cookie mutations rejected with 403 CSRF
        for (m, p, b) in [
            ("POST", "/api/admin/kb/notes", Some(upsert_body.as_str())),
            ("DELETE", "/api/admin/kb/notes/kb-demo-1", None),
            (
                "POST",
                "/api/admin/kb/notes/kb-demo-1/rollback",
                Some(r#"{"version":1}"#),
            ),
            ("POST", "/api/admin/kb/rules/reload", None),
        ] {
            let (st, _, _) = raw_http_request(
                addr,
                m,
                p,
                &[("Cookie", &cookie), ("Origin", "http://evil.example")],
                b,
            );
            assert_eq!(st, 403, "{m} {p} cross-origin cookie must return 403");
        }

        // Same-origin cookie mutation succeeds
        let (st, _, body) = raw_http_request(
            addr,
            "POST",
            "/api/admin/kb/rules/reload",
            &[("Cookie", &cookie), ("Origin", &same_origin)],
            None,
        );
        assert_eq!(st, 200);
        let v: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(v["ok"], true);
        assert_eq!(v["reloaded"], 1);

        // 3. Bearer CRUD & query/path parameter routing
        let (st, _, ns_body) = raw_http_request(
            addr,
            "GET",
            "/api/admin/kb/namespaces",
            &[("Authorization", &auth_hdr)],
            None,
        );
        assert_eq!(st, 200);
        let nsv: Value = serde_json::from_str(&ns_body).unwrap();
        assert_eq!(nsv["namespaces"][0]["namespace"], "minecraft");

        let (st, _, list_body) = raw_http_request(
            addr,
            "GET",
            "/api/admin/kb/notes?namespace=minecraft&query=torch&limit=25",
            &[("Authorization", &auth_hdr)],
            None,
        );
        assert_eq!(st, 200);
        let lv: Value = serde_json::from_str(&list_body).unwrap();
        assert_eq!(lv["namespace"], "minecraft");
        assert_eq!(lv["query"], "torch");
        assert_eq!(lv["limit"], 25);

        let (st, _, upsert_resp) = raw_http_request(
            addr,
            "POST",
            "/api/admin/kb/notes",
            &[("Authorization", &auth_hdr)],
            Some(&upsert_body),
        );
        assert_eq!(st, 200);
        let uv: Value = serde_json::from_str(&upsert_resp).unwrap();
        assert_eq!(uv["note"]["namespace"], "minecraft");
        assert_eq!(uv["note"]["slug"], "torch-prep");
        assert_eq!(uv["note"]["pinned"], true);

        let (st, _, rev_resp) = raw_http_request(
            addr,
            "GET",
            "/api/admin/kb/notes/kb-demo-1/revisions",
            &[("Authorization", &auth_hdr)],
            None,
        );
        assert_eq!(st, 200);
        let rv: Value = serde_json::from_str(&rev_resp).unwrap();
        assert_eq!(rv["note_id"], "kb-demo-1");
        assert_eq!(rv["revisions"].as_array().map(Vec::len), Some(2));

        let (st, _, rb_resp) = raw_http_request(
            addr,
            "POST",
            "/api/admin/kb/notes/kb-demo-1/rollback",
            &[("Authorization", &auth_hdr)],
            Some(r#"{"version":1}"#),
        );
        assert_eq!(st, 200);
        let rbv: Value = serde_json::from_str(&rb_resp).unwrap();
        assert_eq!(rbv["note_id"], "kb-demo-1");
        assert_eq!(rbv["rolled_back_to"], 1);

        let (st, _, del_resp) = raw_http_request(
            addr,
            "DELETE",
            "/api/admin/kb/notes/kb-demo-1",
            &[("Authorization", &auth_hdr)],
            None,
        );
        assert_eq!(st, 200);
        let dv: Value = serde_json::from_str(&del_resp).unwrap();
        assert_eq!(dv["deleted"], true);

        // Missing note returns 404
        let (st, _, _) = raw_http_request(
            addr,
            "DELETE",
            "/api/admin/kb/notes/missing",
            &[("Authorization", &auth_hdr)],
            None,
        );
        assert_eq!(st, 404);

        rt.block_on(handle.shutdown());
    }

    #[test]
    fn shutdown_releases_admin_port_references_before_returning() {
        use std::io::{Read, Write};
        use std::net::TcpStream;

        let rt = tokio::runtime::Runtime::new().unwrap();
        let token = "shutdown-release-token-0123456789";

        // 1. Clean shutdown with zero connections must complete immediately and release AdminPort.
        {
            let port: Arc<dyn AdminPort> = Arc::new(StubAdminPort);
            let handle = rt
                .block_on(start(
                    AdminServerConfig {
                        listen: "127.0.0.1:0".parse().unwrap(),
                        token: token.into(),
                    },
                    port.clone(),
                ))
                .unwrap();
            rt.block_on(handle.shutdown());
            assert_eq!(
                Arc::strong_count(&port),
                1,
                "zero-connection shutdown must release all AdminPort references"
            );
        }

        // 2. Shutdown with an open idle HTTP/1.1 keep-alive connection (mirroring reqwest's pool)
        //    must wait for axum's connection task to drop Router/AppState/AdminPort before returning.
        for iter in 0..200 {
            let port: Arc<dyn AdminPort> = Arc::new(StubAdminPort);
            let handle = rt
                .block_on(start(
                    AdminServerConfig {
                        listen: "127.0.0.1:0".parse().unwrap(),
                        token: token.into(),
                    },
                    port.clone(),
                ))
                .unwrap();
            let addr = handle.local_addr;

            let mut stream = TcpStream::connect(addr).unwrap();
            stream
                .write_all(
                    format!(
                        "GET /healthz HTTP/1.1\r\nHost: {addr}\r\nConnection: keep-alive\r\n\r\n"
                    )
                    .as_bytes(),
                )
                .unwrap();
            let mut buf = [0u8; 512];
            let n = stream.read(&mut buf).unwrap();
            assert!(n > 0);

            rt.block_on(handle.shutdown());
            assert_eq!(
                Arc::strong_count(&port),
                1,
                "iter {iter}: AdminServerHandle::shutdown returned while AdminPort still had strong references"
            );
            drop(stream);
        }
    }
}
