CREATE TABLE channel_routes(
    instance TEXT NOT NULL,
    self_id TEXT NOT NULL,
    active_generation INTEGER NOT NULL DEFAULT 0,
    state TEXT NOT NULL DEFAULT 'disconnected',
    connected_at INTEGER,
    last_seen_at INTEGER,
    disconnected_at INTEGER,
    ready_at INTEGER,
    PRIMARY KEY(instance, self_id)
);

CREATE TABLE conversation_routes(
    conversation TEXT PRIMARY KEY REFERENCES conversations(id),
    channel_kind TEXT NOT NULL,
    route_instance TEXT NOT NULL,
    self_id TEXT NOT NULL,
    peer_kind TEXT NOT NULL,
    peer_id TEXT NOT NULL
);
CREATE UNIQUE INDEX conversation_routes_peer
    ON conversation_routes(channel_kind, route_instance, self_id, peer_kind, peer_id);

CREATE TABLE delivery_routes(
    action TEXT PRIMARY KEY REFERENCES delivery(action),
    channel_kind TEXT NOT NULL,
    route_instance TEXT NOT NULL,
    self_id TEXT NOT NULL,
    peer_kind TEXT,
    peer_id TEXT,
    generation INTEGER NOT NULL DEFAULT 0,
    last_echo TEXT,
    error_detail TEXT
);
CREATE INDEX delivery_routes_route ON delivery_routes(route_instance, self_id);

CREATE TABLE platform_messages(
    channel_kind TEXT NOT NULL,
    route_instance TEXT NOT NULL,
    self_id TEXT NOT NULL,
    peer_kind TEXT NOT NULL,
    peer_id TEXT NOT NULL,
    platform_msg_id TEXT NOT NULL,
    conversation TEXT NOT NULL REFERENCES conversations(id),
    input_id TEXT REFERENCES inbox(input_id),
    message_id TEXT REFERENCES events(message_id),
    actor TEXT NOT NULL,
    payload_digest TEXT NOT NULL,
    segments_json TEXT,
    reply_to_platform_id TEXT,
    occurred_at INTEGER NOT NULL,
    recalled_at INTEGER,
    PRIMARY KEY(channel_kind, route_instance, self_id, peer_kind, peer_id, platform_msg_id)
);
CREATE INDEX platform_messages_msg ON platform_messages(message_id);

CREATE TABLE platform_recalls(
    channel_kind TEXT NOT NULL,
    route_instance TEXT NOT NULL,
    self_id TEXT NOT NULL,
    peer_kind TEXT NOT NULL,
    peer_id TEXT NOT NULL,
    platform_msg_id TEXT NOT NULL,
    recalled_at INTEGER NOT NULL,
    PRIMARY KEY(channel_kind, route_instance, self_id, peer_kind, peer_id, platform_msg_id)
);

CREATE TABLE message_replies(
    message_id TEXT PRIMARY KEY REFERENCES events(message_id),
    conversation TEXT NOT NULL REFERENCES conversations(id),
    target_message_id TEXT,
    target_platform_id TEXT,
    status TEXT NOT NULL
);

CREATE TABLE delivery_attempts(
    echo TEXT PRIMARY KEY,
    route_instance TEXT NOT NULL,
    self_id TEXT NOT NULL,
    generation INTEGER NOT NULL,
    action TEXT NOT NULL REFERENCES delivery(action),
    number INTEGER NOT NULL,
    term INTEGER NOT NULL,
    created_at INTEGER NOT NULL,
    settled_at INTEGER,
    status TEXT,
    retcode INTEGER,
    platform_msg_id TEXT,
    detail TEXT
);
CREATE INDEX delivery_attempts_action ON delivery_attempts(action, number);

CREATE TABLE platform_receipts(
    channel_kind TEXT NOT NULL,
    route_instance TEXT NOT NULL,
    self_id TEXT NOT NULL,
    peer_kind TEXT NOT NULL,
    peer_id TEXT NOT NULL,
    platform_msg_id TEXT NOT NULL,
    action TEXT NOT NULL REFERENCES delivery(action),
    message_id TEXT NOT NULL REFERENCES events(message_id),
    conversation TEXT NOT NULL REFERENCES conversations(id),
    confirmed_at INTEGER NOT NULL,
    PRIMARY KEY(channel_kind, route_instance, self_id, peer_kind, peer_id, platform_msg_id)
);
CREATE INDEX platform_receipts_action ON platform_receipts(action);

CREATE TABLE connection_gaps(
    id INTEGER PRIMARY KEY,
    route_instance TEXT NOT NULL,
    self_id TEXT NOT NULL,
    generation INTEGER NOT NULL,
    kind TEXT NOT NULL,
    last_ready_at INTEGER,
    detected_at INTEGER NOT NULL,
    reconnected_at INTEGER,
    coverage TEXT NOT NULL,
    detail TEXT
);

CREATE TABLE connection_gap_keys(
    gap_id INTEGER NOT NULL REFERENCES connection_gaps(id),
    platform_msg_id TEXT NOT NULL,
    PRIMARY KEY(gap_id, platform_msg_id)
);

CREATE TABLE channel_anomalies(
    id INTEGER PRIMARY KEY,
    route_instance TEXT NOT NULL,
    self_id TEXT NOT NULL,
    generation INTEGER NOT NULL,
    kind TEXT NOT NULL,
    detail TEXT NOT NULL,
    at_ms INTEGER NOT NULL
);

PRAGMA user_version=5;
