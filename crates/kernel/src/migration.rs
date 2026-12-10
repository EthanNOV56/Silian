use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct SourceKey {
    pub instance: String,
    pub dataset: String,
    pub kind: String,
    pub old_id: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RowRef {
    pub instance: String,
    pub dataset: String,
    pub kind: String,
    pub old_id: String,
    pub rev: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScopeMapping {
    pub conversation_id: String,
    pub kind: String, // "private" | "group"
    #[serde(default)]
    pub peer_kind: Option<String>,
    #[serde(default)]
    pub peer_id: Option<String>,
    #[serde(default)]
    pub actor_id: Option<String>,
    #[serde(default)]
    pub person_id: Option<String>,
    #[serde(default)]
    pub members: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActorMapping {
    pub actor_id: String,
    pub person_id: String,
    #[serde(default)]
    pub is_owner: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MigrationProfile {
    pub source_instance: String,
    pub route_instance: String,
    pub self_id: String,
    #[serde(default = "default_tz")]
    pub timezone: String,
    #[serde(default = "default_tz_offset")]
    pub tz_offset_ms: i64,
    #[serde(default)]
    pub scope_map: BTreeMap<String, ScopeMapping>,
    #[serde(default)]
    pub actor_map: BTreeMap<String, ActorMapping>,
    #[serde(default)]
    pub owner_actors: Vec<String>,
    #[serde(default)]
    pub allowed_datasets: Vec<String>,
    #[serde(default = "default_true")]
    pub require_frozen_boundary: bool,
}

fn default_tz() -> String {
    "Asia/Shanghai".into()
}
fn default_tz_offset() -> i64 {
    8 * 3600 * 1000
}
fn default_true() -> bool {
    true
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Dataset {
    pub source_instance: String,
    pub dataset: String,
    pub schema_id: String,
    pub source_file: String,
    pub file_digest: String,
    pub capture_method: String,
    pub from: u64,
    pub to: u64,
    pub delete_through: u64,
    pub proof_type: String,
    pub page_file: String,
    pub page_digest: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Manifest {
    pub format: u32,
    pub source_instance: String,
    pub snapshot: String,
    pub profile_digest: String,
    #[serde(default)]
    pub parent_digest: Option<String>,
    pub datasets: Vec<Dataset>,
    #[serde(default)]
    pub profile: Option<MigrationProfile>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Row {
    pub pos: u64,
    pub kind: String,
    pub old_id: String,
    pub rev: u64,
    pub state: String,
    pub scope: String,
    #[serde(default)]
    pub payload: serde_json::Value,
    #[serde(default)]
    pub refs: Vec<RowRef>,
    #[serde(default)]
    pub occurred_ms: Option<i64>,
    #[serde(default)]
    pub received_ms: Option<i64>,
    #[serde(default)]
    pub known_ms: Option<i64>,
    #[serde(default)]
    pub sent_ms: Option<i64>,
    #[serde(default)]
    pub speaker: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PageCounts {
    pub read: u64,
    pub applied: u64,
    pub tombstones: u64,
    pub duplicate: u64,
    pub stale: u64,
    pub quarantined: u64,
    pub excluded: u64,
    pub cursor: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MigrationState {
    Importing,
    VerifiedShadow,
}

impl MigrationState {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Importing => "importing",
            Self::VerifiedShadow => "verified_shadow",
        }
    }
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "importing" => Some(Self::Importing),
            "verified_shadow" => Some(Self::VerifiedShadow),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Expected {
    #[serde(default)]
    pub manifest_digest: Option<String>,
    #[serde(default)]
    pub expected_datasets: BTreeMap<String, u64>,
    #[serde(default)]
    pub expected_active_memories: Option<u64>,
    #[serde(default)]
    pub expected_deleted_memories: Option<u64>,
    #[serde(default)]
    pub expected_commitments: Option<u64>,
    #[serde(default)]
    pub expected_intentions: Option<u64>,
    #[serde(default)]
    pub expected_held_pending: Option<u64>,
    #[serde(default)]
    pub expected_held_unknown: Option<u64>,
    #[serde(default)]
    pub expected_divination_records: Option<u64>,
    #[serde(default)]
    pub expected_divination_pending: Option<u64>,
    #[serde(default)]
    pub expected_graph_nodes: Option<u64>,
    #[serde(default)]
    pub expected_graph_relations: Option<u64>,
    #[serde(default)]
    pub expected_access_entries: Option<u64>,
    #[serde(default)]
    pub expected_social_observations: Option<u64>,
    #[serde(default)]
    pub expected_life_diaries: Option<u64>,
    #[serde(default)]
    pub expected_world_goals: Option<u64>,
    #[serde(default)]
    pub expected_qzone_posts: Option<u64>,
    #[serde(default)]
    pub expected_visual_assets: Option<u64>,
    #[serde(default)]
    pub allow_quarantined: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Reconciliation {
    pub manifest_digest: String,
    pub state: MigrationState,
    pub journal_seq: i64,
    pub journal_digest: String,
    pub counts_by_dataset: BTreeMap<String, PageCounts>,
    pub active_memories: u64,
    pub deleted_memories: u64,
    pub commitments: u64,
    pub intentions: u64,
    pub held_pending: u64,
    pub held_unknown: u64,
    pub divination_records: u64,
    pub divination_pending: u64,
    pub divination_counters: u64,
    #[serde(default)]
    pub graph_nodes: u64,
    #[serde(default)]
    pub graph_relations: u64,
    #[serde(default)]
    pub access_entries: u64,
    #[serde(default)]
    pub social_observations: u64,
    #[serde(default)]
    pub life_diaries: u64,
    #[serde(default)]
    pub world_goals: u64,
    #[serde(default)]
    pub qzone_posts: u64,
    #[serde(default)]
    pub visual_assets: u64,
    pub unresolved_quarantined: u64,
    pub issues: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MigrationError {
    Unsupported(String),
    Corrupt(String),
    Unauthorized(String),
    Incomplete(String),
    Conflict(String),
    Unavailable(String),
}

impl MigrationError {
    pub fn code(&self) -> &'static str {
        match self {
            Self::Unsupported(_) => "Unsupported",
            Self::Corrupt(_) => "Corrupt",
            Self::Unauthorized(_) => "Unauthorized",
            Self::Incomplete(_) => "Incomplete",
            Self::Conflict(_) => "Conflict",
            Self::Unavailable(_) => "Unavailable",
        }
    }
}

impl std::fmt::Display for MigrationError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unsupported(m) => write!(f, "Unsupported: {m}"),
            Self::Corrupt(m) => write!(f, "Corrupt: {m}"),
            Self::Unauthorized(m) => write!(f, "Unauthorized: {m}"),
            Self::Incomplete(m) => write!(f, "Incomplete: {m}"),
            Self::Conflict(m) => write!(f, "Conflict: {m}"),
            Self::Unavailable(m) => write!(f, "Unavailable: {m}"),
        }
    }
}

impl std::error::Error for MigrationError {}

pub trait MigrationStore {
    fn apply_page(
        &self,
        manifest: &Manifest,
        dataset: &Dataset,
        rows: &[Row],
    ) -> Result<PageCounts, MigrationError>;
    fn verify_candidate(&self, expected: &Expected) -> Result<Reconciliation, MigrationError>;
}
