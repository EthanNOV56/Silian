use crate::{
    codec::{
        ActionResponse, InboundFrame, classify_send_response, encode_delete_msg,
        encode_get_group_info, encode_get_group_member_list, encode_get_image,
        encode_get_login_info, encode_send_segments, encode_set_group_ban, encode_set_group_card,
        encode_set_group_kick, encode_set_group_whole_ban, parse_frame,
        parse_get_group_info_response, parse_get_image_response, parse_group_member_list_detailed,
        parse_login_info_user_id,
    },
    config::ValidatedOneBotConfig,
    social_feed::{SocialFeedClient, SocialFeedReplyParams},
    ws::{HandshakeReject, WsMessage, WsReader, WsWriter, accept_upgrade},
};
use silian_channel_api::{
    ChannelAdapter, ChannelCapabilities, ChannelConnectionStatus, ChannelControl,
    ChannelDescriptor, ChannelKind, ChannelProxyConfig,
};
use silian_protocol::{
    Error as ProtoError, FetchedMediaPayload, NetworkProxyConfigDto, OneBotPort, Origin,
    OutboundReceipt, Peer, SocialFeedPostView,
};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    net::SocketAddr,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{SystemTime, UNIX_EPOCH},
};
use tokio::{
    net::TcpListener,
    sync::{Notify, mpsc, oneshot, watch},
    time::{Duration, timeout},
};
use uuid::Uuid;

fn wall_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

enum WriterCmd {
    Text {
        payload: String,
        ack: Option<oneshot::Sender<Result<(), String>>>,
    },
    Pong(Vec<u8>),
    Close(Option<oneshot::Sender<()>>),
}

struct FetchMediaCmd {
    file: String,
    media_ref: Option<String>,
    md5: Option<String>,
    timeout_ms: u64,
    reply: std::sync::mpsc::SyncSender<Result<FetchedMediaPayload, ProtoError>>,
}

struct GenericApiCmd {
    echo: String,
    payload: String,
    timeout_ms: u64,
    reply: std::sync::mpsc::SyncSender<Result<ActionResponse, ProtoError>>,
}

struct ActiveConn {
    origin: Origin,
    writer_tx: mpsc::Sender<WriterCmd>,
    refresh_tx: mpsc::UnboundedSender<String>,
    fetch_media_tx: mpsc::UnboundedSender<FetchMediaCmd>,
    api_tx: mpsc::UnboundedSender<GenericApiCmd>,
    peer_online: Arc<AtomicBool>,
    stop: Arc<Notify>,
}

struct RouteHub {
    cfg: ValidatedOneBotConfig,
    port: Arc<dyn OneBotPort>,
    next_gen: AtomicU64,
    active: Mutex<Option<ActiveConn>>,
    outbound_wake: Arc<Notify>,
    social_feed: Arc<SocialFeedClient>,
}

struct RouteControl {
    hub: std::sync::Weak<RouteHub>,
    instance: String,
    self_id: String,
    listen: String,
}

/// Channel adapter descriptor & lifecycle wrapper for the OneBot v11 WebSocket channel.
pub struct OneBotChannel {
    descriptor: ChannelDescriptor,
    control: Arc<dyn ChannelControl>,
    shutdown_tx: Mutex<Option<oneshot::Sender<String>>>,
}

impl OneBotChannel {
    pub fn default_capabilities() -> ChannelCapabilities {
        ChannelCapabilities {
            private_chat: true,
            group_chat: true,
            rich_media: true,
            group_admin: true,
            social_feed: true,
            input_status: true,
            recall: true,
        }
    }

    pub fn descriptor_for(instance: &str) -> ChannelDescriptor {
        ChannelDescriptor {
            id: format!("onebot:{instance}"),
            kind: ChannelKind::OneBotV11,
            display_name: "OneBot v11".into(),
            capabilities: Self::default_capabilities(),
        }
    }
}

impl ChannelAdapter for OneBotChannel {
    fn descriptor(&self) -> ChannelDescriptor {
        self.descriptor.clone()
    }

    fn status(&self) -> ChannelConnectionStatus {
        self.control.connection_snapshot()
    }

    fn control(&self) -> Option<Arc<dyn ChannelControl>> {
        Some(self.control.clone())
    }

    fn request_shutdown(&self, reason: &str) {
        if let Ok(mut guard) = self.shutdown_tx.lock()
            && let Some(tx) = guard.take()
        {
            let _ = tx.send(reason.to_owned());
        }
    }
}

impl ChannelControl for RouteControl {
    fn descriptor(&self) -> ChannelDescriptor {
        OneBotChannel::descriptor_for(&self.instance)
    }

    fn trigger_group_member_refresh(&self, group_id: &str) -> bool {
        if let Some(hub) = self.hub.upgrade() {
            hub.trigger_group_member_refresh(group_id)
        } else {
            false
        }
    }

    fn connection_snapshot(&self) -> ChannelConnectionStatus {
        if let Some(hub) = self.hub.upgrade() {
            hub.connection_snapshot()
        } else {
            ChannelConnectionStatus {
                kind: ChannelKind::OneBotV11,
                instance: self.instance.clone(),
                self_id: self.self_id.clone(),
                connected: false,
                peer_online: false,
                generation: 0,
                listen: self.listen.clone(),
            }
        }
    }

    fn notify_outbound(&self) {
        if let Some(hub) = self.hub.upgrade() {
            hub.notify_outbound();
        }
    }

    fn fetch_image(
        &self,
        file: &str,
        media_ref: Option<&str>,
        md5: Option<&str>,
        timeout_ms: u64,
    ) -> Result<FetchedMediaPayload, ProtoError> {
        if let Some(hub) = self.hub.upgrade() {
            hub.fetch_image(file, media_ref, md5, timeout_ms)
        } else {
            Err(ProtoError::Unavailable)
        }
    }

    fn set_group_ban(
        &self,
        group_id: &str,
        user_id: &str,
        duration_sec: u32,
        timeout_ms: u64,
    ) -> Result<(), ProtoError> {
        self.hub
            .upgrade()
            .ok_or(ProtoError::Unavailable)?
            .set_group_ban(group_id, user_id, duration_sec, timeout_ms)
    }

    fn set_group_whole_ban(
        &self,
        group_id: &str,
        enable: bool,
        timeout_ms: u64,
    ) -> Result<(), ProtoError> {
        self.hub
            .upgrade()
            .ok_or(ProtoError::Unavailable)?
            .set_group_whole_ban(group_id, enable, timeout_ms)
    }

    fn set_group_kick(
        &self,
        group_id: &str,
        user_id: &str,
        reject_add_request: bool,
        timeout_ms: u64,
    ) -> Result<(), ProtoError> {
        self.hub
            .upgrade()
            .ok_or(ProtoError::Unavailable)?
            .set_group_kick(group_id, user_id, reject_add_request, timeout_ms)
    }

    fn delete_msg(&self, message_id: &str, timeout_ms: u64) -> Result<(), ProtoError> {
        self.hub
            .upgrade()
            .ok_or(ProtoError::Unavailable)?
            .delete_msg(message_id, timeout_ms)
    }

    fn set_group_card(
        &self,
        group_id: &str,
        user_id: &str,
        card: &str,
        timeout_ms: u64,
    ) -> Result<(), ProtoError> {
        self.hub
            .upgrade()
            .ok_or(ProtoError::Unavailable)?
            .set_group_card(group_id, user_id, card, timeout_ms)
    }

    fn social_feed_list_self(
        &self,
        limit: usize,
        refresh: bool,
        timeout_ms: u64,
    ) -> Result<Vec<SocialFeedPostView>, ProtoError> {
        self.hub
            .upgrade()
            .ok_or(ProtoError::Unavailable)?
            .social_feed_list_self(limit, refresh, timeout_ms)
    }

    fn social_feed_publish(
        &self,
        content: &str,
        image_paths: &[String],
        timeout_ms: u64,
    ) -> Result<String, ProtoError> {
        self.hub
            .upgrade()
            .ok_or(ProtoError::Unavailable)?
            .social_feed_publish(content, image_paths, timeout_ms)
    }

    fn social_feed_reply_comment(
        &self,
        tid: &str,
        target_id: &str,
        comment_id: Option<&str>,
        content: &str,
        timeout_ms: u64,
    ) -> Result<(), ProtoError> {
        self.hub
            .upgrade()
            .ok_or(ProtoError::Unavailable)?
            .social_feed_reply_comment(tid, target_id, comment_id, content, timeout_ms)
    }

    fn social_feed_delete_post(&self, tid: &str, timeout_ms: u64) -> Result<(), ProtoError> {
        self.hub
            .upgrade()
            .ok_or(ProtoError::Unavailable)?
            .social_feed_delete_post(tid, timeout_ms)
    }

    fn social_feed_view_feed(
        &self,
        target_id: Option<&str>,
        limit: usize,
        timeout_ms: u64,
    ) -> Result<Vec<SocialFeedPostView>, ProtoError> {
        self.hub
            .upgrade()
            .ok_or(ProtoError::Unavailable)?
            .social_feed_view_feed(target_id, limit, timeout_ms)
    }

    fn update_network_proxy(&self, cfg: &ChannelProxyConfig) {
        if let Some(hub) = self.hub.upgrade() {
            hub.update_network_proxy(cfg);
        }
    }
}

impl ChannelControl for RouteHub {
    fn descriptor(&self) -> ChannelDescriptor {
        OneBotChannel::descriptor_for(&self.cfg.route.instance)
    }

    fn update_network_proxy(&self, cfg: &ChannelProxyConfig) {
        self.social_feed
            .set_network_proxy(NetworkProxyConfigDto::from(cfg));
    }
    fn trigger_group_member_refresh(&self, group_id: &str) -> bool {
        let tx = self
            .active
            .lock()
            .ok()
            .and_then(|g| g.as_ref().map(|a| a.refresh_tx.clone()));
        if let Some(tx) = tx {
            let sent = tx.send(group_id.to_owned()).is_ok();
            tracing::info!(
                instance = %self.cfg.route.instance,
                group_id,
                dispatched = sent,
                "hot group member refresh requested"
            );
            sent
        } else {
            tracing::warn!(
                instance = %self.cfg.route.instance,
                group_id,
                "hot group member refresh skipped: no active OneBot connection"
            );
            false
        }
    }

    fn connection_snapshot(&self) -> ChannelConnectionStatus {
        let (connected, peer_online, generation) = self
            .active
            .lock()
            .ok()
            .and_then(|g| {
                g.as_ref().map(|a| {
                    (
                        true,
                        a.peer_online.load(Ordering::SeqCst),
                        a.origin.generation,
                    )
                })
            })
            .unwrap_or((
                false,
                false,
                self.next_gen.load(Ordering::SeqCst).saturating_sub(1),
            ));
        ChannelConnectionStatus {
            kind: ChannelKind::OneBotV11,
            instance: self.cfg.route.instance.clone(),
            self_id: self.cfg.route.self_id.clone(),
            connected,
            peer_online,
            generation,
            listen: self.cfg.listen.to_string(),
        }
    }

    fn notify_outbound(&self) {
        self.outbound_wake.notify_waiters();
    }

    fn fetch_image(
        &self,
        file: &str,
        media_ref: Option<&str>,
        md5: Option<&str>,
        timeout_ms: u64,
    ) -> Result<FetchedMediaPayload, ProtoError> {
        let tx = self
            .active
            .lock()
            .ok()
            .and_then(|g| g.as_ref().map(|a| a.fetch_media_tx.clone()))
            .ok_or(ProtoError::Unavailable)?;
        let (reply_tx, reply_rx) = std::sync::mpsc::sync_channel(1);
        tx.send(FetchMediaCmd {
            file: file.to_owned(),
            media_ref: media_ref.map(str::to_owned),
            md5: md5.map(str::to_owned),
            timeout_ms,
            reply: reply_tx,
        })
        .map_err(|_| ProtoError::Unavailable)?;
        let wait = Duration::from_millis(timeout_ms.clamp(1_000, 35_000).saturating_add(500));
        match reply_rx.recv_timeout(wait) {
            Ok(res) => res,
            Err(_) => Err(ProtoError::Unavailable),
        }
    }

    fn set_group_ban(
        &self,
        group_id: &str,
        user_id: &str,
        duration_sec: u32,
        timeout_ms: u64,
    ) -> Result<(), ProtoError> {
        let echo = format!("gban:{}", Uuid::new_v4());
        let payload = encode_set_group_ban(group_id, user_id, duration_sec, &echo)
            .map_err(|_| ProtoError::Invalid)?;
        self.call_simple_action(echo, payload, timeout_ms)
    }

    fn set_group_whole_ban(
        &self,
        group_id: &str,
        enable: bool,
        timeout_ms: u64,
    ) -> Result<(), ProtoError> {
        let echo = format!("gwban:{}", Uuid::new_v4());
        let payload =
            encode_set_group_whole_ban(group_id, enable, &echo).map_err(|_| ProtoError::Invalid)?;
        self.call_simple_action(echo, payload, timeout_ms)
    }

    fn set_group_kick(
        &self,
        group_id: &str,
        user_id: &str,
        reject_add_request: bool,
        timeout_ms: u64,
    ) -> Result<(), ProtoError> {
        let echo = format!("gkick:{}", Uuid::new_v4());
        let payload = encode_set_group_kick(group_id, user_id, reject_add_request, &echo)
            .map_err(|_| ProtoError::Invalid)?;
        self.call_simple_action(echo, payload, timeout_ms)
    }

    fn delete_msg(&self, message_id: &str, timeout_ms: u64) -> Result<(), ProtoError> {
        let echo = format!("delmsg:{}", Uuid::new_v4());
        let payload = encode_delete_msg(message_id, &echo).map_err(|_| ProtoError::Invalid)?;
        self.call_simple_action(echo, payload, timeout_ms)
    }

