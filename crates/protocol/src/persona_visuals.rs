//! Milestone 2 (`v20`) protocol DTOs for persistent mood snapshots, independent
//! social protection gates, autonomous Living Self evolution/versioning, and
//! structured visual reference assets.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// Snapshot of persistent global mood + physiological equilibrium projection.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PersonaMoodView {
    pub valence_bp: i32,
    pub arousal_bp: i32,
    pub stress_carry_bp: i32,
    pub last_event_tag: String,
    pub updated_at_ms: i64,
    pub projected_mood: String,
    pub mood_guidance: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub presence: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sleep_phase: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub energy_bp: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub social_battery_bp: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stress_bp: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hunger_bp: Option<u16>,
}

/// View of a single person's independent self-protection gate state.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProtectionGateView {
    pub person_id: String,
    pub gate_level: String,
    pub stored_gate_level: String,
    pub strike_points: i32,
    pub reason: String,
    pub source: String,
    pub escalated_at_ms: i64,
    pub updated_at_ms: i64,
}

/// Admin request to explicitly set or clear (`none`) a person's protection gate.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProtectionGateUpdateReq {
    pub gate_level: String,
    #[serde(default)]
    pub reason: String,
}

/// Serializable DTO for the mutable Living Self state injected into L4.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct LivingSelfStateDto {
    pub preferences: BTreeMap<String, String>,
    pub recent_focus: Vec<String>,
    pub speech_nuances: Vec<String>,
    pub self_notes: Vec<String>,
}

/// Immutable version snapshot entry in `persona_living_self_versions`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LivingSelfVersionView {
    pub version: i64,
    pub parent_version: i64,
    pub origin: String,
    pub state: LivingSelfStateDto,
    pub diff: serde_json::Value,
    pub evidence_refs: Vec<String>,
    pub summary: String,
    pub created_at_ms: i64,
    pub created_by: String,
}

/// Recent evolution evidence item in `persona_evolution_evidence`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LivingSelfEvidenceView {
    pub evidence_id: String,
    pub source_kind: String,
    pub source_ref: String,
    pub speaker_person_id: String,
    pub speaker_tier: String,
    pub is_adversarial: bool,
    pub content: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub consumed_version: Option<i64>,
    pub created_at_ms: i64,
}

/// Admin overview response for `GET /api/admin/persona/living-self`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LivingSelfOverviewResp {
    pub active_version: i64,
    pub state: LivingSelfStateDto,
    pub pinned_keys: Vec<String>,
    pub last_auto_evolved_day: String,
    pub updated_at_ms: i64,
    pub updated_by: String,
    pub versions: Vec<LivingSelfVersionView>,
    pub pending_evidence: Vec<LivingSelfEvidenceView>,
    pub recent_evidence: Vec<LivingSelfEvidenceView>,
}

/// Admin request for `POST /api/admin/persona/living-self/rollback`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LivingSelfRollbackReq {
    pub target_version: i64,
}

/// Admin request for `PUT /api/admin/persona/living-self/pins`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LivingSelfPinsReq {
    pub pinned_keys: Vec<String>,
}

/// Admin request for `PUT /api/admin/persona/living-self`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LivingSelfManualUpdateReq {
    pub state: LivingSelfStateDto,
    #[serde(default)]
    pub summary: String,
}

/// Response returned by `step_persona_evolution_once` / `POST /api/admin/persona/living-self/evolve`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LivingSelfEvolveResp {
    pub evolved: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub new_version: Option<i64>,
    pub applied_changes: usize,
    pub evidence_count: usize,
    #[serde(default)]
    pub blocked_reasons: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skipped_reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
}

/// Category enum for structured visual reference assets.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VisualAssetCategoryDto {
    #[serde(rename = "body_3view")]
    Body3view,
    FaceSheet,
    Hairstyle,
    Outfit,
    Prop,
    Scene,
}

impl VisualAssetCategoryDto {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Body3view => "body_3view",
            Self::FaceSheet => "face_sheet",
            Self::Hairstyle => "hairstyle",
            Self::Outfit => "outfit",
            Self::Prop => "prop",
            Self::Scene => "scene",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "body_3view" => Some(Self::Body3view),
            "face_sheet" => Some(Self::FaceSheet),
            "hairstyle" => Some(Self::Hairstyle),
            "outfit" => Some(Self::Outfit),
            "prop" => Some(Self::Prop),
            "scene" => Some(Self::Scene),
            _ => None,
        }
    }
}

/// Metadata view for a stored visual reference asset.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct VisualAssetView {
    pub asset_id: String,
    pub category: VisualAssetCategoryDto,
    pub variant: String,
    pub display_name: String,
    pub caption_template: String,
    pub tags: Vec<String>,
    pub priority: i32,
    pub enabled: bool,
    pub sha256: String,
    pub mime_type: String,
    pub byte_size: i64,
    pub file_rel_path: String,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
}

/// Request payload to create a new visual reference asset (base64 image + metadata).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct VisualAssetCreateReq {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub asset_id: Option<String>,
    pub category: VisualAssetCategoryDto,
    #[serde(default)]
    pub variant: String,
    pub display_name: String,
    #[serde(default)]
    pub caption_template: String,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default = "default_asset_priority")]
    pub priority: i32,
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// Base64-encoded image bytes (optionally prefixed with `data:image/...;base64,`).
    pub image_base64: String,
}

fn default_asset_priority() -> i32 {
    100
}

fn default_true() -> bool {
    true
}

/// Request payload to update metadata of an existing visual reference asset.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct VisualAssetUpdateReq {
    #[serde(default)]
    pub category: Option<VisualAssetCategoryDto>,
    #[serde(default)]
    pub variant: Option<String>,
    #[serde(default)]
    pub display_name: Option<String>,
    #[serde(default)]
    pub caption_template: Option<String>,
    #[serde(default)]
    pub tags: Option<Vec<String>>,
    #[serde(default)]
    pub priority: Option<i32>,
    #[serde(default)]
    pub enabled: Option<bool>,
}

/// Raw binary image blob returned by `AdminPort::get_visual_asset_file`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VisualAssetFileBlob {
    pub mime_type: String,
    pub bytes: Vec<u8>,
}
