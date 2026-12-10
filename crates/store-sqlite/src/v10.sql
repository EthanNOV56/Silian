-- v9 -> v10 additive schema extension: segmented reply config & durable outbound parts.
-- Authoritative tables tracked in history.rs::V10_TABLES:
--   segmented_reply_config, delivery_parts, delivery_part_attempts
-- Never ALTER TABLE on existing tracked tables so v1..=v9 journal/snapshot replay stays 100% intact.

CREATE TABLE segmented_reply_config(
    id INTEGER PRIMARY KEY CHECK(id=1),
    config_json TEXT NOT NULL,
    updated_at INTEGER NOT NULL DEFAULT 0,
    updated_by TEXT NOT NULL DEFAULT 'config'
);

CREATE TABLE delivery_parts(
    action TEXT NOT NULL REFERENCES delivery(action),
    part_index INTEGER NOT NULL CHECK(part_index >= 0),
    part_total INTEGER NOT NULL CHECK(part_total >= 1),
    text TEXT NOT NULL,
    delay_ms INTEGER NOT NULL DEFAULT 0 CHECK(delay_ms >= 0),
    not_before_ms INTEGER NOT NULL DEFAULT 0,
    state TEXT NOT NULL DEFAULT 'pending'
        CHECK(state IN ('pending','claimed','sending','confirmed','failed','unknown','suppressed')),
    number INTEGER NOT NULL DEFAULT 0,
    last_echo TEXT,
    receipt TEXT,
    error_detail TEXT,
    PRIMARY KEY(action, part_index)
);
CREATE INDEX delivery_parts_ready
    ON delivery_parts(state, not_before_ms, action, part_index);

CREATE TABLE delivery_part_attempts(
    echo TEXT PRIMARY KEY,
    route_instance TEXT NOT NULL,
    self_id TEXT NOT NULL,
    generation INTEGER NOT NULL,
    action TEXT NOT NULL REFERENCES delivery(action),
    part_index INTEGER NOT NULL CHECK(part_index >= 0),
    number INTEGER NOT NULL,
    term INTEGER NOT NULL,
    created_at INTEGER NOT NULL,
    settled_at INTEGER,
    status TEXT,
    retcode INTEGER,
    platform_msg_id TEXT,
    detail TEXT,
    FOREIGN KEY(action, part_index) REFERENCES delivery_parts(action, part_index)
);
CREATE INDEX delivery_part_attempts_part
    ON delivery_part_attempts(action, part_index, number);

PRAGMA user_version=10;