    fn set_group_card(
        &self,
        group_id: &str,
        user_id: &str,
        card: &str,
        timeout_ms: u64,
    ) -> Result<(), ProtoError> {
        let echo = format!("gcard:{}", Uuid::new_v4());
        let payload = encode_set_group_card(group_id, user_id, card, &echo)
            .map_err(|_| ProtoError::Invalid)?;
        self.call_simple_action(echo, payload, timeout_ms)
    }

    fn social_feed_list_self(
        &self,
        limit: usize,
        refresh: bool,
        timeout_ms: u64,
    ) -> Result<Vec<SocialFeedPostView>, ProtoError> {
        self.social_feed.list_self(limit, refresh, timeout_ms)
    }

    fn social_feed_publish(
        &self,
        content: &str,
        image_paths: &[String],
        timeout_ms: u64,
    ) -> Result<String, ProtoError> {
        self.social_feed
            .publish(content, image_paths, &self.cfg.outbound_media, timeout_ms)
    }

    fn social_feed_reply_comment(
        &self,
        tid: &str,
        target_id: &str,
        comment_id: Option<&str>,
        content: &str,
        timeout_ms: u64,
    ) -> Result<(), ProtoError> {
        self.social_feed.reply_comment(SocialFeedReplyParams {
            tid,
            target_id,
            comment_id,
            content,
            timeout_ms,
        })
    }

    fn social_feed_delete_post(&self, tid: &str, timeout_ms: u64) -> Result<(), ProtoError> {
        self.social_feed.delete_post(tid, timeout_ms)
    }

    fn social_feed_view_feed(
        &self,
        target_id: Option<&str>,
        limit: usize,
        timeout_ms: u64,
    ) -> Result<Vec<SocialFeedPostView>, ProtoError> {
        self.social_feed.view_feed(target_id, limit, timeout_ms)
    }
}

impl RouteHub {
    fn call_generic_api(
        &self,
        echo: String,
        payload: String,
        timeout_ms: u64,
    ) -> Result<ActionResponse, ProtoError> {
        let tx = self
            .active
            .lock()
            .ok()
            .and_then(|g| g.as_ref().map(|a| a.api_tx.clone()))
            .ok_or(ProtoError::Unavailable)?;
        let (reply_tx, reply_rx) = std::sync::mpsc::sync_channel(1);
        tx.send(GenericApiCmd {
            echo,
            payload,
            timeout_ms,
            reply: reply_tx,
        })
        .map_err(|_| ProtoError::Unavailable)?;
        let wait = Duration::from_millis(timeout_ms.clamp(1_000, 60_000).saturating_add(500));
        match reply_rx.recv_timeout(wait) {
            Ok(res) => res,
            Err(_) => Err(ProtoError::Unavailable),
        }
    }

    fn call_simple_action(
        &self,
        echo: String,
        payload: String,
        timeout_ms: u64,
    ) -> Result<(), ProtoError> {
        let resp = self.call_generic_api(echo, payload, timeout_ms)?;
        if resp.status == "ok" && resp.retcode == 0 {
            Ok(())
        } else if resp.retcode == 1400 {
            Err(ProtoError::Invalid)
        } else if resp.retcode == 1403 {
            Err(ProtoError::Unauthorized)
        } else if resp.retcode == 1404 {
            Err(ProtoError::Missing)
        } else {
            Err(ProtoError::Unavailable)
        }
    }

    fn is_active(&self, gen_id: u64) -> bool {
        self.active
            .lock()
            .ok()
            .and_then(|g| g.as_ref().map(|a| a.origin.generation == gen_id))
            .unwrap_or(false)
    }

    #[allow(clippy::too_many_arguments)]
    fn install_active(
        &self,
        origin: Origin,
        writer_tx: mpsc::Sender<WriterCmd>,
        refresh_tx: mpsc::UnboundedSender<String>,
        fetch_media_tx: mpsc::UnboundedSender<FetchMediaCmd>,
        api_tx: mpsc::UnboundedSender<GenericApiCmd>,
        peer_online: Arc<AtomicBool>,
        stop: Arc<Notify>,
    ) {
        let gen_id = origin.generation;
        let prev = {
            let mut guard = self.active.lock().unwrap_or_else(|e| e.into_inner());
            if guard
                .as_ref()
                .is_some_and(|cur| cur.origin.generation > gen_id)
            {
                return;
            }
            guard.replace(ActiveConn {
                origin,
                writer_tx,
                refresh_tx,
                fetch_media_tx,
                api_tx,
                peer_online,
                stop,
            })
        };
        if let Some(old) = prev {
            // Atomically seal old generation writer and stop its outbound loop.
            old.stop.notify_waiters();
            let _ = old.writer_tx.try_send(WriterCmd::Close(None));
        }
        self.social_feed.invalidate();
        self.outbound_wake.notify_waiters();
    }

    fn clear_if_active(&self, gen_id: u64) -> bool {
        let mut guard = self.active.lock().unwrap_or_else(|e| e.into_inner());
        if guard
            .as_ref()
            .is_some_and(|a| a.origin.generation == gen_id)
        {
            if let Some(old) = guard.take() {
                old.stop.notify_waiters();
            }
            self.social_feed.invalidate();
            true
        } else {
            false
        }
    }
}

struct ConnCtx {
    hub: Arc<RouteHub>,
    origin: Origin,
    writer_tx: mpsc::Sender<WriterCmd>,
    api_waiters: Mutex<HashMap<String, oneshot::Sender<ActionResponse>>>,
    send_settled: Mutex<HashMap<String, Arc<AtomicBool>>>,
    inflight_group_refreshes: Mutex<HashMap<String, watch::Receiver<Option<bool>>>>,
    inflight_group_info: Mutex<HashMap<String, watch::Receiver<Option<bool>>>>,
    group_info_attempted: Mutex<HashSet<String>>,
    ready: AtomicBool,
    peer_online: Arc<AtomicBool>,
    pending_frames: Mutex<VecDeque<InboundFrame>>,
    stop: Arc<Notify>,
}

impl ConnCtx {
    async fn call_api(&self, echo: String, payload: String) -> Result<ActionResponse, String> {
        self.call_api_with_timeout(echo, payload, self.hub.cfg.action_timeout_ms)
            .await
    }

    async fn call_api_with_timeout(
        &self,
        echo: String,
        payload: String,
        timeout_ms: u64,
    ) -> Result<ActionResponse, String> {
        let (tx, rx) = oneshot::channel();
        {
            let mut map = self.api_waiters.lock().unwrap_or_else(|e| e.into_inner());
            map.insert(echo.clone(), tx);
        }
        let (ack_tx, ack_rx) = oneshot::channel();
        if self
            .writer_tx
            .send(WriterCmd::Text {
                payload,
                ack: Some(ack_tx),
            })
            .await
            .is_err()
        {
            let mut map = self.api_waiters.lock().unwrap_or_else(|e| e.into_inner());
            map.remove(&echo);
            return Err("writer_closed".into());
        }
        match ack_rx.await {
            Ok(Ok(())) => {}
            Ok(Err(e)) => {
                let mut map = self.api_waiters.lock().unwrap_or_else(|e| e.into_inner());
                map.remove(&echo);
                return Err(format!("write_failed:{e}"));
            }
            Err(_) => {
                let mut map = self.api_waiters.lock().unwrap_or_else(|e| e.into_inner());
                map.remove(&echo);
                return Err("writer_dropped".into());
            }
        }
        let wait_dur = Duration::from_millis(timeout_ms.clamp(500, 35_000));
        match timeout(wait_dur, rx).await {
            Ok(Ok(resp)) => Ok(resp),
            Ok(Err(_)) => Err("connection_closed".into()),
            Err(_) => {
                let mut map = self.api_waiters.lock().unwrap_or_else(|e| e.into_inner());
                map.remove(&echo);
                Err("timeout".into())
            }
        }
    }

    async fn fetch_image_via_api(&self, cmd: FetchMediaCmd) {
        let echo = format!("img:{}:{}", self.origin.generation, Uuid::new_v4());
        let payload = encode_get_image(
            &cmd.file,
            cmd.media_ref.as_deref(),
            cmd.md5.as_deref(),
            &echo,
        );
        let res = match self
            .call_api_with_timeout(echo, payload, cmd.timeout_ms)
            .await
        {
            Ok(resp) => match parse_get_image_response(&resp) {
                Ok(media) => Ok(media),
                Err(err) => {
                    tracing::warn!(
                        instance = %self.origin.route.instance,
                        error = %err,
                        "OneBot get_image parse failed"
                    );
                    Err(ProtoError::Unavailable)
                }
            },
            Err(err) => {
                tracing::warn!(
                    instance = %self.origin.route.instance,
                    error = %err,
                    "OneBot get_image call failed"
                );
                Err(ProtoError::Unavailable)
            }
        };
        let _ = cmd.reply.send(res);
    }

    async fn generic_api_via_ws(&self, cmd: GenericApiCmd) {
        let res = match self
            .call_api_with_timeout(cmd.echo, cmd.payload, cmd.timeout_ms)
            .await
        {
            Ok(resp) => Ok(resp),
            Err(err) => {
                tracing::warn!(
                    instance = %self.origin.route.instance,
                    error = %err,
                    "OneBot generic API call failed"
                );
                Err(ProtoError::Unavailable)
            }
        };
        let _ = cmd.reply.send(res);
    }

    async fn refresh_group_members_singleflight(&self, group_id: &str) -> bool {
        let state = {
            let mut map = self
                .inflight_group_refreshes
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if let Some(rx) = map.get(group_id) {
                Err(rx.clone())
            } else {
                let (tx, rx) = watch::channel(None);
                map.insert(group_id.to_owned(), rx);
                Ok(tx)
            }
        };
        match state {
            Ok(tx) => self.run_group_refresh_leader(group_id, tx).await,
            Err(mut rx) => loop {
                if let Some(done) = *rx.borrow() {
                    return done;
                }
                if rx.changed().await.is_err() {
                    return false;
                }
            },
        }
    }

    async fn run_group_refresh_leader(
        &self,
        group_id: &str,
        tx: watch::Sender<Option<bool>>,
    ) -> bool {
        let ok = self.refresh_group_members(group_id).await;
        {
            let mut map = self
                .inflight_group_refreshes
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            map.remove(group_id);
        }
        let _ = tx.send(Some(ok));
        ok
    }

    async fn refresh_group_members(&self, group_id: &str) -> bool {
        let echo = format!(
            "members:{}:{}:{}",
            self.origin.generation,
            group_id,
            Uuid::new_v4()
        );
        let Ok(payload) = encode_get_group_member_list(group_id, &echo) else {
            return false;
        };
        let now = wall_ms();
        let started_ms = wall_ms();
        match self.call_api(echo, payload).await {
            Ok(resp) => match parse_group_member_list_detailed(&resp) {
                Ok(members) => {
                    let count = members.len();
                    let port = self.hub.port.clone();
                    let origin = self.origin.clone();
                    let gid = group_id.to_owned();
                    let res = tokio::task::spawn_blocking(move || {
                        port.sync_group_members_detailed(&origin, &gid, &members, now)
                    })
                    .await;
                    let ok = matches!(res, Ok(Ok(())));
                    tracing::info!(
                        instance = %self.origin.route.instance,
                        group_id,
                        member_count = count,
                        latency_ms = wall_ms().saturating_sub(started_ms),
                        ok,
                        "group member refresh completed"
                    );
                    ok
                }
                Err(err) => {
                    tracing::warn!(
                        instance = %self.origin.route.instance,
                        group_id,
                        error = %err,
                        latency_ms = wall_ms().saturating_sub(started_ms),
                        "group member list parse failed"
                    );
                    let port = self.hub.port.clone();
                    let origin = self.origin.clone();
                    let gid = group_id.to_owned();
                    let _ = tokio::task::spawn_blocking(move || {
                        port.invalidate_group_members(&origin, &gid, now)
                    })
                    .await;
                    false
                }
            },
            Err(err) => {
                tracing::warn!(
                    instance = %self.origin.route.instance,
                    group_id,
                    error = %err,
                    latency_ms = wall_ms().saturating_sub(started_ms),
                    "group member list API call failed"
                );
                let port = self.hub.port.clone();
                let origin = self.origin.clone();
                let gid = group_id.to_owned();
                let _ = tokio::task::spawn_blocking(move || {
                    port.invalidate_group_members(&origin, &gid, now)
                })
                .await;
                false
            }
        }
    }

    async fn refresh_group_info_singleflight(&self, group_id: &str) -> bool {
        let state = {
            let mut map = self
                .inflight_group_info
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if let Some(rx) = map.get(group_id) {
                Err(rx.clone())
            } else {
                let (tx, rx) = watch::channel(None);
                map.insert(group_id.to_owned(), rx);
                Ok(tx)
            }
        };
        match state {
            Ok(tx) => {
                let ok = self.refresh_group_info(group_id).await;
                {
                    let mut map = self
                        .inflight_group_info
                        .lock()
                        .unwrap_or_else(|e| e.into_inner());
                    map.remove(group_id);
                }
                let _ = tx.send(Some(ok));
                ok
            }
            Err(mut rx) => loop {
                if let Some(done) = *rx.borrow() {
                    return done;
                }
                if rx.changed().await.is_err() {
                    return false;
                }
            },
        }
    }

