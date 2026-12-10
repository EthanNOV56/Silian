//! Generic domain knowledge base & external read-only rules configuration and DTOs (`v24`).
//! Persona-neutral and namespace-isolated.

use serde::{Deserialize, Serialize};

pub const DEFAULT_KB_MAX_NOTES_PER_NAMESPACE: usize = 200;
pub const DEFAULT_KB_MAX_NOTE_BODY_CHARS: usize = 1_600;
pub const DEFAULT_KB_MAX_REVISIONS_PER_NOTE: usize = 20;
pub const DEFAULT_KB_L4_RULES_MAX_CHARS: usize = 600;
pub const DEFAULT_KB_L4_RECALL_MAX_NOTES: usize = 3;
pub const DEFAULT_KB_L4_RECALL_MAX_TOTAL_CHARS: usize = 800;
pub const MAX_KB_RULES_FILE_BYTES: usize = 128 * 1024;
pub const MAX_KB_TITLE_CHARS: usize = 120;
pub const MAX_KB_SUMMARY_CHARS: usize = 300;
pub const MAX_KB_TAGS: usize = 16;
pub const MAX_KB_TAG_CHARS: usize = 32;

/// Validate a knowledge base namespace (`^[a-z][a-z0-9_-]{1,31}$`).
/// Rejects path traversal, wildcards (`*`), whitespace, and uppercase letters.
pub fn validate_kb_namespace(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    let bytes = trimmed.as_bytes();
    if !(2..=32).contains(&bytes.len()) {
        return Err("knowledge namespace length must be in 2..=32".into());
    }
    let Some(&first) = bytes.first() else {
        return Err("knowledge namespace cannot be empty".into());
    };
    if !first.is_ascii_lowercase() {
        return Err("knowledge namespace must start with lowercase ASCII letter [a-z]".into());
    }
    if !bytes
        .iter()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'_' || *b == b'-')
    {
        return Err("knowledge namespace may only contain [a-z0-9_-]".into());
    }
    Ok(trimmed.to_owned())
}

/// Validate a knowledge base note slug (`^[a-z0-9][a-z0-9_-]{0,63}$`).
pub fn validate_kb_slug(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    let bytes = trimmed.as_bytes();
    if !(1..=64).contains(&bytes.len()) {
        return Err("knowledge slug length must be in 1..=64".into());
    }
    let Some(&first) = bytes.first() else {
        return Err("knowledge slug cannot be empty".into());
    };
    if !(first.is_ascii_lowercase() || first.is_ascii_digit()) {
        return Err("knowledge slug must start with [a-z0-9]".into());
    }
    if !bytes
        .iter()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'_' || *b == b'-')
    {
        return Err("knowledge slug may only contain [a-z0-9_-]".into());
    }
    Ok(trimmed.to_owned())
}

/// Deterministically derive a valid slug (`^[a-z0-9][a-z0-9_-]{0,63}$`) from a title.
/// For ASCII titles, produces a hyphenated lowercase slug; for non-ASCII (e.g. pure CJK) titles,
/// produces a deterministic FNV-1a hex slug (`note-<16hex>`).
pub fn derive_kb_slug(title: &str) -> String {
    let mut out = String::new();
    let mut prev_dash = false;
    for ch in title.trim().chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            prev_dash = false;
        } else if (ch == '-' || ch == '_' || ch.is_whitespace()) && !out.is_empty() && !prev_dash {
            out.push('-');
            prev_dash = true;
        }
        if out.len() >= 48 {
            break;
        }
    }
    while out.ends_with('-') || out.ends_with('_') {
        out.pop();
    }
    if !out.is_empty() && validate_kb_slug(&out).is_ok() {
        return out;
    }
    // Deterministic 64-bit FNV-1a digest for non-ASCII titles.
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for b in title.trim().as_bytes() {
        hash ^= u64::from(*b);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("note-{hash:016x}")
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct KnowledgeConfig {
    /// Generic knowledge base master switch (default true).
    pub enabled: bool,
    /// Optional external read-only rules root directory (default `<data_dir>/knowledge`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rules_dir: Option<String>,
    /// Maximum active notes per namespace (default 200, range 10..=2000).
    pub max_notes_per_namespace: usize,
    /// Maximum body characters per note (default 1_600, range 200..=8_000).
    pub max_note_body_chars: usize,
    /// Maximum historical revisions retained per note (default 20, range 1..=100).
    pub max_revisions_per_note: usize,
    /// Maximum characters for L4 injected domain rule digest per turn (default 600, range 100..=1_600).
    pub l4_rules_max_chars: usize,
    /// Maximum number of auto-recalled notes injected into L4 per turn (default 3, range 0..=5).
    pub l4_recall_max_notes: usize,
    /// Maximum total characters for L4 auto-recalled notes per turn (default 800, range 100..=2_000).
    pub l4_recall_max_total_chars: usize,
}

impl Default for KnowledgeConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            rules_dir: None,
            max_notes_per_namespace: DEFAULT_KB_MAX_NOTES_PER_NAMESPACE,
            max_note_body_chars: DEFAULT_KB_MAX_NOTE_BODY_CHARS,
            max_revisions_per_note: DEFAULT_KB_MAX_REVISIONS_PER_NOTE,
            l4_rules_max_chars: DEFAULT_KB_L4_RULES_MAX_CHARS,
            l4_recall_max_notes: DEFAULT_KB_L4_RECALL_MAX_NOTES,
            l4_recall_max_total_chars: DEFAULT_KB_L4_RECALL_MAX_TOTAL_CHARS,
        }
    }
}

