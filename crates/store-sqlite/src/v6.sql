CREATE TABLE migration_state(
    id INTEGER PRIMARY KEY CHECK(id=1),
    state TEXT NOT NULL,
    manifest_digest TEXT,
    published_at INTEGER,
    isolated INTEGER NOT NULL DEFAULT 0
);

CREATE TABLE migration_manifests(
    manifest_digest TEXT PRIMARY KEY,
    source_instance TEXT NOT NULL,
    snapshot TEXT NOT NULL,
    profile_digest TEXT NOT NULL,
    parent_digest TEXT,
    trust_digest TEXT NOT NULL,
    applied_at INTEGER NOT NULL
);

CREATE TABLE migration_datasets(
    source_instance TEXT NOT NULL,
    dataset TEXT NOT NULL,
    manifest_digest TEXT NOT NULL,
    schema_id TEXT NOT NULL,
    file_digest TEXT NOT NULL,
    capture_method TEXT NOT NULL,
    cursor INTEGER NOT NULL,
    delete_through INTEGER NOT NULL,
    proof_type TEXT NOT NULL,
    read_count INTEGER NOT NULL DEFAULT 0,
    applied_count INTEGER NOT NULL DEFAULT 0,
    tombstone_count INTEGER NOT NULL DEFAULT 0,
    duplicate_count INTEGER NOT NULL DEFAULT 0,
    stale_count INTEGER NOT NULL DEFAULT 0,
    quarantined_count INTEGER NOT NULL DEFAULT 0,
    excluded_count INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY(source_instance, dataset)
);

CREATE TABLE migration_ledger(
    source_instance TEXT NOT NULL,
    dataset TEXT NOT NULL,
    kind TEXT NOT NULL,
    old_id TEXT NOT NULL,
    rev INTEGER NOT NULL,
    pos INTEGER NOT NULL,
    input_digest TEXT NOT NULL,
    target_table TEXT,
    target_id TEXT,
    outcome TEXT NOT NULL,
    reason TEXT,
    owner TEXT,
    applied_at INTEGER NOT NULL,
    PRIMARY KEY(source_instance, dataset, kind, old_id, rev)
);

CREATE TABLE migration_held_actions(
    action TEXT PRIMARY KEY REFERENCES delivery(action),
    old_key TEXT NOT NULL,
    target_conversation TEXT NOT NULL,
    held_state TEXT NOT NULL,
    held INTEGER NOT NULL DEFAULT 1,
    owner TEXT NOT NULL,
    recorded_at INTEGER NOT NULL
);

CREATE TABLE migration_review_queue(
    source_instance TEXT NOT NULL,
    dataset TEXT NOT NULL,
    old_id TEXT NOT NULL,
    rev INTEGER NOT NULL,
    scope TEXT NOT NULL,
    text TEXT NOT NULL,
    review_state TEXT NOT NULL,
    recorded_at INTEGER NOT NULL,
    PRIMARY KEY(source_instance, dataset, old_id, rev)
);

CREATE TABLE feature_gates(
    scope TEXT NOT NULL,
    feature TEXT NOT NULL,
    enabled INTEGER NOT NULL,
    updated_by TEXT NOT NULL,
    updated_at INTEGER NOT NULL,
    PRIMARY KEY(scope, feature)
);

CREATE TABLE owner_actors(
    actor TEXT PRIMARY KEY
);

CREATE TABLE divination_records(
    id INTEGER PRIMARY KEY,
    trace_id TEXT NOT NULL,
    created_at TEXT NOT NULL,
    conversation TEXT NOT NULL,
    actor TEXT,
    method TEXT NOT NULL,
    route TEXT NOT NULL,
    question TEXT,
    chart_text TEXT NOT NULL,
    reading TEXT,
    status TEXT NOT NULL
);

CREATE TABLE divination_pending(
    conversation TEXT PRIMARY KEY,
    method TEXT NOT NULL,
    missing_json TEXT NOT NULL,
    input_json TEXT,
    created_at TEXT NOT NULL,
    expires_at TEXT NOT NULL
);

CREATE TABLE divination_counters(
    conversation TEXT NOT NULL,
    day TEXT NOT NULL,
    count INTEGER NOT NULL,
    PRIMARY KEY(conversation, day)
);

PRAGMA user_version=6;