    async fn refresh_group_info(&self, group_id: &str) -> bool {
        let echo = format!(
            "ginfo:{}:{}:{}",
            self.origin.generation,
            group_id,
            Uuid::new_v4()
        );
        let Ok(payload) = encode_get_group_info(group_id, false, &echo) else {
            return false;
        };
        let started_ms = wall_ms();
        match self.call_api_with_timeout(echo, payload, 5_000).await {
            Ok(resp) => match parse_get_group_info_response(&resp) {
                Ok(info) => {
                    if info.group_name.trim().is_empty() {
                        tracing::debug!(
                            instance = %self.origin.route.instance,
                            group_id,
                            latency_ms = wall_ms().saturating_sub(started_ms),
                            "OneBot get_group_info returned empty group_name"
                        );
                        return false;
                    }
                    let port = self.hub.port.clone();
                    let route = self.origin.route.clone();
                    let gid = group_id.to_owned();
                    let name = info.group_name.clone();
                    let mc = info.member_count;
                    let now = wall_ms();
                    let res = tokio::task::spawn_blocking(move || {
                        port.upsert_group_metadata(&route, &gid, &name, mc, "onebot", now)
                    })
                    .await;
                    let ok = matches!(res, Ok(Ok(())));
                    tracing::info!(
                        instance = %self.origin.route.instance,
                        group_id,
                        member_count = ?mc,
                        latency_ms = wall_ms().saturating_sub(started_ms),
                        ok,
                        "group metadata refresh completed"
                    );
                    ok
                }
                Err(err) => {
                    tracing::debug!(
                        instance = %self.origin.route.instance,
                        group_id,
                        error = %err,
                        latency_ms = wall_ms().saturating_sub(started_ms),
                        "OneBot get_group_info parse failed"
                    );
                    false
                }
            },
            Err(err) => {
                tracing::debug!(
                    instance = %self.origin.route.instance,
                    group_id,
                    error = %err,
                    latency_ms = wall_ms().saturating_sub(started_ms),
                    "OneBot get_group_info call failed"
                );
                false
            }
        }
    }

    async fn expand_forward_segments(&self, msg: &mut silian_protocol::PlatformMessage) {
        static FWD_ECHO_SEQ: AtomicU64 = AtomicU64::new(1);
        let mut expanded_count = 0usize;
        let max_total_images = self.hub.cfg.vision.max_images_per_message.clamp(1, 8);
        let mut total_images = msg
            .segments
            .iter()
            .filter(|s| {
                matches!(
                    s,
                    silian_protocol::Segment::Image(_) | silian_protocol::Segment::ImageRef(_)
                )
            })
            .count();
        let orig_segments = std::mem::take(&mut msg.segments);
        let mut expanded_segments = Vec::with_capacity(orig_segments.len());
        for seg in orig_segments {
            let silian_protocol::Segment::Forward(fid) = seg else {
                expanded_segments.push(seg);
                continue;
            };
            if expanded_count >= 2 {
                expanded_segments.push(silian_protocol::Segment::Text("[合并转发]".into()));
                continue;
            }
            expanded_count += 1;
            let remaining_images = max_total_images.saturating_sub(total_images);
            let echo = format!(
                "fwd-{}-{}",
                self.origin.generation,
                FWD_ECHO_SEQ.fetch_add(1, Ordering::Relaxed)
            );
            let payload = crate::codec::encode_get_forward_msg(&fid, &echo);
            match self.call_api_with_timeout(echo, payload, 5_000).await {
                Ok(resp) => match crate::codec::parse_forward_messages_with_media(
                    &resp,
                    3,
                    20,
                    2_000,
                    remaining_images,
                ) {
                    Ok(parsed) => {
                        expanded_segments.push(silian_protocol::Segment::Text(format!(
                            "[合并转发记录]\n{}",
                            parsed.summary
                        )));
                        total_images = total_images.saturating_add(parsed.images.len());
                        for img in parsed.images {
                            expanded_segments.push(silian_protocol::Segment::Image(img));
                        }
                    }
                    Err(err) => {
                        tracing::debug!(
                            instance = %self.origin.route.instance,
                            forward_id = %fid,
                            error = %err,
                            "forward message parse returned empty or failed; using placeholder"
                        );
                        expanded_segments.push(silian_protocol::Segment::Text("[合并转发]".into()));
                    }
                },
                Err(err) => {
                    tracing::debug!(
                        instance = %self.origin.route.instance,
                        forward_id = %fid,
                        error = %err,
                        "OneBot get_forward_msg call failed; using placeholder"
                    );
                    expanded_segments.push(silian_protocol::Segment::Text("[合并转发]".into()));
                }
            }
        }
        msg.segments = expanded_segments;
    }

    async fn process_business_frame(self: &Arc<Self>, frame: InboundFrame) {
        if !self.hub.is_active(self.origin.generation) {
            let port = self.hub.port.clone();
            let route = self.origin.route.clone();
            let gen_id = self.origin.generation;
            let _ = tokio::task::spawn_blocking(move || {
                port.record_anomaly(
                    &route,
                    gen_id,
                    "stale_generation_frame",
                    "dropped",
                    wall_ms(),
                )
            })
            .await;
            return;
        }
        match frame {
            InboundFrame::MetaEvent {
                sub_type,
                online,
                good,
            } => {
                if sub_type == "heartbeat" {
                    let next_online = match (online, good) {
                        (Some(false), _) | (_, Some(false)) => Some(false),
                        (Some(true), None | Some(true)) => Some(true),
                        _ => None,
                    };
                    if let Some(is_online) = next_online {
                        let prev = self.peer_online.swap(is_online, Ordering::SeqCst);
                        if prev != is_online {
                            let detail =
                                format!("heartbeat status: online={online:?} good={good:?}");
                            if !is_online {
                                tracing::warn!(
                                    instance = %self.origin.route.instance,
                                    self_id = %self.origin.route.self_id,
                                    generation = self.origin.generation,
                                    online = ?online,
                                    good = ?good,
                                    "OneBot peer reported offline in heartbeat; pausing outbound dispatch"
                                );
                                let port = self.hub.port.clone();
                                let route = self.origin.route.clone();
                                let gen_id = self.origin.generation;
                                let _ = tokio::task::spawn_blocking(move || {
                                    port.record_anomaly(
                                        &route,
                                        gen_id,
                                        "peer_offline",
                                        &detail,
                                        wall_ms(),
                                    )
                                })
                                .await;
                            } else {
                                tracing::info!(
                                    instance = %self.origin.route.instance,
                                    self_id = %self.origin.route.self_id,
                                    generation = self.origin.generation,
                                    online = ?online,
                                    good = ?good,
                                    "OneBot peer recovered online in heartbeat; resuming outbound dispatch"
                                );
                                self.hub.outbound_wake.notify_waiters();
                            }
                        }
                    }
                }
                let port = self.hub.port.clone();
                let origin = self.origin.clone();
                let _ = tokio::task::spawn_blocking(move || port.on_heartbeat(&origin, wall_ms()))
                    .await;
            }
            InboundFrame::SelfEcho { detail } => {
                let port = self.hub.port.clone();
                let route = self.origin.route.clone();
                let gen_id = self.origin.generation;
                let _ = tokio::task::spawn_blocking(move || {
                    port.record_anomaly(&route, gen_id, "self_echo", &detail, wall_ms())
                })
                .await;
            }
            InboundFrame::Unsupported { kind, detail } => {
                let port = self.hub.port.clone();
                let route = self.origin.route.clone();
                let gen_id = self.origin.generation;
                let _ = tokio::task::spawn_blocking(move || {
                    port.record_anomaly(&route, gen_id, kind, &detail, wall_ms())
                })
                .await;
            }
            InboundFrame::Message {
                message: mut msg,
                group_name,
            } => {
                // Persist group_name opportunistically if present on inbound group payload,
                // or asynchronously fetch get_group_info once per generation if still missing.
                if let Peer::Group(gid) = &msg.peer {
                    if let Some(gname) = group_name.filter(|s| !s.trim().is_empty()) {
                        let port = self.hub.port.clone();
                        let route = self.origin.route.clone();
                        let gid_owned = gid.clone();
                        let _ = tokio::task::spawn_blocking(move || {
                            port.upsert_group_metadata(
                                &route,
                                &gid_owned,
                                &gname,
                                None,
                                "onebot_msg",
                                wall_ms(),
                            )
                        })
                        .await;
                    } else if !self
                        .hub
                        .port
                        .is_group_metadata_known(&self.origin.route, gid)
                    {
                        let should_fetch = self
                            .group_info_attempted
                            .lock()
                            .map(|mut s| s.insert(gid.clone()))
                            .unwrap_or(false);
                        if should_fetch {
                            let c = self.clone();
                            let gid_owned = gid.clone();
                            tokio::spawn(async move {
                                let _ = c.refresh_group_info_singleflight(&gid_owned).await;
                            });
                        }
                    }
                }
                // CAP-02: expand OneBot v11 peer `forward` segments outside SQLite transaction via bounded RPC.
                // Skip expansion for unauthorized/disabled groups to avoid needless WS RPCs.
                if msg
                    .segments
                    .iter()
                    .any(|s| matches!(s, silian_protocol::Segment::Forward(_)))
                {
                    let allow_forward_expand = match &msg.peer {
                        Peer::Private(_) => true,
                        Peer::Group(gid) => {
                            let port = self.hub.port.clone();
                            let route = self.origin.route.clone();
                            let gid_owned = gid.clone();
                            tokio::task::spawn_blocking(move || {
                                port.enabled_groups(&route)
                                    .map(|groups| groups.iter().any(|g| g == &gid_owned))
                                    .unwrap_or(false)
                            })
                            .await
                            .unwrap_or(false)
                        }
                    };
                    if allow_forward_expand {
                        self.expand_forward_segments(&mut msg).await;
                        if !self.hub.is_active(self.origin.generation) {
                            return;
                        }
                    }
                }
                // Lazy single-flight group membership init: only fires if an enabled chat group
                // has not yet been synced in the active connection generation (e.g. newly enabled
                // group or initial sync timeout). Zero periodic or churn-triggered refreshes!
                if let Peer::Group(gid) = &msg.peer
                    && !self
                        .hub
                        .port
                        .is_group_membership_ready(&self.origin.route, gid)
                {
                    let _ = self.refresh_group_members_singleflight(gid).await;
                    if !self.hub.is_active(self.origin.generation) {
                        return;
                    }
                }
                let port = self.hub.port.clone();
                let origin = self.origin.clone();
                let res =
                    tokio::task::spawn_blocking(move || port.receive_platform(&origin, msg)).await;
                match res {
                    Ok(Ok(_)) => {
                        self.hub.outbound_wake.notify_waiters();
                    }
                    Ok(Err(silian_protocol::Error::Unavailable)) => {
                        let port = self.hub.port.clone();
                        let origin = self.origin.clone();
                        let _ = tokio::task::spawn_blocking(move || {
                            port.on_receive_gap(
                                &origin,
                                wall_ms(),
                                "storage_or_membership_unavailable",
                            )
                        })
                        .await;
                    }
                    Ok(Err(silian_protocol::Error::Unauthorized)) => {
                        // Already logged and recorded by `port.receive_platform` as `unauthorized_peer`.
                    }
                    Ok(Err(e)) => {
                        let port = self.hub.port.clone();
                        let route = self.origin.route.clone();
                        let gen_id = self.origin.generation;
                        let _ = tokio::task::spawn_blocking(move || {
                            port.record_anomaly(
                                &route,
                                gen_id,
                                "ingress_rejected",
                                &format!("{e:?}"),
                                wall_ms(),
                            )
                        })
                        .await;
                    }
                    Err(_) => {}
                }
            }
            InboundFrame::Notice(notice) => {
                if let silian_protocol::PlatformNotice::BotOffline {
                    ref tag,
                    ref message,
                    ..
                } = notice
                {
                    let prev = self.peer_online.swap(false, Ordering::SeqCst);
                    let detail = format!(
                        "bot_offline notice: tag={} message={}",
                        tag.as_deref().unwrap_or(""),
                        message.as_deref().unwrap_or("")
                    );
                    tracing::warn!(
                        instance = %self.origin.route.instance,
                        self_id = %self.origin.route.self_id,
                        generation = self.origin.generation,
                        prev_online = prev,
                        detail = %detail,
                        "OneBot peer sent bot_offline notice; pausing outbound dispatch immediately"
                    );
                    let port = self.hub.port.clone();
                    let route = self.origin.route.clone();
                    let gen_id = self.origin.generation;
                    let _ = tokio::task::spawn_blocking(move || {
                        port.record_anomaly(&route, gen_id, "peer_offline", &detail, wall_ms())
                    })
                    .await;
                }
                // Minimal-RPC invariant: group_increase / group_decrease are applied incrementally
                // in local SQLite without re-fetching get_group_member_list over WS.
                let port = self.hub.port.clone();
                let origin = self.origin.clone();
                let _ =
                    tokio::task::spawn_blocking(move || port.handle_notice(&origin, notice)).await;
            }
            InboundFrame::Ignored | InboundFrame::ActionResponse(_) => {}
        }
    }
}

async fn run_writer(mut writer: WsWriter, mut rx: mpsc::Receiver<WriterCmd>) {
    while let Some(cmd) = rx.recv().await {
        match cmd {
            WriterCmd::Text { payload, ack } => {
                let res = writer.send_text(&payload).await.map_err(|e| e.to_string());
                let failed = res.is_err();
                if let Some(tx) = ack {
                    let _ = tx.send(res);
                }
                if failed {
                    break;
                }
            }
            WriterCmd::Pong(data) => {
                if writer.send_pong(&data).await.is_err() {
                    break;
                }
            }
            WriterCmd::Close(ack) => {
                let _ = writer.send_close().await;
                if let Some(tx) = ack {
                    let _ = tx.send(());
                }
                break;
            }
        }
    }
}

