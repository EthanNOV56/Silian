//! Native memory types, provenance references, ranking, and storage/embedding ports.
use serde::{Deserialize, Serialize};
use silian_policy::{MembershipProof, Reader, Scope};
use silian_protocol::{ActorId, ConversationId};

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SourceKey {
    pub instance: String,
    pub kind: String,
    pub id: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SourceRef {
    pub key: SourceKey,
    pub rev: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Basis {
    pub term: i64,
    pub policy_rev: u64,
    pub memory_rev: u64,
    pub groups: Vec<MembershipProof>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Query {
    Text(String),
    ById(SourceKey),
    PersonCard(String),
    Neighbors(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Hit {
    pub source: SourceRef,
    pub basis_sources: Vec<SourceRef>,
    pub text: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Selection {
    pub basis: Basis,
    pub hits: Vec<Hit>,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Attribution {
    SelfReport,
    Observation,
    Hearsay,
    Inference,
}

impl Attribution {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::SelfReport => "self_report",
            Self::Observation => "observation",
            Self::Hearsay => "hearsay",
            Self::Inference => "inference",
        }
    }
    pub fn label_zh(&self) -> &'static str {
        match self {
            Self::SelfReport => "自述",
            Self::Observation => "观察",
            Self::Hearsay => "转述",
            Self::Inference => "推断",
        }
    }
    pub fn parse(raw: &str) -> Self {
        match raw {
            "self_report" => Self::SelfReport,
            "observation" => Self::Observation,
            "inference" => Self::Inference,
            _ => Self::Hearsay,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Material {
    Atom {
        text: String,
    },
    Summary {
        text: String,
        conversation: ConversationId,
        first_seq: i64,
        last_seq: i64,
    },
    Relation {
        from: String,
        predicate: String,
        to: String,
        asserted_by: ActorId,
        kind: Attribution,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Change {
    Correct(String),
    Forget,
    Adopt {
        item: Material,
        scope: Scope,
        inputs: Vec<SourceRef>,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WriteBasis {
    pub read: Basis,
    pub turn: String,
    pub attempt: i64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MemoryError {
    Invalid,
    Missing,
    Conflict,
    Stale,
    LostTerm,
    Corrupt,
    Unavailable,
}

pub trait MemoryStore {
    fn select(
        &self,
        reader: &Reader,
        query: &Query,
        limit: usize,
    ) -> Result<Selection, MemoryError>;
    fn apply(
        &self,
        reader: &Reader,
        basis: &WriteBasis,
        op_id: &str,
        source: &SourceRef,
        change: Change,
    ) -> Result<SourceRef, MemoryError>;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EmbedError {
    Timeout,
    Unavailable,
    InvalidOutput,
}

pub trait Embedder {
    fn model(&self) -> &str;
    fn fingerprint(&self) -> &str;
    fn dimension(&self) -> usize;
    fn route(&self) -> &str;
    fn allows_private(&self) -> bool;
    fn embed(&self, texts: &[&str]) -> Result<Vec<Option<Vec<f32>>>, EmbedError>;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RerankError {
    Timeout,
    Unavailable,
    InvalidOutput,
}

pub trait Reranker: Send + Sync {
    fn model(&self) -> &str;
    fn route(&self) -> &str;
    fn allows_private(&self) -> bool;
    /// Return candidate `(index, relevance_score)` pairs sorted best-first.
    /// Out-of-bounds or duplicate indices MUST be rejected as `RerankError::InvalidOutput`.
    fn rerank(
        &self,
        query: &str,
        documents: &[&str],
        top_n: usize,
    ) -> Result<Vec<(usize, f32)>, RerankError>;
}

pub enum Command<'a> {
    Search(&'a str),
    Forget(&'a str),
    Correct(&'a str, &'a str),
    Read(&'a str),
    Expand(&'a str),
    Summary(Vec<&'a str>),
    Card(&'a str),
    Neighbors(&'a str),
    Scope {
        kind: &'a str,
        key: &'a str,
        apply: bool,
    },
    Invalid,
}

pub fn command(text: &str) -> Option<Command<'_>> {
    let text = text.trim();
    if let Some(tail) = text.strip_prefix("/lmem forget-scope ") {
        let args = tail.split_whitespace().collect::<Vec<_>>();
        return Some(match args.as_slice() {
            [kind, key] => Command::Scope {
                kind,
                key,
                apply: false,
            },
            [kind, key, "apply"] => Command::Scope {
                kind,
                key,
                apply: true,
            },
            _ => Command::Invalid,
        });
    }
    let tail = text.strip_prefix("/记忆")?.trim();
    Some(match tail.split_once(char::is_whitespace) {
        Some(("忘记", id)) if id.split_whitespace().count() == 1 => Command::Forget(id.trim()),
        Some(("更正", args)) => match args.trim().split_once(char::is_whitespace) {
            Some((id, body)) if !body.trim().is_empty() => Command::Correct(id, body.trim()),
            _ => Command::Invalid,
        },
        Some(("摘要", args)) => Command::Summary(args.split_whitespace().collect()),
        Some(("人物卡", name)) if !name.trim().is_empty() => Command::Card(name.trim()),
        Some(("邻居", name)) if !name.trim().is_empty() => Command::Neighbors(name.trim()),
        Some(("搜索", text)) if !text.trim().is_empty() => Command::Search(text.trim()),
        Some(("查看" | "读", id)) if id.split_whitespace().count() == 1 => {
            Command::Read(id.trim())
        }
        Some(("展开", id)) if id.split_whitespace().count() == 1 => Command::Expand(id.trim()),
        _ => Command::Invalid,
    })
}

pub mod atom;
pub mod media_hash;
mod rank;
pub mod tokenize;

pub use atom::{
    AtomType, DecayType, MemoryStatus, compute_decay_score, compute_ttl, decay_importance_bp,
};
pub use media_hash::{
    DecodedImageFingerprint, ImageFormatKind, MAX_DECODE_ALLOC_BYTES, MAX_DECODE_DIMENSION,
    compute_dhash_from_luma9x8, compute_image_dhash, dhash_from_hex, dhash_hamming_distance,
    dhash_to_hex, sniff_image_format, transcode_gif_for_vision,
};
pub use rank::{
    Embeddings, QueryIntent, RankItem, RankOptions, classify_query_intent, cosine, normalize,
    rank_candidates, rank_candidates_v2, relevance, select_with_mmr_and_recency,
};
pub use tokenize::{
    build_fts_match_query, decode_vector_f32_le, encode_vector_f32_le, extract_terms,
    tokenize_for_fts,
};

/// Compute lowercase hex SHA-256 digest (reuses workspace `sha2` without adding dependencies).
pub fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}