impl KnowledgeConfig {
    pub fn validate(&self) -> Result<(), String> {
        if let Some(dir) = &self.rules_dir {
            let trimmed = dir.trim();
            if trimmed.is_empty()
                || trimmed.contains('\0')
                || trimmed.contains('\n')
                || trimmed.contains('\r')
            {
                return Err("knowledge.rules_dir must be a valid non-empty path".into());
            }
        }
        if !(10..=2_000).contains(&self.max_notes_per_namespace) {
            return Err("knowledge.max_notes_per_namespace must be in 10..=2000".into());
        }
        if !(200..=8_000).contains(&self.max_note_body_chars) {
            return Err("knowledge.max_note_body_chars must be in 200..=8000".into());
        }
        if !(1..=100).contains(&self.max_revisions_per_note) {
            return Err("knowledge.max_revisions_per_note must be in 1..=100".into());
        }
        if !(100..=1_600).contains(&self.l4_rules_max_chars) {
            return Err("knowledge.l4_rules_max_chars must be in 100..=1600".into());
        }
        if self.l4_recall_max_notes > 5 {
            return Err("knowledge.l4_recall_max_notes must be in 0..=5".into());
        }
        if !(100..=2_000).contains(&self.l4_recall_max_total_chars) {
            return Err("knowledge.l4_recall_max_total_chars must be in 100..=2000".into());
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum KbConfidence {
    #[default]
    Tentative,
    Verified,
    Deprecated,
}

impl KbConfidence {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Tentative => "tentative",
            Self::Verified => "verified",
            Self::Deprecated => "deprecated",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim() {
            "tentative" => Some(Self::Tentative),
            "verified" => Some(Self::Verified),
            "deprecated" => Some(Self::Deprecated),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct KbNoteDto {
    pub note_id: String,
    pub namespace: String,
    pub slug: String,
    pub title: String,
    pub summary: String,
    pub body: String,
    pub tags: Vec<String>,
    pub source: String,
    pub confidence: KbConfidence,
    pub version: i64,
    pub pinned: bool,
    pub use_count: i64,
    pub last_used_at: i64,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct KbNoteRevisionDto {
    pub revision_id: String,
    pub note_id: String,
    pub namespace: String,
    pub version: i64,
    pub title: String,
    pub summary: String,
    pub body: String,
    pub tags: Vec<String>,
    pub confidence: KbConfidence,
    pub change_reason: String,
    pub updated_by: String,
    pub created_at: i64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct KbUpsertReq {
    pub namespace: String,
    /// Optional stable slug `^[a-z0-9][a-z0-9_-]{0,63}$`; derived from title when omitted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub slug: Option<String>,
    pub title: String,
    #[serde(default)]
    pub summary: String,
    pub body: String,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default)]
    pub confidence: KbConfidence,
    #[serde(default)]
    pub change_reason: String,
    #[serde(default)]
    pub pinned: Option<bool>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct KbSearchHit {
    pub kind: String, // "rule" | "note"
    pub namespace: String,
    pub ref_id: String, // "rules.md#<section>" or note_id
    pub slug: String,
    pub title: String,
    pub snippet: String,
    pub tags: Vec<String>,
    pub confidence: Option<KbConfidence>,
    pub score: f64,
    pub updated_at: i64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AdminKbNotesQuery {
    #[serde(default)]
    pub namespace: Option<String>,
    #[serde(default)]
    pub query: Option<String>,
    #[serde(default)]
    pub tag: Option<String>,
    #[serde(default)]
    pub limit: Option<usize>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AdminKbRollbackReq {
    pub version: i64,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn namespace_and_slug_validation_enforces_strict_grammar() {
        assert_eq!(validate_kb_namespace("minecraft").unwrap(), "minecraft");
        assert_eq!(validate_kb_namespace("lore_01-a").unwrap(), "lore_01-a");
        assert!(validate_kb_namespace("*").is_err());
        assert!(validate_kb_namespace("../etc").is_err());
        assert!(validate_kb_namespace("a").is_err());
        assert!(validate_kb_namespace("1abc").is_err());
        assert!(validate_kb_namespace("Minecraft").is_err());

        assert_eq!(
            validate_kb_slug("iron-mining_01").unwrap(),
            "iron-mining_01"
        );
        assert!(validate_kb_slug("").is_err());
        assert!(validate_kb_slug("../x").is_err());
        assert!(validate_kb_slug("UPPER").is_err());

        assert_eq!(derive_kb_slug("Iron Mining Tips!"), "iron-mining-tips");
        let cjk = derive_kb_slug("第一次下矿经验总结");
        assert!(cjk.starts_with("note-"));
        assert!(validate_kb_slug(&cjk).is_ok());
        assert_eq!(cjk, derive_kb_slug("第一次下矿经验总结"));
    }

    #[test]
    fn knowledge_config_defaults_validate() {
        let cfg = KnowledgeConfig::default();
        assert!(cfg.validate().is_ok());
        let bad = KnowledgeConfig {
            max_notes_per_namespace: 5,
            ..KnowledgeConfig::default()
        };
        assert!(bad.validate().is_err());
    }
}