async fn run_outbound_loop(ctx: Arc<ConnCtx>) {
    loop {
        if !ctx.hub.is_active(ctx.origin.generation) {
            break;
        }
        if !ctx.peer_online.load(Ordering::SeqCst) {
            tokio::select! {
                _ = ctx.stop.notified() => break,
                _ = ctx.hub.outbound_wake.notified() => {}
                _ = tokio::time::sleep(Duration::from_millis(250)) => {}
            }
            continue;
        }
        let port = ctx.hub.port.clone();
        let origin = ctx.origin.clone();
        let claimed = tokio::task::spawn_blocking(move || port.claim_outbound(&origin, wall_ms()))
            .await
            .ok()
            .and_then(Result::ok)
            .flatten();

        let Some(attempt) = claimed else {
            tokio::select! {
                _ = ctx.stop.notified() => break,
                _ = ctx.hub.outbound_wake.notified() => {}
                _ = tokio::time::sleep(Duration::from_millis(500)) => {}
            }
            continue;
        };

        // Refresh group membership OUTSIDE SQLite transaction before preparing socket handoff.
        if attempt.needs_member_refresh
            && let Peer::Group(gid) = &attempt.peer
        {
            let _ = ctx.refresh_group_members_singleflight(gid).await;
        }

        if !ctx.hub.is_active(ctx.origin.generation) {
            break;
        }

        let echo = match attempt.part_index {
            Some(pidx) => format!(
                "ob-{}-{}-p{}-{}",
                ctx.origin.generation, attempt.action, pidx, attempt.number
            ),
            None => format!(
                "ob-{}-{}-{}",
                ctx.origin.generation, attempt.action, attempt.number
            ),
        };
        let port = ctx.hub.port.clone();
        let origin = ctx.origin.clone();
        let act = attempt.action.clone();
        let part_index = attempt.part_index;
        let num = attempt.number;
        let echo_clone = echo.clone();
        let prepared = tokio::task::spawn_blocking(move || {
            port.prepare_outbound_part(&origin, &act, part_index, num, &echo_clone, wall_ms())
        })
        .await;

        let Ok(Ok(Some(dispatch))) = prepared else {
            continue;
        };

        let frame_json = match encode_send_segments(
            &dispatch.peer,
            &dispatch.text,
            &dispatch.segments,
            &dispatch.echo,
            &ctx.hub.cfg.outbound_media,
        ) {
            Ok(f) => f,
            Err(err_detail) => {
                let port = ctx.hub.port.clone();
                let origin = ctx.origin.clone();
                let echo_err = dispatch.echo.clone();
                let route = ctx.origin.route.clone();
                let gen_id = ctx.origin.generation;
                let detail_for_anom = err_detail.clone();
                let _ = tokio::task::spawn_blocking(move || {
                    let _ = port.record_anomaly(
                        &route,
                        gen_id,
                        "outbound_encode_rejected",
                        &detail_for_anom,
                        wall_ms(),
                    );
                    port.settle_outbound(
                        &origin,
                        &echo_err,
                        OutboundReceipt::NotExecuted {
                            retryable: false,
                            status: "encode_error".into(),
                            retcode: -1,
                            detail: err_detail,
                        },
                        wall_ms(),
                    )
                })
                .await;
                continue;
            }
        };

        let settled_flag = Arc::new(AtomicBool::new(false));
        {
            let mut map = ctx.send_settled.lock().unwrap_or_else(|e| e.into_inner());
            map.insert(dispatch.echo.clone(), settled_flag.clone());
        }

        let (ack_tx, ack_rx) = oneshot::channel();
        if ctx
            .writer_tx
            .send(WriterCmd::Text {
                payload: frame_json,
                ack: Some(ack_tx),
            })
            .await
            .is_err()
        {
            // Proven locally that bytes never reached the socket!
            settled_flag.store(true, Ordering::SeqCst);
            if let Ok(mut map) = ctx.send_settled.lock() {
                map.remove(&dispatch.echo);
            }
            let port = ctx.hub.port.clone();
            let origin = ctx.origin.clone();
            let echo_fail = dispatch.echo.clone();
            let _ = tokio::task::spawn_blocking(move || {
                port.settle_outbound(
                    &origin,
                    &echo_fail,
                    OutboundReceipt::NotExecuted {
                        retryable: true,
                        status: "local_error".into(),
                        retcode: -1,
                        detail: "writer_closed_before_handoff".into(),
                    },
                    wall_ms(),
                )
            })
            .await;
            break;
        }

        match ack_rx.await {
            Ok(Ok(())) => {
                // Handoff succeeded: do NOT block waiting for platform response!
                // Spawn an independent timeout watcher so concurrent sends proceed immediately.
                let timeout_ms = ctx.hub.cfg.action_timeout_ms;
                let port = ctx.hub.port.clone();
                let origin = ctx.origin.clone();
                let echo_to = dispatch.echo.clone();
                let ctx_to = ctx.clone();
                tokio::spawn(async move {
                    tokio::time::sleep(Duration::from_millis(timeout_ms)).await;
                    if !settled_flag.swap(true, Ordering::SeqCst) {
                        if let Ok(mut map) = ctx_to.send_settled.lock() {
                            map.remove(&echo_to);
                        }
                        let _ = tokio::task::spawn_blocking(move || {
                            port.settle_outbound(
                                &origin,
                                &echo_to,
                                OutboundReceipt::Unknown {
                                    status: "timeout".into(),
                                    retcode: -3,
                                    detail: "action_response_timeout".into(),
                                },
                                wall_ms(),
                            )
                        })
                        .await;
                    }
                });
            }
            Ok(Err(io_err)) => {
                // Ambiguous socket write failure: mark Unknown, never auto-resend!
                settled_flag.store(true, Ordering::SeqCst);
                if let Ok(mut map) = ctx.send_settled.lock() {
                    map.remove(&dispatch.echo);
                }
                let port = ctx.hub.port.clone();
                let origin = ctx.origin.clone();
                let echo_err = dispatch.echo.clone();
                let _ = tokio::task::spawn_blocking(move || {
                    port.settle_outbound(
                        &origin,
                        &echo_err,
                        OutboundReceipt::Unknown {
                            status: "io_error".into(),
                            retcode: -2,
                            detail: io_err,
                        },
                        wall_ms(),
                    )
                })
                .await;
                break;
            }
            Err(_) => {
                settled_flag.store(true, Ordering::SeqCst);
                if let Ok(mut map) = ctx.send_settled.lock() {
                    map.remove(&dispatch.echo);
                }
                let port = ctx.hub.port.clone();
                let origin = ctx.origin.clone();
                let echo_err = dispatch.echo.clone();
                let _ = tokio::task::spawn_blocking(move || {
                    port.settle_outbound(
                        &origin,
                        &echo_err,
                        OutboundReceipt::Unknown {
                            status: "writer_dropped".into(),
                            retcode: -2,
                            detail: "writer_dropped_during_handoff".into(),
                        },
                        wall_ms(),
                    )
                })
                .await;
                break;
            }
        }
    }
}

async fn handle_connection(hub: Arc<RouteHub>, stream: tokio::net::TcpStream) {
    let upgraded = accept_upgrade(
        stream,
        &hub.cfg.path,
        &hub.cfg.token,
        &hub.cfg.route.self_id,
        &hub.cfg.client_role,
    )
    .await;

    let (reader, writer) = match upgraded {
        Ok(pair) => pair,
        Err(HandshakeReject::Http(code, detail)) => {
            tracing::warn!(
                instance = %hub.cfg.route.instance,
                status = code,
                detail = %detail,
                "OneBot WS handshake rejected"
            );
            let port = hub.port.clone();
            let route = hub.cfg.route.clone();
            let _ = tokio::task::spawn_blocking(move || {
                port.record_anomaly(
                    &route,
                    0,
                    &format!("handshake_reject_{code}"),
                    &detail,
                    wall_ms(),
                )
            })
            .await;
            return;
        }
        Err(HandshakeReject::Io(_)) => return,
    };

    let gen_id = hub.next_gen.fetch_add(1, Ordering::SeqCst);
    let origin = Origin {
        route: hub.cfg.route.clone(),
        generation: gen_id,
    };
    let (writer_tx, writer_rx) = mpsc::channel(128);
    let (refresh_tx, mut refresh_rx) = mpsc::unbounded_channel::<String>();
    let (fetch_media_tx, mut fetch_media_rx) = mpsc::unbounded_channel::<FetchMediaCmd>();
    let (api_tx, mut api_rx) = mpsc::unbounded_channel::<GenericApiCmd>();
    let stop = Arc::new(Notify::new());
    let peer_online = Arc::new(AtomicBool::new(true));
    let ctx = Arc::new(ConnCtx {
        hub: hub.clone(),
        origin: origin.clone(),
        writer_tx: writer_tx.clone(),
        api_waiters: Mutex::new(HashMap::new()),
        send_settled: Mutex::new(HashMap::new()),
        inflight_group_refreshes: Mutex::new(HashMap::new()),
        inflight_group_info: Mutex::new(HashMap::new()),
        group_info_attempted: Mutex::new(HashSet::new()),
        ready: AtomicBool::new(false),
        peer_online: peer_online.clone(),
        pending_frames: Mutex::new(VecDeque::new()),
        stop: stop.clone(),
    });

    tokio::spawn(run_writer(writer, writer_rx));

    // Hot group member refresh, on-demand image fetch & generic OneBot API listeners.
    {
        let rctx = ctx.clone();
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = rctx.stop.notified() => break,
                    maybe_gid = refresh_rx.recv() => {
                        let Some(gid) = maybe_gid else { break };
                        let c = rctx.clone();
                        tokio::spawn(async move {
                            let _ = c.refresh_group_members(&gid).await;
                            if !c.hub.port.is_group_metadata_known(&c.origin.route, &gid) {
                                let _ = c.refresh_group_info_singleflight(&gid).await;
                            }
                        });
                    }
                    maybe_cmd = fetch_media_rx.recv() => {
                        let Some(cmd) = maybe_cmd else { break };
                        let c = rctx.clone();
                        tokio::spawn(async move {
                            c.fetch_image_via_api(cmd).await;
                        });
                    }
                    maybe_api = api_rx.recv() => {
                        let Some(cmd) = maybe_api else { break };
                        let c = rctx.clone();
                        tokio::spawn(async move {
                            c.generic_api_via_ws(cmd).await;
                        });
                    }
                }
            }
        });
    }

    // Independent init task: call get_login_info -> verify account -> atomically install active generation ->
    // refresh enabled groups -> drain bounded pre-ready frames in arrival order -> start outbound dispatcher.
    let init_ctx = ctx.clone();
    tokio::spawn(async move {
        let login_echo = format!("login:{gen_id}:{}", Uuid::new_v4());
        let payload = encode_get_login_info(&login_echo);
        let login_ok = match init_ctx.call_api(login_echo, payload).await {
            Ok(resp) => match parse_login_info_user_id(&resp) {
                Ok(uid) if uid == init_ctx.origin.route.self_id => true,
                Ok(uid) => {
                    let port = init_ctx.hub.port.clone();
                    let route = init_ctx.origin.route.clone();
                    let _ = tokio::task::spawn_blocking(move || {
                        port.record_anomaly(
                            &route,
                            gen_id,
                            "login_info_mismatch",
                            &format!("got_user_id={uid}"),
                            wall_ms(),
                        )
                    })
                    .await;
                    false
                }
                Err(e) => {
                    let port = init_ctx.hub.port.clone();
                    let route = init_ctx.origin.route.clone();
                    let _ = tokio::task::spawn_blocking(move || {
                        port.record_anomaly(&route, gen_id, "login_info_invalid", &e, wall_ms())
                    })
                    .await;
                    false
                }
            },
            Err(e) => {
                let port = init_ctx.hub.port.clone();
                let route = init_ctx.origin.route.clone();
                let _ = tokio::task::spawn_blocking(move || {
                    port.record_anomaly(&route, gen_id, "login_info_failed", &e, wall_ms())
                })
                .await;
                false
            }
        };

        if !login_ok {
            if let Ok(mut pending) = init_ctx.pending_frames.lock() {
                pending.clear();
            }
            let _ = init_ctx.writer_tx.send(WriterCmd::Close(None)).await;
            return;
        }

        // Atomically promote this connection to active and seal any older generation.
        tracing::info!(
            instance = %init_ctx.origin.route.instance,
            self_id = %init_ctx.origin.route.self_id,
            generation = gen_id,
            "OneBot connection verified and active"
        );
        init_ctx.hub.install_active(
            init_ctx.origin.clone(),
            init_ctx.writer_tx.clone(),
            refresh_tx,
            fetch_media_tx,
            api_tx,
            init_ctx.peer_online.clone(),
            init_ctx.stop.clone(),
        );
        {
            let port = init_ctx.hub.port.clone();
            let origin = init_ctx.origin.clone();
            let res =
                tokio::task::spawn_blocking(move || port.on_connection_ready(&origin, wall_ms()))
                    .await;
            if !matches!(res, Ok(Ok(()))) {
                init_ctx.hub.clear_if_active(gen_id);
                let _ = init_ctx.writer_tx.send(WriterCmd::Close(None)).await;
                return;
            }
        }

        // Refresh all enabled groups (static config + dynamic DB allowlist) before draining
        // pre-ready frames so buffered group messages see fresh membership proofs after reconnect/restart.
        let mut groups_to_refresh: std::collections::BTreeSet<String> =
            init_ctx.hub.cfg.enabled_groups.iter().cloned().collect();
        {
            let port = init_ctx.hub.port.clone();
            let route = init_ctx.origin.route.clone();
            if let Ok(Ok(dynamic_groups)) =
                tokio::task::spawn_blocking(move || port.enabled_groups(&route)).await
            {
                groups_to_refresh.extend(dynamic_groups);
            }
        }
        for (idx, gid) in groups_to_refresh.iter().enumerate() {
            if idx > 0 {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            let _ = init_ctx.refresh_group_members(gid).await;
        }

        init_ctx.ready.store(true, Ordering::SeqCst);

        // Asynchronously populate missing group names via `get_group_info` after marking ready
        // so handshake and member verification are never delayed if a peer does not answer.
        if !groups_to_refresh.is_empty() {
            let meta_ctx = init_ctx.clone();
            let meta_groups: Vec<String> = groups_to_refresh.iter().cloned().collect();
            tokio::spawn(async move {
                let mut fetched = 0usize;
                for gid in meta_groups {
                    if !meta_ctx.hub.is_active(meta_ctx.origin.generation) {
                        break;
                    }
                    if meta_ctx
                        .hub
                        .port
                        .is_group_metadata_known(&meta_ctx.origin.route, &gid)
                    {
                        continue;
                    }
                    if let Ok(mut attempted) = meta_ctx.group_info_attempted.lock() {
                        attempted.insert(gid.clone());
                    }
                    if fetched > 0 {
                        tokio::time::sleep(Duration::from_millis(50)).await;
                    }
                    let _ = meta_ctx.refresh_group_info_singleflight(&gid).await;
                    fetched += 1;
                }
            });
        }

        // Drain pre-ready frames in exact arrival order.
        loop {
            let next_frame = {
                let mut q = init_ctx
                    .pending_frames
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                q.pop_front()
            };
            let Some(frame) = next_frame else { break };
            init_ctx.process_business_frame(frame).await;
        }

        // Start concurrent outbound dispatcher loop for this active generation.
        tokio::spawn(run_outbound_loop(init_ctx));
    });

    // Non-blocking reader loop: dispatches action responses & pongs immediately and spawns
    // business frame processing so SQLite/model/member calls NEVER stall the WS reader!
    let mut reader: WsReader = reader;
    let max_bytes = hub.cfg.max_frame_bytes;
    let close_reason = loop {
        match timeout(Duration::from_secs(120), reader.read_message(max_bytes)).await {
            Err(_) => break "read_idle_timeout".to_owned(),
            Ok(Ok(WsMessage::Ping(data))) => {
                let _ = writer_tx.try_send(WriterCmd::Pong(data));
            }
            Ok(Ok(WsMessage::Pong(_))) => {
                if ctx.ready.load(Ordering::SeqCst) {
                    let port = hub.port.clone();
                    let origin = origin.clone();
                    tokio::spawn(async move {
                        let _ = tokio::task::spawn_blocking(move || {
                            port.on_heartbeat(&origin, wall_ms())
                        })
                        .await;
                    });
                }
            }
            Ok(Ok(WsMessage::Close)) => break "peer_close".to_owned(),
            Ok(Ok(WsMessage::Text(raw))) => match parse_frame(&raw, &origin.route) {
                Ok(InboundFrame::ActionResponse(resp)) => {
                    let waiter = {
                        let mut map = ctx.api_waiters.lock().unwrap_or_else(|e| e.into_inner());
                        map.remove(&resp.echo)
                    };
                    if let Some(tx) = waiter {
                        let _ = tx.send(resp);
                    } else {
                        // Outbound send receipt or unmatched/late echo: mark settled flag and settle off-reader.
                        if let Ok(mut map) = ctx.send_settled.lock()
                            && let Some(flag) = map.remove(&resp.echo)
                        {
                            flag.store(true, Ordering::SeqCst);
                        }
                        let port = hub.port.clone();
                        let wake = hub.outbound_wake.clone();
                        let origin = origin.clone();
                        let echo = resp.echo.clone();
                        let receipt = classify_send_response(&resp);
                        tokio::spawn(async move {
                            let _ = tokio::task::spawn_blocking(move || {
                                port.settle_outbound(&origin, &echo, receipt, wall_ms())
                            })
                            .await;
                            wake.notify_waiters();
                        });
                    }
                }
                Ok(frame) => {
                    if ctx.ready.load(Ordering::SeqCst) {
                        let c = ctx.clone();
                        tokio::spawn(async move {
                            c.process_business_frame(frame).await;
                        });
                    } else {
                        let overflow = {
                            let mut q =
                                ctx.pending_frames.lock().unwrap_or_else(|e| e.into_inner());
                            if q.len() >= hub.cfg.max_pending_frames {
                                true
                            } else {
                                q.push_back(frame);
                                false
                            }
                        };
                        if overflow {
                            let port = hub.port.clone();
                            let origin = origin.clone();
                            tokio::spawn(async move {
                                let _ = tokio::task::spawn_blocking(move || {
                                    port.on_receive_gap(
                                        &origin,
                                        wall_ms(),
                                        "pre_ready_buffer_overflow",
                                    )
                                })
                                .await;
                            });
                        }
                    }
                }
                Err((kind, detail)) => {
                    let port = hub.port.clone();
                    let route = origin.route.clone();
                    tokio::spawn(async move {
                        let _ = tokio::task::spawn_blocking(move || {
                            port.record_anomaly(&route, gen_id, kind, &detail, wall_ms())
                        })
                        .await;
                    });
                }
            },
            Ok(Err(e)) => break format!("read_err:{e}"),
        }
    };

    // Connection closed: wake any pending API waiters, close writer, and record gap if still active.
    if let Ok(mut waiters) = ctx.api_waiters.lock() {
        waiters.clear();
    }
    if let Ok(mut settled) = ctx.send_settled.lock() {
        settled.clear();
    }
    if let Ok(mut inflight) = ctx.inflight_group_refreshes.lock() {
        inflight.clear();
    }
    if let Ok(mut inflight_info) = ctx.inflight_group_info.lock() {
        inflight_info.clear();
    }
    ctx.stop.notify_waiters();
    let _ = writer_tx.try_send(WriterCmd::Close(None));
    if hub.clear_if_active(gen_id) {
        let port = hub.port.clone();
        let origin = origin.clone();
        let _ = tokio::task::spawn_blocking(move || {
            port.on_connection_closed(&origin, wall_ms(), &close_reason)
        })
        .await;
    }
}

