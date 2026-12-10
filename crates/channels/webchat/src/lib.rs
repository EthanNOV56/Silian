//! Browser-based WebChat channel adapter (`silian chat`) implementing `silian-channel-api`.

use axum::{
    Json, Router,
    extract::{Path, State, rejection::JsonRejection},
    http::{HeaderMap, StatusCode},
    routing::{get, post},
};
use serde::Deserialize;
use serde_json::{Value, json};
use silian_channel_api::{
    ChannelAdapter, ChannelCapabilities, ChannelConnectionStatus, ChannelDescriptor, ChannelKind,
};
use silian_protocol::{ActorId, ConversationId, Error, Message, Session, Sessions};
use std::net::SocketAddr;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};
use tokio::sync::oneshot;

type Port = Arc<dyn Sessions>;

#[derive(Clone)]
struct WebChatState {
    port: Port,
    stopping: Arc<AtomicBool>,
}

/// Channel adapter metadata & lifecycle handle for the local browser WebChat server.
pub struct WebChatChannel {
    descriptor: ChannelDescriptor,
    listen: String,
    connected: Arc<AtomicBool>,
    stopping: Arc<AtomicBool>,
    shutdown_tx: Mutex<Option<oneshot::Sender<()>>>,
}

impl WebChatChannel {
    pub fn descriptor_for(id: impl Into<String>) -> ChannelDescriptor {
        ChannelDescriptor {
            id: id.into(),
            kind: ChannelKind::WebChat,
            display_name: "WebChat".into(),
            capabilities: Self::default_capabilities(),
        }
    }

    pub fn default_capabilities() -> ChannelCapabilities {
        ChannelCapabilities {
            private_chat: true,
            group_chat: true,
            rich_media: false,
            group_admin: false,
            social_feed: false,
            input_status: false,
            recall: false,
        }
    }

    fn new(
        listen: SocketAddr,
        connected: Arc<AtomicBool>,
        stopping: Arc<AtomicBool>,
        shutdown_tx: oneshot::Sender<()>,
    ) -> Self {
        Self {
            descriptor: Self::descriptor_for("webchat:local"),
            listen: listen.to_string(),
            connected,
            stopping,
            shutdown_tx: Mutex::new(Some(shutdown_tx)),
        }
    }
}

impl ChannelAdapter for WebChatChannel {
    fn descriptor(&self) -> ChannelDescriptor {
        self.descriptor.clone()
    }

    fn status(&self) -> ChannelConnectionStatus {
        ChannelConnectionStatus {
            kind: ChannelKind::WebChat,
            instance: "local:dev".into(),
            self_id: "local".into(),
            connected: self.connected.load(Ordering::SeqCst),
            peer_online: self.connected.load(Ordering::SeqCst),
            generation: 1,
            listen: self.listen.clone(),
        }
    }

    fn request_shutdown(&self, _reason: &str) {
        self.stopping.store(true, Ordering::SeqCst);
        if let Ok(mut guard) = self.shutdown_tx.lock()
            && let Some(tx) = guard.take()
        {
            let _ = tx.send(());
        }
    }
}

/// Running WebChat server handle with graceful shutdown support.
pub struct WebChatServerHandle {
    pub local_addr: SocketAddr,
    pub adapter: Arc<WebChatChannel>,
    join: Option<tokio::task::JoinHandle<std::io::Result<()>>>,
}

impl WebChatServerHandle {
    pub async fn shutdown(mut self) {
        self.adapter.request_shutdown("server_shutdown");
        if let Some(j) = self.join.take() {
            let _ = j.await;
        }
    }
}

fn status(e: Error) -> StatusCode {
    match e {
        Error::Invalid => StatusCode::BAD_REQUEST,
        Error::Unauthorized => StatusCode::UNAUTHORIZED,
        Error::Missing => StatusCode::NOT_FOUND,
        Error::Conflict => StatusCode::CONFLICT,
        Error::Unavailable => StatusCode::SERVICE_UNAVAILABLE,
    }
}

fn token(h: &HeaderMap) -> Result<&str, StatusCode> {
    h.get("authorization")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.strip_prefix("Bearer "))
        .ok_or(StatusCode::UNAUTHORIZED)
}