pub struct ServerHandle {
    pub local_addr: SocketAddr,
    pub control: Arc<dyn ChannelControl>,
    pub adapter: Arc<OneBotChannel>,
    join: Option<tokio::task::JoinHandle<()>>,
}

impl ServerHandle {
    pub async fn shutdown(self) {
        self.shutdown_graceful("server_shutdown").await;
    }

    pub async fn shutdown_graceful(mut self, reason: &str) {
        self.adapter.request_shutdown(reason);
        if let Some(j) = self.join.take() {
            let _ = j.await;
        }
    }
}

pub async fn start(
    cfg: ValidatedOneBotConfig,
    port: Arc<dyn OneBotPort>,
) -> std::io::Result<ServerHandle> {
    let listener = TcpListener::bind(cfg.listen).await?;
    let local_addr = listener.local_addr()?;
    let base_gen = port.current_generation(&cfg.route).unwrap_or(0);
    let social_feed = Arc::new(SocialFeedClient::from_env(cfg.route.self_id.clone()));
    let hub = Arc::new(RouteHub {
        cfg,
        port,
        next_gen: AtomicU64::new(base_gen.saturating_add(1)),
        active: Mutex::new(None),
        outbound_wake: Arc::new(Notify::new()),
        social_feed,
    });
    let control: Arc<dyn ChannelControl> = Arc::new(RouteControl {
        hub: Arc::downgrade(&hub),
        instance: hub.cfg.route.instance.clone(),
        self_id: hub.cfg.route.self_id.clone(),
        listen: local_addr.to_string(),
    });
    let (shutdown_tx, mut shutdown_rx) = oneshot::channel::<String>();
    let adapter = Arc::new(OneBotChannel {
        descriptor: OneBotChannel::descriptor_for(&hub.cfg.route.instance),
        control: control.clone(),
        shutdown_tx: Mutex::new(Some(shutdown_tx)),
    });
    let join = tokio::spawn(async move {
        let shutdown_reason = loop {
            tokio::select! {
                res = &mut shutdown_rx => {
                    break res.unwrap_or_else(|_| "server_shutdown".to_owned());
                }
                accepted = listener.accept() => {
                    match accepted {
                        Ok((stream, _)) => {
                            let h = hub.clone();
                            tokio::spawn(handle_connection(h, stream));
                        }
                        Err(_) => break "listener_error".to_owned(),
                    }
                }
            }
        };
        drop(listener);
        let active_conn = hub.active.lock().ok().and_then(|mut guard| guard.take());
        if let Some(conn) = active_conn {
            conn.stop.notify_waiters();
            let (ack_tx, ack_rx) = oneshot::channel();
            if timeout(
                Duration::from_millis(200),
                conn.writer_tx.send(WriterCmd::Close(Some(ack_tx))),
            )
            .await
            .is_ok()
            {
                let _ = timeout(Duration::from_millis(300), ack_rx).await;
            }
            let port = hub.port.clone();
            let origin = conn.origin;
            let _ = tokio::task::spawn_blocking(move || {
                port.on_connection_closed(&origin, wall_ms(), &shutdown_reason)
            })
            .await;
        }
    });
    Ok(ServerHandle {
        local_addr,
        control,
        adapter,
        join: Some(join),
    })
}

async fn wait_for_shutdown_signal() {
    #[cfg(unix)]
    {
        let mut sigterm =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).ok();
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = async {
                if let Some(ref mut s) = sigterm {
                    s.recv().await;
                } else {
                    std::future::pending::<()>().await;
                }
            } => {}
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

pub async fn serve(
    cfg: ValidatedOneBotConfig,
    port: Arc<dyn OneBotPort>,
    dir: &std::path::Path,
) -> std::io::Result<()> {
    let path = cfg.path.clone();
    let instance = cfg.route.instance.clone();
    let self_id = cfg.route.self_id.clone();
    let mut handle = start(cfg, port).await?;
    println!(
        "ws://{}{}  instance={} self_id={} dir={}",
        handle.local_addr,
        path,
        instance,
        self_id,
        dir.display()
    );
    let _ = std::io::Write::flush(&mut std::io::stdout());
    let Some(mut join) = handle.join.take() else {
        return Ok(());
    };
    tokio::select! {
        _ = &mut join => {}
        _ = wait_for_shutdown_signal() => {
            handle.adapter.request_shutdown("server_shutdown");
            let _ = timeout(Duration::from_millis(1500), join).await;
        }
    }
    Ok(())
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::string_slice
)]
mod tests {
    use super::*;
    use crate::config::ValidatedLoggingConfig;
    use serde_json::{Value, json};
    use silian_protocol::{
        ChannelAdminConfig, ChannelIngress, ChatBatchingConfig, GlobalSocialConfig,
        GroupGateConfig, Ingress, KnowledgeConfig, MemoryInfraConfig, OutboundAttempt,
        OutboundMediaConfig, PlatformMessage, PluginsConfig, ProactiveCompanionConfig, Route,
        SegmentedReplyConfig, SocialFeedConfig, ToolConfig, VisionConfig, WorldLifeConfig,
    };
    use std::sync::atomic::AtomicUsize;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    struct TestPort {
        group_ready: Mutex<std::collections::HashSet<String>>,
        received_msgs: Mutex<Vec<String>>,
        received_segments: Mutex<Vec<Vec<silian_protocol::Segment>>>,
        received_notices: AtomicUsize,
        receive_gaps: AtomicUsize,
        member_sync_calls: AtomicUsize,
        anomalies: Mutex<Vec<(String, String)>>,
        pending_outbound: Mutex<VecDeque<(String, Peer, String)>>,
        prepared_outbound: Mutex<HashMap<String, (Peer, String)>>,
        settled_outbound: Mutex<Vec<(String, OutboundReceipt)>>,
    }

    impl TestPort {
        fn new() -> Self {
            Self {
                group_ready: Mutex::new(std::collections::HashSet::new()),
                received_msgs: Mutex::new(Vec::new()),
                received_segments: Mutex::new(Vec::new()),
                received_notices: AtomicUsize::new(0),
                receive_gaps: AtomicUsize::new(0),
                member_sync_calls: AtomicUsize::new(0),
                anomalies: Mutex::new(Vec::new()),
                pending_outbound: Mutex::new(VecDeque::new()),
                prepared_outbound: Mutex::new(HashMap::new()),
                settled_outbound: Mutex::new(Vec::new()),
            }
        }
    }

    impl ChannelIngress for TestPort {
        fn receive_platform(
            &self,
            origin: &Origin,
            msg: PlatformMessage,
        ) -> Result<Ingress, ProtoError> {
            if let Peer::Group(gid) = &msg.peer {
                if gid != "2001" {
                    return Err(ProtoError::Unauthorized);
                }
                let valid = self.is_group_membership_ready(&origin.route, gid);
                if !valid {
                    return Err(ProtoError::Unavailable);
                }
            }
            self.received_msgs.lock().unwrap().push(msg.message_id);
            self.received_segments.lock().unwrap().push(msg.segments);
            Ok(Ingress::Ignored)
        }

        fn handle_notice(
            &self,
            _origin: &Origin,
            _notice: silian_protocol::PlatformNotice,
        ) -> Result<(), ProtoError> {
            self.received_notices.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
    }

    impl OneBotPort for TestPort {
        fn enabled_groups(&self, _route: &Route) -> Result<Vec<String>, ProtoError> {
            Ok(vec!["2001".into()])
        }

        fn is_group_membership_ready(&self, _route: &Route, group_id: &str) -> bool {
            if group_id != "2001" {
                return true;
            }
            self.group_ready.lock().unwrap().contains(group_id)
        }

        fn on_connection_ready(&self, _origin: &Origin, _at_ms: i64) -> Result<(), ProtoError> {
            Ok(())
        }

        fn on_connection_closed(
            &self,
            _origin: &Origin,
            _at_ms: i64,
            _reason: &str,
        ) -> Result<(), ProtoError> {
            Ok(())
        }

        fn on_heartbeat(&self, _origin: &Origin, _at_ms: i64) -> Result<(), ProtoError> {
            Ok(())
        }

        fn on_receive_gap(
            &self,
            _origin: &Origin,
            _at_ms: i64,
            _reason: &str,
        ) -> Result<(), ProtoError> {
            self.receive_gaps.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }

        fn sync_group_members(
            &self,
            _origin: &Origin,
            group_id: &str,
            _members: &[String],
            _at_ms: i64,
        ) -> Result<(), ProtoError> {
            self.member_sync_calls.fetch_add(1, Ordering::SeqCst);
            self.group_ready.lock().unwrap().insert(group_id.to_owned());
            Ok(())
        }

        fn invalidate_group_members(
            &self,
            _origin: &Origin,
            group_id: &str,
            _at_ms: i64,
        ) -> Result<(), ProtoError> {
            self.group_ready.lock().unwrap().remove(group_id);
            Ok(())
        }

        fn claim_outbound(
            &self,
            _origin: &Origin,
            _now_ms: i64,
        ) -> Result<Option<OutboundAttempt>, ProtoError> {
            let mut q = self.pending_outbound.lock().unwrap();
            let Some((action, peer, text)) = q.pop_front() else {
                return Ok(None);
            };
            self.prepared_outbound
                .lock()
                .unwrap()
                .insert(action.clone(), (peer.clone(), text));
            Ok(Some(OutboundAttempt {
                action,
                number: 1,
                term: 1,
                peer,
                needs_member_refresh: false,
                part_index: None,
            }))
        }

        fn prepare_outbound(
            &self,
            _origin: &Origin,
            action: &str,
            number: i64,
            echo: &str,
            _now_ms: i64,
        ) -> Result<Option<silian_protocol::OutboundDispatch>, ProtoError> {
            let Some((peer, text)) = self.prepared_outbound.lock().unwrap().remove(action) else {
                return Ok(None);
            };
            Ok(Some(silian_protocol::OutboundDispatch {
                action: action.to_owned(),
                number,
                peer,
                message_id: format!("msg-{action}"),
                text,
                segments: Vec::new(),
                echo: echo.to_owned(),
                part_index: None,
                part_total: None,
            }))
        }

        fn prepare_outbound_part(
            &self,
            origin: &Origin,
            action: &str,
            part_index: Option<u32>,
            number: i64,
            echo: &str,
            now_ms: i64,
        ) -> Result<Option<silian_protocol::OutboundDispatch>, ProtoError> {
            if part_index.is_some() {
                return Ok(None);
            }
            self.prepare_outbound(origin, action, number, echo, now_ms)
        }

        fn settle_outbound(
            &self,
            _origin: &Origin,
            echo: &str,
            receipt: OutboundReceipt,
            _now_ms: i64,
        ) -> Result<(), ProtoError> {
            self.settled_outbound
                .lock()
                .unwrap()
                .push((echo.to_owned(), receipt));
            Ok(())
        }

        fn record_anomaly(
            &self,
            _route: &Route,
            _generation: u64,
            kind: &str,
            detail: &str,
            _at_ms: i64,
        ) -> Result<(), ProtoError> {
            self.anomalies
                .lock()
                .unwrap()
                .push((kind.to_owned(), detail.to_owned()));
            Ok(())
        }
    }

    fn make_test_cfg(allowed_outbound_roots: Vec<String>) -> ValidatedOneBotConfig {
        let mut memory = crate::config::MemoryRuntimeConfig::default();
        let _ = MemoryInfraConfig::default();
        memory.auto_embed = false;
        ValidatedOneBotConfig {
            route: Route {
                instance: "qq-test".into(),
                self_id: "9000".into(),
            },
            listen: "127.0.0.1:0".parse().unwrap(),
            path: "/ws".into(),
            token: "test-secret-token-123456".into(),
            client_role: "Universal".into(),
            owner_ids: vec!["1001".into()],
            private_chat_enabled: true,
            private_peers: vec!["1001".into()],
            enabled_groups: vec!["2001".into()],
            provider: None,
            action_timeout_ms: 5_000,
            max_pending_frames: 64,
            max_frame_bytes: 262_144,
            group_require_mention: false,
            group_cooldown_ms: 0,
            batching: ChatBatchingConfig::default(),
            persona: None,
            memory,
            admin: None,
            logging: ValidatedLoggingConfig {
                dir: None,
                level: "info".into(),
                max_file_bytes: 1_048_576,
                max_files: 3,
                wire_debug: false,
            },
            segmented_reply: SegmentedReplyConfig::default(),
            global_social: GlobalSocialConfig::default(),
            tools: ToolConfig::default(),
            vision: VisionConfig::default(),
            world_life: WorldLifeConfig::default(),
            proactive_companion: ProactiveCompanionConfig::default(),
            outbound_media: OutboundMediaConfig {
                allowed_outbound_roots,
                max_image_bytes: 10 * 1024 * 1024,
                max_images_per_message: 4,
                ..OutboundMediaConfig::default()
            },
            channel_admin: ChannelAdminConfig::default(),
            social_feed: SocialFeedConfig::default(),
            plugins: PluginsConfig::default(),
            group_gate: GroupGateConfig::default(),
            knowledge: KnowledgeConfig::default(),
        }
    }

    async fn connect_ws_client(addr: SocketAddr) -> (tokio::net::TcpStream, Vec<u8>) {
        let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
        let req = format!(
            "GET /ws HTTP/1.1\r\nHost: {addr}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\nAuthorization: Bearer test-secret-token-123456\r\nX-Self-ID: 9000\r\nX-Client-Role: Universal\r\n\r\n"
        );
        stream.write_all(req.as_bytes()).await.unwrap();
        let mut buf = Vec::new();
        let mut tmp = [0u8; 512];
        let header_end = loop {
            let n = stream.read(&mut tmp).await.unwrap();
            assert!(n > 0);
            buf.extend_from_slice(&tmp[..n]);
            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                break pos;
            }
        };
        let head = std::str::from_utf8(&buf[..header_end]).unwrap();
        assert!(
            head.starts_with("HTTP/1.1 101"),
            "unexpected handshake: {head}"
        );
        let leftover = buf[header_end + 4..].to_vec();
        (stream, leftover)
    }

    async fn send_client_text(stream: &mut tokio::net::TcpStream, text: &str) {
        let payload = text.as_bytes();
        let mask = [0x12u8, 0x34, 0x56, 0x78];
        let mut frame = Vec::with_capacity(payload.len() + 14);
        frame.push(0x81);
        if payload.len() <= 125 {
            frame.push(0x80 | (payload.len() as u8));
        } else {
            frame.push(0x80 | 126);
            frame.extend_from_slice(&(payload.len() as u16).to_be_bytes());
        }
        frame.extend_from_slice(&mask);
        for (i, &b) in payload.iter().enumerate() {
            frame.push(b ^ mask[i % 4]);
        }
        stream.write_all(&frame).await.unwrap();
    }

    async fn read_server_text(stream: &mut tokio::net::TcpStream, buf: &mut Vec<u8>) -> Value {
        async fn need(stream: &mut tokio::net::TcpStream, buf: &mut Vec<u8>, n: usize) {
            let mut tmp = [0u8; 1024];
            while buf.len() < n {
                let got = stream.read(&mut tmp).await.unwrap();
                assert!(got > 0, "unexpected eof");
                buf.extend_from_slice(&tmp[..got]);
            }
        }
        need(stream, buf, 2).await;
        let len7 = (buf[1] & 0x7f) as usize;
        let (hdr_len, payload_len) = if len7 <= 125 {
            (2, len7)
        } else if len7 == 126 {
            need(stream, buf, 4).await;
            (4, u16::from_be_bytes([buf[2], buf[3]]) as usize)
        } else {
            need(stream, buf, 10).await;
            let v = u64::from_be_bytes(buf[2..10].try_into().unwrap()) as usize;
            (10, v)
        };
        need(stream, buf, hdr_len + payload_len).await;
        let payload = buf[hdr_len..hdr_len + payload_len].to_vec();
        buf.drain(..hdr_len + payload_len);
        serde_json::from_slice(&payload).unwrap()
    }

    #[tokio::test]
    async fn minimal_rpc_zero_periodic_and_zero_churn_group_member_refetch() {
        let port = Arc::new(TestPort::new());
        let cfg = make_test_cfg(Vec::new());
        let handle = start(cfg, port.clone()).await.unwrap();

        let (mut ws, mut rx_buf) = connect_ws_client(handle.local_addr).await;

        // 1. Answer handshake 1 x get_login_info
        let login_req = read_server_text(&mut ws, &mut rx_buf).await;
        assert_eq!(login_req["action"], "get_login_info");
        send_client_text(
            &mut ws,
            &json!({
                "status": "ok",
                "retcode": 0,
                "data": { "user_id": 9000, "nickname": "Bot" },
                "echo": login_req["echo"]
            })
            .to_string(),
        )
        .await;

        // 2. Answer initial 1 x get_group_member_list for enabled chat group 2001
        let init_mem_req = read_server_text(&mut ws, &mut rx_buf).await;
        assert_eq!(init_mem_req["action"], "get_group_member_list");
        send_client_text(
            &mut ws,
            &json!({
                "status": "ok",
                "retcode": 0,
                "data": [
                    { "user_id": 9000, "nickname": "Bot", "card": "", "role": "admin" },
                    { "user_id": 1001, "nickname": "User", "card": "", "role": "member" }
                ],
                "echo": init_mem_req["echo"]
            })
            .to_string(),
        )
        .await;

        tokio::time::sleep(Duration::from_millis(80)).await;
        assert_eq!(port.member_sync_calls.load(Ordering::SeqCst), 1);

        // 3. Fire group messages, group_increase, group_decrease, and more group messages.
        let now_sec = wall_ms() / 1000;
        for mid in [101, 102] {
            send_client_text(
                &mut ws,
                &json!({
                    "post_type": "message",
                    "message_type": "group",
                    "sub_type": "normal",
                    "self_id": 9000,
                    "group_id": 2001,
                    "user_id": 1001,
                    "message_id": mid,
                    "message": [{ "type": "text", "data": { "text": format!("hello {mid}") } }],
                    "time": now_sec
                })
                .to_string(),
            )
            .await;
        }
        send_client_text(
            &mut ws,
            &json!({
                "post_type": "notice",
                "notice_type": "group_increase",
                "sub_type": "approve",
                "self_id": 9000,
                "group_id": 2001,
                "user_id": 1003,
                "time": now_sec + 1
            })
            .to_string(),
        )
        .await;
        send_client_text(
            &mut ws,
            &json!({
                "post_type": "notice",
                "notice_type": "group_decrease",
                "sub_type": "leave",
                "self_id": 9000,
                "group_id": 2001,
                "user_id": 1001,
                "time": now_sec + 2
            })
            .to_string(),
        )
        .await;
        send_client_text(
            &mut ws,
            &json!({
                "post_type": "message",
                "message_type": "group",
                "sub_type": "normal",
                "self_id": 9000,
                "group_id": 2001,
                "user_id": 1003,
                "message_id": 103,
                "message": [{ "type": "text", "data": { "text": "after churn" } }],
                "time": now_sec + 3
            })
            .to_string(),
        )
        .await;

        // Wait for all 3 messages & 2 notices to process.
        for _ in 0..40 {
            if port.received_msgs.lock().unwrap().len() == 3
                && port.received_notices.load(Ordering::SeqCst) == 2
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }

        // Server MUST NOT emit any additional get_group_member_list WS RPC!
        let extra = timeout(
            Duration::from_millis(180),
            read_server_text(&mut ws, &mut rx_buf),
        )
        .await;
        assert!(
            extra.is_err(),
            "expected 0 extra WS RPCs after initial sync, got: {extra:?}"
        );

        let mut mids = port.received_msgs.lock().unwrap().clone();
        mids.sort();
        assert_eq!(mids, vec!["101", "102", "103"]);
        assert_eq!(port.received_notices.load(Ordering::SeqCst), 2);
        assert_eq!(port.receive_gaps.load(Ordering::SeqCst), 0);
        assert_eq!(
            port.member_sync_calls.load(Ordering::SeqCst),
            1,
            "strictly 1 initial get_group_member_list per generation; 0 periodic or churn refetches"
        );

        handle.shutdown().await;
    }

    #[tokio::test]
    async fn social_feed_unconfigured_and_outbound_image_containment() {
        let dir = std::env::temp_dir().join(format!("silian-ob-sf-{}", Uuid::new_v4()));
        let allowed_dir = dir.join("allowed");
        let outside_dir = dir.join("outside");
        std::fs::create_dir_all(&allowed_dir).unwrap();
        std::fs::create_dir_all(&outside_dir).unwrap();
        let png = [0x89u8, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a];
        let outside_img = outside_dir.join("secret.png");
        std::fs::write(&outside_img, png).unwrap();

        let port = Arc::new(TestPort::new());
        let cfg = make_test_cfg(vec![allowed_dir.to_string_lossy().into_owned()]);
        let handle = start(cfg, port.clone()).await.unwrap();
        let (mut ws, mut rx_buf) = connect_ws_client(handle.local_addr).await;

        let login_req = read_server_text(&mut ws, &mut rx_buf).await;
        send_client_text(
            &mut ws,
            &json!({
                "status": "ok",
                "retcode": 0,
                "data": { "user_id": 9000, "nickname": "Bot" },
                "echo": login_req["echo"]
            })
            .to_string(),
        )
        .await;
        let mem_req = read_server_text(&mut ws, &mut rx_buf).await;
        send_client_text(
            &mut ws,
            &json!({
                "status": "ok",
                "retcode": 0,
                "data": [{ "user_id": 9000, "nickname": "Bot", "card": "", "role": "admin" }],
                "echo": mem_req["echo"]
            })
            .to_string(),
        )
        .await;

        tokio::time::sleep(Duration::from_millis(50)).await;

        // 1. Escaped path must be rejected locally with Invalid and 0 WS frames sent.
        let ctrl = handle.control.clone();
        let bad_path = outside_img.to_string_lossy().into_owned();
        let bad_res = tokio::task::spawn_blocking(move || {
            ctrl.social_feed_publish("test", &[bad_path], 2000)
        })
        .await
        .unwrap();
        assert_eq!(bad_res, Err(ProtoError::Invalid));

        // 2. Unconfigured social feed cleanly returns Unavailable with 0 WS frames emitted
        //    (never invokes unofficial cookie scraping RPCs).
        let ctrl2 = handle.control.clone();
        let list_res =
            tokio::task::spawn_blocking(move || ctrl2.social_feed_list_self(5, true, 2000))
                .await
                .unwrap();
        assert_eq!(list_res, Err(ProtoError::Unavailable));
        let no_ws = timeout(
            Duration::from_millis(120),
            read_server_text(&mut ws, &mut rx_buf),
        )
        .await;
        assert!(
            no_ws.is_err(),
            "unconfigured social feed must emit 0 OneBot WS frames"
        );

        handle.shutdown().await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn heartbeat_offline_pauses_outbound_dispatch_and_resumes_on_recovery() {
        let port = Arc::new(TestPort::new());
        let cfg = make_test_cfg(Vec::new());
        let handle = start(cfg, port.clone()).await.unwrap();
        let (mut ws, mut rx_buf) = connect_ws_client(handle.local_addr).await;

        let login_req = read_server_text(&mut ws, &mut rx_buf).await;
        send_client_text(
            &mut ws,
            &json!({
                "status": "ok",
                "retcode": 0,
                "data": { "user_id": 9000, "nickname": "Bot" },
                "echo": login_req["echo"]
            })
            .to_string(),
        )
        .await;
        let mem_req = read_server_text(&mut ws, &mut rx_buf).await;
        send_client_text(
            &mut ws,
            &json!({
                "status": "ok",
                "retcode": 0,
                "data": [{ "user_id": 9000, "nickname": "Bot", "card": "", "role": "admin" }],
                "echo": mem_req["echo"]
            })
            .to_string(),
        )
        .await;

        tokio::time::sleep(Duration::from_millis(60)).await;
        let snap_online = handle.control.connection_snapshot();
        assert!(snap_online.connected);
        assert!(snap_online.peer_online);

        // 1. OneBot v11 peer sends offline heartbeat twice; peer_online turns false and anomaly is logged once.
        let now_sec = wall_ms() / 1000;
        for dt in [0, 30] {
            send_client_text(
                &mut ws,
                &json!({
                    "post_type": "meta_event",
                    "meta_event_type": "heartbeat",
                    "self_id": 9000,
                    "time": now_sec + dt,
                    "interval": 30_000,
                    "status": { "online": false, "good": true }
                })
                .to_string(),
            )
            .await;
        }
        for _ in 0..40 {
            if !handle.control.connection_snapshot().peer_online {
                break;
            }
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
        let snap_offline = handle.control.connection_snapshot();
        assert!(snap_offline.connected);
        assert!(!snap_offline.peer_online);

        // 2. Enqueue an outbound private message while QQ peer is offline: MUST NOT be claimed or sent!
        port.pending_outbound.lock().unwrap().push_back((
            "act-hold-1".into(),
            Peer::Private("1001".into()),
            "早饭吃没".into(),
        ));
        let while_offline = timeout(
            Duration::from_millis(200),
            read_server_text(&mut ws, &mut rx_buf),
        )
        .await;
        assert!(
            while_offline.is_err(),
            "outbound message must not be dispatched while heartbeat reports peer offline, got: {while_offline:?}"
        );
        assert_eq!(port.pending_outbound.lock().unwrap().len(), 1);
        let offline_anomalies: Vec<_> = port
            .anomalies
            .lock()
            .unwrap()
            .iter()
            .filter(|(k, _)| k == "peer_offline")
            .cloned()
            .collect();
        assert_eq!(
            offline_anomalies.len(),
            1,
            "repeated offline heartbeats must only record peer_offline anomaly on state transition"
        );

        // 3. OneBot v11 peer recovers online in heartbeat: pending message MUST immediately dispatch!
        send_client_text(
            &mut ws,
            &json!({
                "post_type": "meta_event",
                "meta_event_type": "heartbeat",
                "self_id": 9000,
                "time": now_sec + 60,
                "interval": 30_000,
                "status": { "online": true, "good": true }
            })
            .to_string(),
        )
        .await;

        let sent = timeout(
            Duration::from_secs(2),
            read_server_text(&mut ws, &mut rx_buf),
        )
        .await
        .expect("held outbound message must dispatch immediately once peer recovers online");
        assert_eq!(sent["action"], "send_private_msg");
        assert_eq!(sent["params"]["user_id"], 1001);
        assert_eq!(sent["params"]["message"][0]["data"]["text"], "早饭吃没");
        assert!(handle.control.connection_snapshot().peer_online);

        send_client_text(
            &mut ws,
            &json!({
                "status": "ok",
                "retcode": 0,
                "data": { "message_id": 4242 },
                "echo": sent["echo"]
            })
            .to_string(),
        )
        .await;
        for _ in 0..40 {
            if !port.settled_outbound.lock().unwrap().is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
        assert!(matches!(
            port.settled_outbound.lock().unwrap().as_slice(),
            [(_, OutboundReceipt::Confirmed { platform_msg_id, .. })] if platform_msg_id == "4242"
        ));

        handle.shutdown().await;
    }

    #[tokio::test]
    async fn stab_02_bot_offline_notice_pauses_outbound_immediately() {
        let port = Arc::new(TestPort::new());
        let cfg = make_test_cfg(Vec::new());
        let handle = start(cfg, port.clone()).await.unwrap();
        let (mut ws, mut rx_buf) = connect_ws_client(handle.local_addr).await;
        let login_req = read_server_text(&mut ws, &mut rx_buf).await;
        send_client_text(
            &mut ws,
            &json!({
                "status": "ok",
                "retcode": 0,
                "data": { "user_id": 9000, "nickname": "bot" },
                "echo": login_req["echo"]
            })
            .to_string(),
        )
        .await;
        let mem_req = read_server_text(&mut ws, &mut rx_buf).await;
        send_client_text(
            &mut ws,
            &json!({
                "status": "ok",
                "retcode": 0,
                "data": [{ "user_id": 9000, "nickname": "bot", "card": "", "role": "admin" }],
                "echo": mem_req["echo"]
            })
            .to_string(),
        )
        .await;
        tokio::time::sleep(Duration::from_millis(60)).await;
        assert!(handle.control.connection_snapshot().connected);
        assert!(handle.control.connection_snapshot().peer_online);

        // Send OneBot v11 peer bot_offline notice -> peer_online MUST flip false immediately!
        send_client_text(
            &mut ws,
            &json!({
                "post_type": "notice",
                "notice_type": "bot_offline",
                "self_id": 9000,
                "tag": "网络异常",
                "message": "账号离线",
                "time": 1_795_474_600
            })
            .to_string(),
        )
        .await;
        for _ in 0..40 {
            if !handle.control.connection_snapshot().peer_online {
                break;
            }
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
        assert!(
            !handle.control.connection_snapshot().peer_online,
            "bot_offline notice must immediately pause outbound dispatch"
        );

        // Enqueue outbound while offline and wake -> must NOT dispatch.
        port.pending_outbound.lock().unwrap().push_back((
            "act-bot-offline".into(),
            Peer::Private("1001".into()),
            "测试离线拦截".into(),
        ));
        handle.control.notify_outbound();
        let while_offline = timeout(
            Duration::from_millis(150),
            read_server_text(&mut ws, &mut rx_buf),
        )
        .await;
        assert!(while_offline.is_err());

        // Heartbeat reports online=true -> immediate dispatch.
        send_client_text(
            &mut ws,
            &json!({
                "post_type": "meta_event",
                "meta_event_type": "heartbeat",
                "self_id": 9000,
                "time": 1_795_474_630,
                "interval": 30_000,
                "status": { "online": true, "good": true }
            })
            .to_string(),
        )
        .await;
        let sent = timeout(
            Duration::from_secs(2),
            read_server_text(&mut ws, &mut rx_buf),
        )
        .await
        .expect("outbound message must dispatch once heartbeat recovers online");
        assert_eq!(sent["action"], "send_private_msg");
        handle.shutdown().await;
    }

    #[tokio::test]
    async fn cap_02_live_ws_forward_expansion_and_fallback() {
        let port = Arc::new(TestPort::new());
        let cfg = make_test_cfg(Vec::new());
        let handle = start(cfg, port.clone()).await.unwrap();
        let (mut ws, mut rx_buf) = connect_ws_client(handle.local_addr).await;
        let login_req = read_server_text(&mut ws, &mut rx_buf).await;
        send_client_text(
            &mut ws,
            &json!({
                "status": "ok",
                "retcode": 0,
                "data": { "user_id": 9000, "nickname": "bot" },
                "echo": login_req["echo"]
            })
            .to_string(),
        )
        .await;
        let mem_req = read_server_text(&mut ws, &mut rx_buf).await;
        send_client_text(
            &mut ws,
            &json!({
                "status": "ok",
                "retcode": 0,
                "data": [{ "user_id": 9000, "nickname": "bot", "card": "", "role": "admin" }],
                "echo": mem_req["echo"]
            })
            .to_string(),
        )
        .await;
        tokio::time::sleep(Duration::from_millis(60)).await;

        // 1. Send message containing `forward` -> server calls `get_forward_msg` -> mock OneBot v11 peer replies.
        send_client_text(
            &mut ws,
            &json!({
                "post_type": "message",
                "message_type": "private",
                "sub_type": "friend",
                "self_id": 9000,
                "user_id": 1001,
                "message_id": 501,
                "time": 1_795_474_800,
                "message": [
                    { "type": "text", "data": { "text": "看看这个" } },
                    { "type": "forward", "data": { "id": "fwd-live-1" } }
                ]
            })
            .to_string(),
        )
        .await;

        let api_call = timeout(
            Duration::from_secs(2),
            read_server_text(&mut ws, &mut rx_buf),
        )
        .await
        .expect("server must invoke get_forward_msg for forward segment");
        assert_eq!(api_call["action"], "get_forward_msg");
        assert_eq!(api_call["params"]["id"], "fwd-live-1");
        let echo = api_call["echo"].as_str().unwrap().to_owned();

        send_client_text(
            &mut ws,
            &json!({
                "status": "ok",
                "retcode": 0,
                "echo": echo,
                "data": {
                    "messages": [
                        {
                            "sender": { "nickname": "阿明" },
                            "message": [
                                { "type": "text", "data": { "text": "周末去爬山吗" } },
                                { "type": "face", "data": { "id": "14" } }
                            ]
                        },
                        {
                            "sender": { "nickname": "阿花" },
                            "message": [{ "type": "text", "data": { "text": "好呀！" } }]
                        }
                    ]
                }
            })
            .to_string(),
        )
        .await;

        for _ in 0..40 {
            if !port.received_segments.lock().unwrap().is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
        {
            let recs = port.received_segments.lock().unwrap();
            assert_eq!(recs.len(), 1);
            let joined: String = recs[0]
                .iter()
                .filter_map(|s| match s {
                    silian_protocol::Segment::Text(t) => Some(t.as_str()),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join("\n");
            assert!(joined.contains("[合并转发记录]"), "{joined}");
            assert!(
                joined.contains("阿明: 周末去爬山吗 [表情:微笑]"),
                "{joined}"
            );
            assert!(joined.contains("阿花: 好呀！"), "{joined}");
        }

        // 2. Failed `get_forward_msg` safely degrades to `[合并转发]` without blocking.
        send_client_text(
            &mut ws,
            &json!({
                "post_type": "message",
                "message_type": "private",
                "sub_type": "friend",
                "self_id": 9000,
                "user_id": 1001,
                "message_id": 502,
                "time": 1_795_474_805,
                "message": [{ "type": "forward", "data": { "id": "fwd-fail-2" } }]
            })
            .to_string(),
        )
        .await;

        let api_call2 = timeout(
            Duration::from_secs(2),
            read_server_text(&mut ws, &mut rx_buf),
        )
        .await
        .expect("server must invoke get_forward_msg for second forward");
        let echo2 = api_call2["echo"].as_str().unwrap().to_owned();
        send_client_text(
            &mut ws,
            &json!({
                "status": "failed",
                "retcode": 1200,
                "echo": echo2,
                "data": null,
                "wording": "forward expired"
            })
            .to_string(),
        )
        .await;

        for _ in 0..40 {
            if port.received_segments.lock().unwrap().len() >= 2 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
        {
            let recs = port.received_segments.lock().unwrap();
            assert_eq!(recs.len(), 2);
            assert_eq!(
                recs[1],
                vec![silian_protocol::Segment::Text("[合并转发]".into())]
            );
        }

        handle.shutdown().await;
    }

    #[tokio::test]
    async fn forward_expansion_extracts_embedded_images_bounded_and_skips_unauth_groups() {
        let port = Arc::new(TestPort::new());
        let mut cfg = make_test_cfg(Vec::new());
        cfg.vision.max_images_per_message = 2;
        let handle = start(cfg, port.clone()).await.unwrap();
        let (mut ws, mut rx_buf) = connect_ws_client(handle.local_addr).await;

        let login_req = read_server_text(&mut ws, &mut rx_buf).await;
        send_client_text(
            &mut ws,
            &json!({
                "status": "ok",
                "retcode": 0,
                "data": { "user_id": 9000, "nickname": "bot" },
                "echo": login_req["echo"]
            })
            .to_string(),
        )
        .await;
        let mem_req = read_server_text(&mut ws, &mut rx_buf).await;
        send_client_text(
            &mut ws,
            &json!({
                "status": "ok",
                "retcode": 0,
                "data": [{ "user_id": 9000, "nickname": "bot", "card": "", "role": "admin" }],
                "echo": mem_req["echo"]
            })
            .to_string(),
        )
        .await;
        tokio::time::sleep(Duration::from_millis(60)).await;

        // 1. Enabled group 2001 sends a merged forward containing 3 images + text.
        send_client_text(
            &mut ws,
            &json!({
                "post_type": "message",
                "message_type": "group",
                "sub_type": "normal",
                "self_id": 9000,
                "group_id": 2001,
                "user_id": 1001,
                "message_id": 601,
                "time": 1_795_474_900,
                "message": [
                    { "type": "forward", "data": { "id": "fwd-img-1" } }
                ]
            })
            .to_string(),
        )
        .await;

        let api_call = timeout(
            Duration::from_secs(2),
            read_server_text(&mut ws, &mut rx_buf),
        )
        .await
        .expect("server must invoke get_forward_msg for enabled group");
        assert_eq!(api_call["action"], "get_forward_msg");
        let echo = api_call["echo"].as_str().unwrap().to_owned();
        send_client_text(
            &mut ws,
            &json!({
                "status": "ok",
                "retcode": 0,
                "echo": echo,
                "data": {
                    "messages": [
                        {
                            "sender": { "nickname": "某人" },
                            "message": [
                                {
                                    "type": "image",
                                    "data": {
                                        "file": "fwd_a.png",
                                        "url": "https://cdn.example.com/fwd_a.png",
                                        "md5": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                                        "sub_type": 0
                                    }
                                },
                                { "type": "text", "data": { "text": "真能玩了啊" } }
                            ]
                        },
                        {
                            "sender": { "nickname": "路人B" },
                            "message": [
                                {
                                    "type": "image",
                                    "data": {
                                        "file": "fwd_b.png",
                                        "url": "https://cdn.example.com/fwd_b.png"
                                    }
                                },
                                {
                                    "type": "image",
                                    "data": {
                                        "file": "fwd_c.png",
                                        "url": "https://cdn.example.com/fwd_c.png"
                                    }
                                }
                            ]
                        }
                    ]
                }
            })
            .to_string(),
        )
        .await;

        for _ in 0..40 {
            if !port.received_segments.lock().unwrap().is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
        {
            let recs = port.received_segments.lock().unwrap();
            assert_eq!(recs.len(), 1);
            let segs = &recs[0];
            assert!(
                segs.iter().any(|s| matches!(
                    s,
                    silian_protocol::Segment::Text(t)
                        if t.contains("[合并转发记录]") && t.contains("某人: [图片] 真能玩了啊")
                )),
                "expected expanded forward summary text, got {segs:?}"
            );
            let imgs: Vec<&silian_protocol::ImageRefData> = segs
                .iter()
                .filter_map(|s| match s {
                    silian_protocol::Segment::Image(img) => Some(img),
                    _ => None,
                })
                .collect();
            assert_eq!(
                imgs.len(),
                2,
                "extracted forward images must respect max_images_per_message=2: {imgs:?}"
            );
            assert_eq!(imgs[0].file, "fwd_a.png");
            assert_eq!(
                imgs[0].url.as_deref(),
                Some("https://cdn.example.com/fwd_a.png")
            );
            assert_eq!(imgs[1].file, "fwd_b.png");
        }

        // 2. Unauthorized group 706900572 sending a forward must NOT trigger get_forward_msg RPC.
        send_client_text(
            &mut ws,
            &json!({
                "post_type": "message",
                "message_type": "group",
                "sub_type": "normal",
                "self_id": 9000,
                "group_id": 706900572,
                "user_id": 1001,
                "message_id": 602,
                "time": 1_795_474_910,
                "message": [
                    { "type": "forward", "data": { "id": "fwd-unauth-1" } }
                ]
            })
            .to_string(),
        )
        .await;

        let unexpected = timeout(
            Duration::from_millis(180),
            read_server_text(&mut ws, &mut rx_buf),
        )
        .await;
        assert!(
            unexpected.is_err(),
            "unauthorized group forward must not invoke get_forward_msg WS RPC: {unexpected:?}"
        );

        handle.shutdown().await;
    }

    type GroupMetaEntry = (String, Option<u32>, String);

    struct GroupMetaTestPort {
        inner: TestPort,
        group_names: Mutex<HashMap<String, GroupMetaEntry>>,
    }

    impl GroupMetaTestPort {
        fn new() -> Self {
            Self {
                inner: TestPort::new(),
                group_names: Mutex::new(HashMap::new()),
            }
        }
    }

    impl silian_protocol::ChannelIngress for GroupMetaTestPort {
        fn receive_platform(
            &self,
            origin: &Origin,
            msg: silian_protocol::PlatformMessage,
        ) -> Result<silian_protocol::Ingress, ProtoError> {
            self.inner.receive_platform(origin, msg)
        }
        fn handle_notice(
            &self,
            origin: &Origin,
            notice: silian_protocol::PlatformNotice,
        ) -> Result<(), ProtoError> {
            self.inner.handle_notice(origin, notice)
        }
    }

    impl OneBotPort for GroupMetaTestPort {
        fn enabled_groups(&self, route: &Route) -> Result<Vec<String>, ProtoError> {
            self.inner.enabled_groups(route)
        }
        fn is_group_membership_ready(&self, route: &Route, group_id: &str) -> bool {
            self.inner.is_group_membership_ready(route, group_id)
        }
        fn is_group_metadata_known(&self, _route: &Route, group_id: &str) -> bool {
            self.group_names
                .lock()
                .unwrap()
                .get(group_id)
                .is_some_and(|(name, _, _)| !name.trim().is_empty())
        }
        fn upsert_group_metadata(
            &self,
            _route: &Route,
            group_id: &str,
            group_name: &str,
            member_count: Option<u32>,
            updated_by: &str,
            _at_ms: i64,
        ) -> Result<(), ProtoError> {
            self.group_names.lock().unwrap().insert(
                group_id.to_owned(),
                (group_name.to_owned(), member_count, updated_by.to_owned()),
            );
            Ok(())
        }
        fn on_connection_ready(&self, origin: &Origin, at_ms: i64) -> Result<(), ProtoError> {
            self.inner.on_connection_ready(origin, at_ms)
        }
        fn on_connection_closed(
            &self,
            origin: &Origin,
            at_ms: i64,
            reason: &str,
        ) -> Result<(), ProtoError> {
            self.inner.on_connection_closed(origin, at_ms, reason)
        }
        fn on_heartbeat(&self, origin: &Origin, at_ms: i64) -> Result<(), ProtoError> {
            self.inner.on_heartbeat(origin, at_ms)
        }
        fn on_receive_gap(
            &self,
            origin: &Origin,
            at_ms: i64,
            reason: &str,
        ) -> Result<(), ProtoError> {
            self.inner.on_receive_gap(origin, at_ms, reason)
        }
        fn sync_group_members(
            &self,
            origin: &Origin,
            group_id: &str,
            members: &[String],
            at_ms: i64,
        ) -> Result<(), ProtoError> {
            self.inner
                .sync_group_members(origin, group_id, members, at_ms)
        }
        fn invalidate_group_members(
            &self,
            origin: &Origin,
            group_id: &str,
            at_ms: i64,
        ) -> Result<(), ProtoError> {
            self.inner.invalidate_group_members(origin, group_id, at_ms)
        }
        fn claim_outbound(
            &self,
            origin: &Origin,
            at_ms: i64,
        ) -> Result<Option<OutboundAttempt>, ProtoError> {
            self.inner.claim_outbound(origin, at_ms)
        }
        fn prepare_outbound(
            &self,
            origin: &Origin,
            action: &str,
            number: i64,
            echo: &str,
            at_ms: i64,
        ) -> Result<Option<silian_protocol::OutboundDispatch>, ProtoError> {
            self.inner
                .prepare_outbound(origin, action, number, echo, at_ms)
        }
        fn settle_outbound(
            &self,
            origin: &Origin,
            echo: &str,
            receipt: OutboundReceipt,
            at_ms: i64,
        ) -> Result<(), ProtoError> {
            self.inner.settle_outbound(origin, echo, receipt, at_ms)
        }
        fn record_anomaly(
            &self,
            route: &Route,
            generation: u64,
            kind: &str,
            detail: &str,
            at_ms: i64,
        ) -> Result<(), ProtoError> {
            self.inner
                .record_anomaly(route, generation, kind, detail, at_ms)
        }
    }

    #[tokio::test]
    async fn ws_a_group_info_sync_on_connect_approval_and_inbound_messages() {
        let port = Arc::new(GroupMetaTestPort::new());
        let cfg = make_test_cfg(Vec::new());
        let handle = start(cfg, port.clone()).await.unwrap();
        let (mut ws, mut rx_buf) = connect_ws_client(handle.local_addr).await;

        // 1. Handshake: get_login_info -> get_group_member_list -> async get_group_info for 2001.
        let login_req = read_server_text(&mut ws, &mut rx_buf).await;
        assert_eq!(login_req["action"], "get_login_info");
        send_client_text(
            &mut ws,
            &json!({
                "status": "ok",
                "retcode": 0,
                "data": { "user_id": 9000, "nickname": "Bot" },
                "echo": login_req["echo"]
            })
            .to_string(),
        )
        .await;

        let mem_req = read_server_text(&mut ws, &mut rx_buf).await;
        assert_eq!(mem_req["action"], "get_group_member_list");
        send_client_text(
            &mut ws,
            &json!({
                "status": "ok",
                "retcode": 0,
                "data": [{ "user_id": 9000 }, { "user_id": 1001 }],
                "echo": mem_req["echo"]
            })
            .to_string(),
        )
        .await;

        let info_req = read_server_text(&mut ws, &mut rx_buf).await;
        assert_eq!(info_req["action"], "get_group_info");
        assert_eq!(info_req["params"]["group_id"], 2001);
        send_client_text(
            &mut ws,
            &json!({
                "status": "ok",
                "retcode": 0,
                "data": { "group_id": 2001, "group_name": "相亲相爱一家原", "member_count": 35 },
                "echo": info_req["echo"]
            })
            .to_string(),
        )
        .await;

        for _ in 0..40 {
            if port.group_names.lock().unwrap().contains_key("2001") {
                break;
            }
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
        assert_eq!(
            port.group_names.lock().unwrap().get("2001").cloned(),
            Some(("相亲相爱一家原".into(), Some(35), "onebot".into()))
        );

        // 2. Group approval hot refresh triggers get_group_member_list + get_group_info for 3002.
        assert!(handle.control.trigger_group_member_refresh("3002"));
        let mem2 = read_server_text(&mut ws, &mut rx_buf).await;
        assert_eq!(mem2["action"], "get_group_member_list");
        assert_eq!(mem2["params"]["group_id"], 3002);
        send_client_text(
            &mut ws,
            &json!({
                "status": "ok",
                "retcode": 0,
                "data": [{ "user_id": 9000 }, { "user_id": 1001 }],
                "echo": mem2["echo"]
            })
            .to_string(),
        )
        .await;
        let info2 = read_server_text(&mut ws, &mut rx_buf).await;
        assert_eq!(info2["action"], "get_group_info");
        assert_eq!(info2["params"]["group_id"], 3002);
        send_client_text(
            &mut ws,
            &json!({
                "status": "ok",
                "retcode": 0,
                "data": { "group_id": 3002, "group_name": "游戏开黑群", "member_count": 66 },
                "echo": info2["echo"]
            })
            .to_string(),
        )
        .await;
        for _ in 0..40 {
            if port.group_names.lock().unwrap().contains_key("3002") {
                break;
            }
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
        assert_eq!(
            port.group_names.lock().unwrap().get("3002").cloned(),
            Some(("游戏开黑群".into(), Some(66), "onebot".into()))
        );

        // 3. Inbound group message with inline `group_name` upserts directly with 0 extra RPC.
        let now_sec = wall_ms() / 1000;
        send_client_text(
            &mut ws,
            &json!({
                "post_type": "message",
                "message_type": "group",
                "sub_type": "normal",
                "self_id": 9000,
                "group_id": 4003,
                "group_name": "内联群名测试",
                "user_id": 1001,
                "message_id": 701,
                "time": now_sec,
                "message": [{ "type": "text", "data": { "text": "hello" } }]
            })
            .to_string(),
        )
        .await;
        for _ in 0..40 {
            if port.group_names.lock().unwrap().contains_key("4003") {
                break;
            }
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
        assert_eq!(
            port.group_names.lock().unwrap().get("4003").cloned(),
            Some(("内联群名测试".into(), None, "onebot_msg".into()))
        );

        // 4. Inbound group message WITHOUT `group_name` for unknown group 4004 triggers async get_group_info.
        send_client_text(
            &mut ws,
            &json!({
                "post_type": "message",
                "message_type": "group",
                "sub_type": "normal",
                "self_id": 9000,
                "group_id": 4004,
                "user_id": 1001,
                "message_id": 702,
                "time": now_sec + 1,
                "message": [{ "type": "text", "data": { "text": "hello 4004" } }]
            })
            .to_string(),
        )
        .await;
        let info4 = read_server_text(&mut ws, &mut rx_buf).await;
        assert_eq!(info4["action"], "get_group_info");
        assert_eq!(info4["params"]["group_id"], 4004);
        send_client_text(
            &mut ws,
            &json!({
                "status": "ok",
                "retcode": 0,
                "data": { "group_id": 4004, "group_name": "动态拉取群", "member_count": 12 },
                "echo": info4["echo"]
            })
            .to_string(),
        )
        .await;
        for _ in 0..40 {
            if port.group_names.lock().unwrap().contains_key("4004") {
                break;
            }
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
        assert_eq!(
            port.group_names.lock().unwrap().get("4004").cloned(),
            Some(("动态拉取群".into(), Some(12), "onebot".into()))
        );

        handle.shutdown().await;
    }
}