fn check_dev_control(h: &HeaderMap) -> Result<(), StatusCode> {
    let expected = std::env::var("SILIAN_DEV_CONTROL_TOKEN")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .ok_or(StatusCode::UNAUTHORIZED)?;
    let got = h
        .get("x-dev-control-token")
        .and_then(|v| v.to_str().ok())
        .ok_or(StatusCode::UNAUTHORIZED)?;
    if silian_protocol::constant_time_eq(got.as_bytes(), expected.as_bytes()) {
        Ok(())
    } else {
        Err(StatusCode::UNAUTHORIZED)
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Identity {
    identity: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ClockUpdate {
    now: i64,
}

async fn issue(
    State(st): State<WebChatState>,
    body: Result<Json<Identity>, JsonRejection>,
) -> Result<(StatusCode, Json<Session>), StatusCode> {
    Ok((
        StatusCode::CREATED,
        Json(
            st.port
                .issue(ActorId(
                    body.map_err(|_| StatusCode::BAD_REQUEST)?.0.identity,
                ))
                .map_err(status)?,
        ),
    ))
}

async fn advance_clock(
    State(st): State<WebChatState>,
    h: HeaderMap,
    body: Result<Json<ClockUpdate>, JsonRejection>,
) -> Result<Json<Value>, StatusCode> {
    check_dev_control(&h)?;
    let now = body.map_err(|_| StatusCode::BAD_REQUEST)?.0.now;
    let next_due = st.port.advance_clock(now).map_err(status)?;
    Ok(Json(json!({"now": now, "next_due": next_due})))
}

async fn current_clock(
    State(st): State<WebChatState>,
    h: HeaderMap,
) -> Result<Json<Value>, StatusCode> {
    check_dev_control(&h)?;
    let now = st.port.current_clock().map_err(status)?;
    Ok(Json(json!({"now": now})))
}

async fn conversations(
    State(st): State<WebChatState>,
    h: HeaderMap,
) -> Result<Json<Value>, StatusCode> {
    Ok(Json(
        json!({"conversations":st.port.conversations(token(&h)?).map_err(status)?}),
    ))
}

async fn receive(
    State(st): State<WebChatState>,
    Path(id): Path<String>,
    h: HeaderMap,
    body: Result<Json<Message>, JsonRejection>,
) -> Result<(StatusCode, Json<Value>), StatusCode> {
    let input = st
        .port
        .receive(
            token(&h)?,
            ConversationId(id),
            body.map_err(|_| StatusCode::BAD_REQUEST)?.0,
        )
        .map_err(status)?;
    Ok((StatusCode::ACCEPTED, Json(json!({"input_id":input}))))
}

#[derive(Deserialize, Default)]
struct Cursor {
    #[serde(default)]
    after: i64,
}

async fn events(
    State(st): State<WebChatState>,
    Path(id): Path<String>,
    headers: HeaderMap,
    axum::extract::Query(cursor): axum::extract::Query<Cursor>,
) -> Result<impl axum::response::IntoResponse, StatusCode> {
    let token = token(&headers)?.to_owned();
    let id = ConversationId(id);
    let port = st.port;
    let stopping = st.stopping;
    let first = port.events(&token, &id, cursor.after).map_err(status)?;
    let stream =
        futures_util::stream::try_unfold((cursor.after, Some(first)), move |(mut after, first)| {
            let port = port.clone();
            let stopping = stopping.clone();
            let token = token.clone();
            let id = id.clone();
            async move {
                let mut batch = first.unwrap_or_default();
                while batch.is_empty() {
                    if stopping.load(Ordering::SeqCst) {
                        return Ok::<_, std::io::Error>(None);
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                    if stopping.load(Ordering::SeqCst) {
                        return Ok::<_, std::io::Error>(None);
                    }
                    batch = match port.events(&token, &id, after) {
                        Ok(rows) => rows,
                        Err(_) => return Ok::<_, std::io::Error>(None),
                    };
                }
                let mut bytes = Vec::new();
                for event in batch {
                    serde_json::to_writer(&mut bytes, &event)?;
                    bytes.push(b'\n');
                    after = event.seq;
                }
                Ok(Some((bytes, (after, None))))
            }
        });
    Ok((
        [(axum::http::header::CONTENT_TYPE, "application/x-ndjson")],
        axum::body::Body::from_stream(stream),
    ))
}

fn router(state: WebChatState) -> Router {
    Router::new()
        .route(
            "/",
            get(|| async { axum::response::Html(include_str!("chat.html")) }),
        )
        .route("/api/dev/sessions", post(issue))
        .route("/api/dev/clock", get(current_clock).post(advance_clock))
        .route("/api/conversations", get(conversations))
        .route("/api/conversations/{id}/events", get(events))
        .route("/api/conversations/{id}/messages", post(receive))
        .with_state(state)
}

/// Start the WebChat channel adapter on `listen` and return its lifecycle handle.
pub async fn start(
    port: impl Sessions,
    listen: SocketAddr,
) -> std::io::Result<WebChatServerHandle> {
    let listener = tokio::net::TcpListener::bind(listen).await?;
    let local_addr = listener.local_addr()?;
    let connected = Arc::new(AtomicBool::new(true));
    let stopping = Arc::new(AtomicBool::new(false));
    let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();
    let adapter = Arc::new(WebChatChannel::new(
        local_addr,
        connected.clone(),
        stopping.clone(),
        shutdown_tx,
    ));
    let app = router(WebChatState {
        port: Arc::new(port) as Port,
        stopping,
    });
    let join = tokio::spawn(async move {
        let res = axum::serve(listener, app)
            .with_graceful_shutdown(async move {
                let _ = shutdown_rx.await;
            })
            .await;
        connected.store(false, Ordering::SeqCst);
        res
    });
    Ok(WebChatServerHandle {
        local_addr,
        adapter,
        join: Some(join),
    })
}

/// Run the interactive `silian chat` browser WebChat server on `127.0.0.1:8173`.
pub async fn serve(port: impl Sessions, dir: &std::path::Path) -> std::io::Result<()> {
    let handle = start(port, SocketAddr::from(([127, 0, 0, 1], 8173))).await?;
    println!("http://{}  {}", handle.local_addr, dir.display());
    if let Some(join) = handle.join {
        match join.await {
            Ok(res) => res,
            Err(err) => Err(std::io::Error::other(err.to_string())),
        }
    } else {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn webchat_channel_adapter_reports_capabilities_and_status() {
        let (tx, _rx) = oneshot::channel();
        let ch = WebChatChannel::new(
            SocketAddr::from(([127, 0, 0, 1], 8173)),
            Arc::new(AtomicBool::new(true)),
            Arc::new(AtomicBool::new(false)),
            tx,
        );
        let desc = ch.descriptor();
        assert_eq!(desc.kind, ChannelKind::WebChat);
        assert!(desc.capabilities.private_chat);
        assert!(desc.capabilities.group_chat);
        assert!(!desc.capabilities.group_admin);
        assert!(ch.status().connected);
        assert!(ch.control().is_none());
    }
}
