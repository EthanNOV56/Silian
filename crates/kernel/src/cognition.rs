use serde::{Deserialize, Serialize};
use serde_json::json;
use silian_memory::{
    DecayType, Embedder, RankItem, RankOptions, Reranker, SourceRef, cosine, rank_candidates,
    rank_candidates_v2, select_with_mmr_and_recency,
};
use silian_protocol::{CrossChatSnippet, Error, ToolConfig, VisionConfig};
use silian_world::{AdversarialKind, PersonaContext, SpeakerAuthMeta};
use std::collections::{BTreeMap, HashSet};

use crate::media::*;
use crate::roles::*;
use crate::tools::*;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Window {
    pub resource: String,
    pub start: i64,
    pub end: i64,
}
impl Window {
    pub fn valid(&self, now: i64) -> bool {
        self.resource == "silian" && self.start >= now && self.start < self.end
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Intent {
    Answer {},
    VolunteerFirst {},
    AskPreferredTime {},
    Accept { window: Window },
    Clarify {},
    Silent {},
    Defer { until: i64 },
}

impl Intent {
    pub fn kind_name(&self) -> &'static str {
        match self {
            Intent::Answer {} => "answer",
            Intent::VolunteerFirst {} => "volunteer_first",
            Intent::AskPreferredTime {} => "ask_preferred_time",
            Intent::Accept { .. } => "accept",
            Intent::Clarify {} => "clarify",
            Intent::Silent {} => "silent",
            Intent::Defer { .. } => "defer",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChatHold {
    Keep,
    #[default]
    Normal,
    Release,
}

impl ChatHold {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Keep => "keep",
            Self::Normal => "normal",
            Self::Release => "release",
        }
    }
}

/// Returns true if a chat reply clearly ends with a question (`?` or `？`), ignoring trailing
/// whitespace and closing quotes/brackets.
pub fn reply_ends_with_question(text: &str) -> bool {
    let trimmed = text
        .trim()
        .trim_end_matches(['"', '\'', '”', '’', '」', '』', ')', '）', '~', '～', ' ']);
    trimmed.ends_with('?') || trimmed.ends_with('？')
}

/// Returns true if a proactive Express output signals an intentional model veto (`[SKIP]`).
pub fn is_proactive_skip_signal(text: &str) -> bool {
    let norm = text
        .trim()
        .trim_matches(|c: char| matches!(c, '`' | '"' | '\'' | ' ' | '\n' | '\r'))
        .to_ascii_lowercase();
    matches!(
        norm.as_str(),
        "[skip]" | "skip" | "<skip>" | "(skip)" | "（skip）" | "【skip】"
    )
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Proposal {
    CheckAvailability {
        window: Window,
    },
    ToolCalls {
        calls: Vec<ToolCallProposal>,
    },
    Decide {
        intent: Intent,
        #[serde(default, alias = "facts")]
        fact_ids: Vec<String>,
        #[serde(default)]
        target_speaker_id: Option<String>,
        #[serde(default)]
        stance_hint: StanceHint,
        #[serde(default)]
        chat_hold: ChatHold,
    },
}

#[derive(Clone, Debug)]
pub struct SummaryPlan {
    pub key: String,
    pub room: String,
    pub first_seq: Option<i64>,
    pub last_seq: Option<i64>,
    pub leaves: Vec<SourceRef>,
    pub texts: Vec<String>,
    pub source_times_ms: Vec<i64>,
}

#[derive(Clone, Debug)]
pub struct SearchCandidate {
    pub source: SourceRef,
    pub text: String,
    pub known_at: i64,
    pub is_private: bool,
    pub cached_vector: Option<(String, usize, Vec<f32>)>,
    pub last_accessed_at: i64,
    pub importance_bp: u16,
    pub ttl_days: u32,
    pub decay_type: DecayType,
    pub pinned: bool,
    pub graph_score: f32,
    pub room_label: Option<String>,
}

/// Lightweight authorized vector-pool record scanned outside the SQLite write lock.
#[derive(Clone, Debug)]
pub struct VectorPoolEntry {
    pub source: SourceRef,
    pub is_private: bool,
    pub scope: String,
    pub known_at: i64,
    pub model: String,
    pub dimension: usize,
    pub vector: Vec<f32>,
}

#[derive(Clone, Debug)]
pub struct SearchPlan {
    pub query: String,
    pub is_private_reader: bool,
    pub candidates: Vec<SearchCandidate>,
    pub commitments: Vec<String>,
}

#[derive(Clone, Debug)]
pub struct RecallPrefilterPlan {
    pub query: String,
    pub expanded_query: Option<String>,
    pub is_private_reader: bool,
    pub top_k: usize,
    pub mmr_lambda: f32,
    pub recency_reserve: usize,
    pub protect_importance_bp: u16,
    pub candidates: Vec<SearchCandidate>,
    pub candidate_scopes: Vec<String>,
    pub vector_pool: Vec<VectorPoolEntry>,
    pub graph_hints: Vec<String>,
    pub commitments: Vec<String>,
}

#[derive(Clone, Debug)]
pub struct CandidateFact {
    pub source: Option<SourceRef>,
    pub text: String,
    pub scope: String,
    pub known_at: i64,
    pub room_label: Option<String>,
}

/// Deterministic, audience-authorized structured working-memory snapshot item shared
/// across `Deliberate`, `Express`, and `Review` (and proactive companion turns).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorkingMemoryItem {
    pub source: Option<SourceRef>,
    pub text: String,
    pub is_private: bool,
}

#[derive(Clone, Debug)]
pub struct TurnEvidence {
    pub message_id: String,
    pub speaker: String,
    pub text: String,
    pub occurred_at: i64,
}

#[derive(Clone, Debug)]
pub struct TurnView {
    pub turn: String,
    pub input: String,
    pub audience: String,
    pub kind: String,
    pub attempt: i64,
    pub revision: i64,
    pub valid_until: Option<i64>,
    pub term: i64,
    pub members: Vec<String>,
    pub audience_version: i64,
    pub bound_person: Option<String>,
    pub presented: Vec<String>,
    pub presented_messages: Vec<PresentedMessage>,
    pub presented_evidence: Vec<TurnEvidence>,
    pub public_facts: Vec<String>,
    pub candidate_facts: Vec<CandidateFact>,
    pub working_memory: Vec<WorkingMemoryItem>,
    pub private_context: Vec<String>,
    pub replies: i64,
    pub protected_sources: Vec<SourceRef>,
    pub sources: Vec<SourceRef>,
    pub recall_rooms: Vec<String>,
    pub history_rounds: Vec<HistoryRound>,
    pub relation_persons: Vec<RelationCandidatePerson>,
    pub relation_recent_context: Vec<String>,
    pub existing_relations: Vec<String>,
    pub tone: String,
    pub summary_plan: Option<SummaryPlan>,
    pub search_plan: Option<SearchPlan>,
    pub recall_prefilter: Option<RecallPrefilterPlan>,
    pub proactive_reason_key: Option<String>,
    pub trigger_kind: String,
    pub group_thread_context: Vec<String>,
    pub persona: Option<PersonaContext>,
    pub speakers: Vec<SpeakerAuthMeta>,
    pub adversarial_flags: Vec<AdversarialKind>,
    pub persona_guard_snippets: Vec<String>,
    pub agentic_recall_max_steps: usize,
    pub agentic_memorize_enabled: bool,
    pub cross_chat_context: Vec<CrossChatSnippet>,
    pub search_enabled: bool,
    pub primary_actor: String,
    pub primary_person: String,
    pub direct_addressed_actors: Vec<String>,
    pub private_memory_guard_texts: Vec<String>,
    pub pending_media: Vec<TurnMediaItem>,
    pub closing_candidate: bool,
    pub tz_offset_ms: i64,
    pub current_group_name: Option<String>,
    pub shared_groups: Vec<SharedGroupBrief>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AdoptedRelation {
    pub message_id: String,
    pub subject: String,
    pub predicate: String,
    pub object: String,
    pub asserted_by: String,
    pub attribution: String,
}

pub struct CheckedDecision {
    intent: Intent,
    reply: Option<String>,
    summary: Option<(SummaryPlan, String)>,
    summary_atoms: Vec<ExtractedAtom>,
    summary_topics: Vec<String>,
    relations: Vec<AdoptedRelation>,
    recalled_sources: Vec<SourceRef>,
    memorize: Vec<MemorizeProposal>,
    silent_reason: Option<String>,
    used_private_context: bool,
    is_command_reply: bool,
    chat_hold: ChatHold,
    provider_filtered: bool,
    quarantine_prior_history: bool,
}

impl CheckedDecision {
    pub fn intent(&self) -> &Intent {
        &self.intent
    }
    pub fn reply(&self) -> Option<&str> {
        self.reply.as_deref()
    }
    pub fn summary(&self) -> Option<(&SummaryPlan, &str)> {
        self.summary
            .as_ref()
            .map(|(plan, text)| (plan, text.as_str()))
    }
    pub fn summary_atoms(&self) -> &[ExtractedAtom] {
        &self.summary_atoms
    }
    pub fn summary_topics(&self) -> &[String] {
        &self.summary_topics
    }
    pub fn relations(&self) -> &[AdoptedRelation] {
        &self.relations
    }
    pub fn recalled_sources(&self) -> &[SourceRef] {
        &self.recalled_sources
    }
    pub fn memorize(&self) -> &[MemorizeProposal] {
        &self.memorize
    }
    pub fn silent_reason(&self) -> Option<&str> {
        self.silent_reason.as_deref()
    }
    pub fn used_private_context(&self) -> bool {
        self.used_private_context
    }
    pub fn is_command_reply(&self) -> bool {
        self.is_command_reply
    }
    pub fn chat_hold(&self) -> ChatHold {
        self.chat_hold
    }
    pub fn provider_filtered(&self) -> bool {
        self.provider_filtered
    }
    pub fn quarantine_prior_history(&self) -> bool {
        self.quarantine_prior_history
    }
    pub fn silent() -> Self {
        Self {
            intent: Intent::Silent {},
            reply: None,
            summary: None,
            summary_atoms: Vec::new(),
            summary_topics: Vec::new(),
            relations: Vec::new(),
            recalled_sources: Vec::new(),
            memorize: Vec::new(),
            silent_reason: None,
            used_private_context: false,
            is_command_reply: false,
            chat_hold: ChatHold::Release,
            provider_filtered: false,
            quarantine_prior_history: false,
        }
    }
    fn silent_with(reason: impl Into<String>) -> Self {
        Self {
            intent: Intent::Silent {},
            reply: None,
            summary: None,
            summary_atoms: Vec::new(),
            summary_topics: Vec::new(),
            relations: Vec::new(),
            recalled_sources: Vec::new(),
            memorize: Vec::new(),
            silent_reason: Some(reason.into()),
            used_private_context: false,
            is_command_reply: false,
            chat_hold: ChatHold::Release,
            provider_filtered: false,
            quarantine_prior_history: false,
        }
    }
    fn provider_filtered_with(reason: impl Into<String>) -> Self {
        Self {
            intent: Intent::Silent {},
            reply: None,
            summary: None,
            summary_atoms: Vec::new(),
            summary_topics: Vec::new(),
            relations: Vec::new(),
            recalled_sources: Vec::new(),
            memorize: Vec::new(),
            silent_reason: Some(reason.into()),
            used_private_context: false,
            is_command_reply: false,
            chat_hold: ChatHold::Release,
            provider_filtered: true,
            quarantine_prior_history: false,
        }
    }
    pub fn command_reply(text: String) -> Self {
        Self {
            intent: Intent::Answer {},
            reply: Some(text),
            summary: None,
            summary_atoms: Vec::new(),
            summary_topics: Vec::new(),
            relations: Vec::new(),
            recalled_sources: Vec::new(),
            memorize: Vec::new(),
            silent_reason: None,
            used_private_context: false,
            is_command_reply: true,
            chat_hold: ChatHold::Normal,
            provider_filtered: false,
            quarantine_prior_history: false,
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub struct CommitRef {
    pub turn: String,
    pub decision_version: i64,
    pub message: Option<String>,
    pub action: Option<String>,
}

#[derive(Clone, Debug)]
pub struct CallContext {
    pub id: String,
    pub deadline: i64,
}

pub trait Calendar {
    fn availability(&self, window: &Window) -> Result<bool, Error>;
}

pub trait DecisionStore: Calendar {
    fn finish_call(
        &self,
        v: &TurnView,
        call: &CallContext,
        now: i64,
        valid: bool,
    ) -> Result<(), Error>;
    fn record_call_audit(&self, _audit: &CallAuditRecord) -> Result<(), Error> {
        Ok(())
    }
    fn record_tool_audit(&self, _audit: &ToolAuditRecord) -> Result<(), Error> {
        Ok(())
    }
    fn load_tool_config(&self) -> Result<ToolConfig, Error> {
        Ok(ToolConfig::default())
    }
    fn is_feature_enabled(&self, _scope: &str, _feature: &str) -> Result<bool, Error> {
        Ok(false)
    }
    fn load_vision_config(&self) -> Result<VisionConfig, Error> {
        Ok(VisionConfig::default())
    }
    fn lookup_media_cache_by_md5(
        &self,
        _scopes: &[&str],
        _md5: &str,
    ) -> Result<Option<CachedMediaAsset>, Error> {
        Ok(None)
    }
    fn lookup_media_cache_by_sha256(
        &self,
        _scopes: &[&str],
        _sha256: &str,
    ) -> Result<Option<CachedMediaAsset>, Error> {
        Ok(None)
    }
    fn lookup_media_cache_dhash_candidates(
        &self,
        _scopes: &[&str],
        _limit: usize,
    ) -> Result<Vec<CachedMediaAsset>, Error> {
        Ok(Vec::new())
    }
    fn record_media_resolution(
        &self,
        _v: &TurnView,
        _rec: &MediaResolutionRecord,
    ) -> Result<(), Error> {
        Ok(())
    }
    fn refresh_turn_media_context(
        &self,
        _v: &TurnView,
        _now: i64,
    ) -> Result<Option<RefreshedTurnMediaContext>, Error> {
        Ok(None)
    }
    fn record_guard_anomaly(
        &self,
        _v: &TurnView,
        _kind: &str,
        _detail: &str,
        _now: i64,
    ) -> Result<(), Error> {
        Ok(())
    }
    /// Read-only helper fetching authorized candidate texts & metadata for vector-pool winners
    /// not already present in the FTS/recency candidate slice.
    fn load_recall_sources(
        &self,
        _v: &TurnView,
        _refs: &[SourceRef],
        _now: i64,
    ) -> Result<Vec<(SearchCandidate, String)>, Error> {
        Ok(Vec::new())
    }
    /// Execute a bounded read-only follow-up recall sub-query strictly inside the turn's authorized domain.
    fn execute_recall_subquery(
        &self,
        _v: &TurnView,
        _sub: &RecallSubQuery,
        _offered: &[CandidateFact],
        _now: i64,
    ) -> Result<Vec<CandidateFact>, Error> {
        Ok(Vec::new())
    }
    /// Read-only helper returning active memory source texts for post-commit content-filter
    /// bisection. Each entry is `(SourceRef, text, is_private)` for currently active rows.
    fn load_memory_source_texts(
        &self,
        _v: &TurnView,
        _refs: &[SourceRef],
    ) -> Result<Vec<(SourceRef, String, bool)>, Error> {
        Ok(Vec::new())
    }
    /// Non-destructively quarantine specific long-term memory sources (`state='quarantined'`)
    /// verified to trigger an upstream provider content filter.
    fn quarantine_memory_sources(
        &self,
        _v: &TurnView,
        _sources: &[SourceRef],
        _reason: &str,
        _now: i64,
    ) -> Result<usize, Error> {
        Ok(0)
    }
    fn finished(&self, v: &TurnView) -> Result<Option<CommitRef>, Error>;
    fn begin_attempt(&self, now: i64) -> Result<Option<TurnView>, Error>;
    fn record_call(
        &self,
        v: &TurnView,
        role: &str,
        route: &str,
        now: i64,
        deadline: i64,
    ) -> Result<CallContext, Error>;
    fn commit(&self, v: &TurnView, d: &CheckedDecision, now: i64) -> Result<CommitRef, Error>;
    /// Persist post-commit single-writer `Role::Reflect` outputs (relations, memorize atoms,
    /// discrete social grades) guarded by an active/unrecalled leaf-source fence.
    /// When `reflection` is `None` (Reflect skipped/failed), falls back to safe default social
    /// observation for non-adversarial direct interlocutors.
    fn commit_reflection(
        &self,
        _v: &TurnView,
        _reflection: Option<&ValidatedReflection>,
        _now: i64,
    ) -> Result<(), Error> {
        Ok(())
    }
}

fn memory_tool_specs() -> Vec<ToolSpec> {
    vec![
        ToolSpec {
            name: "memory_search".into(),
            description: "Search authorized memories in the current room/domain by keyword, optional speaker_only filter, optional authorized group name/alias/id filter, and optional UTC ms time range.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "query": { "type": "string", "description": "Concise search keywords (1-200 chars)" },
                    "speaker_only": { "type": "boolean", "description": "Restrict to current speaker's messages" },
                    "group": { "type": "string", "description": "Optional authorized group name, alias, or group_id substring filter" },
                    "room": { "type": "string", "description": "Alias of group: optional authorized group name, alias, or group_id substring filter" },
                    "after_ms": { "type": "integer", "description": "Optional inclusive lower timestamp bound (UTC ms)" },
                    "before_ms": { "type": "integer", "description": "Optional inclusive upper timestamp bound (UTC ms)" }
                },
                "required": ["query"],
                "additionalProperties": false
            }),
            side_effect: SideEffectClass::ReadOnlyLocal,
            allow_private_input: true,
            requires_feature: None,
            mcp_server: None,
        },
        ToolSpec {
            name: "memory_read_source".into(),
            description: "Expand the authorized underlying leaf messages of an already offered summary/atom fact ID (e.g. e1).".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "id": { "type": "string", "description": "Offered fact ID such as e1" }
                },
                "required": ["id"],
                "additionalProperties": false
            }),
            side_effect: SideEffectClass::ReadOnlyLocal,
            allow_private_input: true,
            requires_feature: None,
            mcp_server: None,
        },
        ToolSpec {
            name: "memory_graph_neighbors".into(),
            description: "Lookup authorized relationship graph neighbors for a person or entity name.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "entity": { "type": "string", "description": "Entity or person name (1-64 chars)" }
                },
                "required": ["entity"],
                "additionalProperties": false
            }),
            side_effect: SideEffectClass::ReadOnlyLocal,
            allow_private_input: true,
            requires_feature: None,
            mcp_server: None,
        },
    ]
}

fn is_memory_tool_name(name: &str) -> bool {
    matches!(
        name,
        "memory_search" | "memory_read_source" | "memory_graph_neighbors"
    )
}

fn parse_memory_tool_call(call: &ToolCallProposal) -> Result<RecallSubQuery, &'static str> {
    let Some(obj) = call.arguments.as_object() else {
        return Err("memory_tool_args_must_be_object");
    };
    match call.name.as_str() {
        "memory_search" => {
            let query = obj
                .get("query")
                .and_then(serde_json::Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or("missing_query")?
                .to_owned();
            let speaker_only = obj
                .get("speaker_only")
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(false);
            let after_ms = obj.get("after_ms").and_then(serde_json::Value::as_i64);
            let before_ms = obj.get("before_ms").and_then(serde_json::Value::as_i64);
            let group = obj
                .get("group")
                .or_else(|| obj.get("room"))
                .and_then(serde_json::Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            Ok(RecallSubQuery::Search {
                query,
                speaker_only,
                after_ms,
                before_ms,
                group,
            })
        }
        "memory_read_source" => {
            let id = obj
                .get("id")
                .and_then(serde_json::Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or("missing_id")?
                .to_owned();
            Ok(RecallSubQuery::ReadSource { id })
        }
        "memory_graph_neighbors" => {
            let entity = obj
                .get("entity")
                .and_then(serde_json::Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or("missing_entity")?
                .to_owned();
            Ok(RecallSubQuery::GraphNeighbors { entity })
        }
        _ => Err("unknown_memory_tool"),
    }
}

/// Format a privacy-safe debug diagnostic string for `review_block` silences.
/// - In private chats (where `/debug on` can only be enabled by the Owner and there are no other
///   readers), include a sanitized, secret-guarded, bounded excerpt of the reviewer's `reason`.
/// - In group chats, never echo raw `review_reason` to the room so a block triggered by
///   `protected_context` can never leak private facts back into the group.
fn format_review_block_silent_reason(
    stage: &str,
    audience_kind: &str,
    raw_reason: Option<&str>,
) -> String {
    if audience_kind != "private" {
        return format!(
            "stage={stage} | reason=review_block | detail=(群聊已脱敏，请至 Admin 审计或私聊排查)"
        );
    }
    let Some(raw) = raw_reason else {
        return format!("stage={stage} | reason=review_block | detail=(审核模型未提供具体原因)");
    };
    let mut collapsed = String::with_capacity(raw.len().min(256));
    let mut prev_space = true;
    for ch in raw.chars() {
        if ch.is_control() || ch.is_whitespace() {
            if !prev_space {
                collapsed.push(' ');
                prev_space = true;
            }
        } else {
            collapsed.push(ch);
            prev_space = false;
        }
    }
    let cleaned = collapsed.trim();
    if cleaned.is_empty() {
        return format!("stage={stage} | reason=review_block | detail=(审核模型未提供具体原因)");
    }
    if check_output_guards(cleaned, &[], &[]).is_err() {
        return format!("stage={stage} | reason=review_block | detail=(已脱敏：含受限内容)");
    }
    let bounded: String = cleaned.chars().take(180).collect();
    format!("stage={stage} | reason=review_block | detail={bounded}")
}

enum RoleCallErr {
    Store(Error),
    Model(ModelError),
}

impl RoleCallErr {
    fn into_store_error(self) -> Error {
        match self {
            RoleCallErr::Store(err) => err,
            RoleCallErr::Model(err) => match err {
                ModelError::InvalidOutput => Error::Invalid,
                ModelError::Unauthorized => Error::Unauthorized,
                ModelError::ContextOverflow | ModelError::BudgetExhausted => Error::Unavailable,
                _ => Error::Unavailable,
            },
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn call_role_detailed<T>(
    store: &impl DecisionStore,
    gateway: &dyn RoleGateway,
    v: &TurnView,
    role: Role,
    draft_id: Option<&str>,
    clock: &impl Fn() -> Result<i64, Error>,
    diag: &mut Option<String>,
    invoke: impl FnOnce(&CallContext, i64) -> Result<RoleResult<T>, ModelError>,
    classify_outcome: impl FnOnce(&T) -> (&'static str, Option<String>),
) -> Result<RoleResult<T>, RoleCallErr> {
    let policy = gateway.policy(role);
    let started = clock().map_err(RoleCallErr::Store)?;
    let timeout_i64 = i64::try_from(policy.timeout_ms).unwrap_or(15_000).max(100);
    let deadline = started
        .checked_add(timeout_i64)
        .ok_or(RoleCallErr::Store(Error::Invalid))?;
    let cx = match store.record_call(v, role.as_str(), &policy.provider_id, started, deadline) {
        Ok(cx) => cx,
        Err(Error::Invalid) => {
            *diag = Some(format!(
                "stage={} | reason=call_budget_exhausted",
                role.as_str()
            ));
            return Err(RoleCallErr::Store(Error::Invalid));
        }
        Err(err) => {
            *diag = Some(format!(
                "stage={} | reason=record_call_{err:?}",
                role.as_str()
            ));
            return Err(RoleCallErr::Store(err));
        }
    };
    let result = invoke(&cx, started);
    let finished = clock().map_err(RoleCallErr::Store)?;
    let valid = result.is_ok();
    let finish_res = store.finish_call(v, &cx, finished, valid);

    let (outcome_kind, meta, review_reason) = match &result {
        Ok(res) => {
            let (kind, reason) = classify_outcome(&res.value);
            let final_kind = if finish_res.is_err() {
                if finished >= cx.deadline {
                    "expired"
                } else {
                    "stale"
                }
            } else {
                kind
            };
            (final_kind.to_owned(), res.meta.clone(), reason)
        }
        Err(err) => (
            err.outcome_kind().to_owned(),
            CallMeta {
                http_status: err.http_status(),
                ..CallMeta::default()
            },
            None,
        ),
    };

    let latency_ms = finished.saturating_sub(started);
    let audit = CallAuditRecord {
        call_id: cx.id.clone(),
        turn: v.turn.clone(),
        attempt: v.attempt,
        conversation: v.audience.clone(),
        role,
        provider_id: policy.provider_id.clone(),
        model: policy.model.clone(),
        input_watermark: v.revision,
        started_at: started,
        finished_at: finished,
        outcome_kind: outcome_kind.clone(),
        meta: meta.clone(),
        draft_id: draft_id.map(str::to_owned),
        review_reason,
        config_summary_json: policy.effective_config_summary().to_string(),
    };
    let _ = store.record_call_audit(&audit);

    if result.is_err() || finish_res.is_err() {
        let http_part = meta
            .http_status
            .map(|code| format!(" http={code}"))
            .unwrap_or_default();
        let filter_reason = match &result {
            Err(ModelError::ContentFiltered {
                reason: Some(r), ..
            }) if !r.is_empty() => Some(r.as_str()),
            _ => None,
        };
        *diag = Some(format!(
            "stage={} | reason={outcome_kind}{http_part}",
            role.as_str()
        ));
        tracing::warn!(
            turn_id = %v.turn,
            attempt = v.attempt,
            conv = %v.audience,
            role = role.as_str(),
            model = %policy.model,
            outcome = %outcome_kind,
            http_status = ?meta.http_status,
            filter_reason = ?filter_reason,
            latency_ms,
            "role call failed or stale"
        );
    } else {
        tracing::info!(
            turn_id = %v.turn,
            attempt = v.attempt,
            conv = %v.audience,
            role = role.as_str(),
            model = %policy.model,
            call_id = %cx.id,
            outcome = %outcome_kind,
            http_status = ?meta.http_status,
            latency_ms,
            prompt_tokens = ?meta.usage.prompt_tokens,
            completion_tokens = ?meta.usage.completion_tokens,
            "role call completed"
        );
    }

    if let Err(err) = result {
        return Err(RoleCallErr::Model(err));
    }
    finish_res.map_err(RoleCallErr::Store)?;
    result.map_err(RoleCallErr::Model)
}

#[allow(clippy::too_many_arguments)]
fn call_role<T>(
    store: &impl DecisionStore,
    gateway: &dyn RoleGateway,
    v: &TurnView,
    role: Role,
    draft_id: Option<&str>,
    clock: &impl Fn() -> Result<i64, Error>,
    diag: &mut Option<String>,
    invoke: impl FnOnce(&CallContext, i64) -> Result<RoleResult<T>, ModelError>,
    classify_outcome: impl FnOnce(&T) -> (&'static str, Option<String>),
) -> Result<RoleResult<T>, Error> {
    call_role_detailed(
        store,
        gateway,
        v,
        role,
        draft_id,
        clock,
        diag,
        invoke,
        classify_outcome,
    )
    .map_err(RoleCallErr::into_store_error)
}

fn prefilter_recall_candidates(
    store: &impl DecisionStore,
    v: &TurnView,
    plan: &RecallPrefilterPlan,
    embedder: Option<&dyn Embedder>,
    reranker: Option<&dyn Reranker>,
    now: i64,
    turn_id: &str,
) -> Vec<CandidateFact> {
    let effective_query = plan
        .expanded_query
        .as_deref()
        .filter(|q| !q.trim().is_empty())
        .unwrap_or(plan.query.as_str());

    let mut working_candidates = plan.candidates.clone();
    let mut working_scopes = plan.candidate_scopes.clone();

    let mut query_vec: Option<Vec<f32>> = None;
    let mut doc_vecs: Vec<Option<Vec<f32>>> = working_candidates
        .iter()
        .map(|c| {
            let emb = embedder?;
            let (fp, dim, vec) = c.cached_vector.as_ref()?;
            if fp == emb.fingerprint()
                && *dim == emb.dimension()
                && vec.len() == emb.dimension()
                && vec.iter().all(|x| x.is_finite())
            {
                Some(vec.clone())
            } else {
                None
            }
        })
        .collect();

    let mut vector_hits = doc_vecs.iter().filter(|v| v.is_some()).count();
    if let Some(emb) = embedder {
        let can_send_query = !plan.is_private_reader || emb.allows_private();
        if can_send_query {
            let mut batch_texts: Vec<&str> = vec![effective_query];
            let mut missing_indices: Vec<usize> = Vec::new();
            // Embed query plus at most 8 missing candidates on the hot path so latency stays bounded.
            for (idx, c) in working_candidates.iter().enumerate() {
                if missing_indices.len() >= 8 {
                    break;
                }
                if doc_vecs.get(idx).is_some_and(Option::is_none)
                    && (!c.is_private || emb.allows_private())
                {
                    missing_indices.push(idx);
                    batch_texts.push(c.text.as_str());
                }
            }
            match emb.embed(&batch_texts) {
                Ok(mut encoded) if encoded.len() == batch_texts.len() => {
                    let q = encoded.remove(0);
                    if q.as_ref().is_some_and(|v| v.len() == emb.dimension()) {
                        query_vec = q;
                    }
                    for (idx, vec_opt) in missing_indices.into_iter().zip(encoded) {
                        if vec_opt.as_ref().is_some_and(|v| v.len() == emb.dimension())
                            && let Some(slot) = doc_vecs.get_mut(idx)
                        {
                            *slot = vec_opt;
                            vector_hits += 1;
                        }
                    }
                }
                Ok(_) => {
                    tracing::warn!(
                        turn_id,
                        "hybrid recall prefilter embedder returned unexpected vector count; falling back to BM25"
                    );
                }
                Err(err) => {
                    tracing::warn!(
                        turn_id,
                        error = ?err,
                        "hybrid recall prefilter embedder failed; falling back to BM25"
                    );
                }
            }
        }
    }

    // Source C: binary vector scan pool outside SQLite lock; lazily fetch texts only for top matches
    // not already in the FTS/recency/graph working set.
    if let (Some(emb), Some(qv)) = (embedder, query_vec.as_deref())
        && !plan.vector_pool.is_empty()
    {
        let existing: HashSet<&silian_memory::SourceKey> =
            working_candidates.iter().map(|c| &c.source.key).collect();
        let mut pool_scored: Vec<(usize, f32)> = Vec::new();
        for (i, entry) in plan.vector_pool.iter().enumerate() {
            if existing.contains(&entry.source.key) {
                continue;
            }
            if entry.model == emb.fingerprint()
                && entry.dimension == emb.dimension()
                && entry.vector.len() == emb.dimension()
            {
                let sim = cosine(qv, &entry.vector);
                if sim > 0.15 {
                    pool_scored.push((i, sim));
                }
            }
        }
        pool_scored.sort_by(|a, b| {
            b.1.total_cmp(&a.1).then_with(|| {
                plan.vector_pool
                    .get(a.0)
                    .map(|x| &x.source.key)
                    .cmp(&plan.vector_pool.get(b.0).map(|x| &x.source.key))
            })
        });
        let fetch_cap = (plan.top_k * 2).max(48);
        let to_fetch: Vec<SourceRef> = pool_scored
            .into_iter()
            .take(fetch_cap)
            .filter_map(|(i, _)| plan.vector_pool.get(i).map(|x| x.source.clone()))
            .collect();
        if !to_fetch.is_empty()
            && let Ok(fetched) = store.load_recall_sources(v, &to_fetch, now)
        {
            for (cand, scope) in fetched {
                let vec_opt = cand
                    .cached_vector
                    .as_ref()
                    .filter(|(fp, dim, vec)| {
                        fp == emb.fingerprint()
                            && *dim == emb.dimension()
                            && vec.len() == emb.dimension()
                            && vec.iter().all(|x| x.is_finite())
                    })
                    .map(|(_, _, vec)| vec.clone());
                if vec_opt.is_some() {
                    vector_hits += 1;
                }
                working_candidates.push(cand);
                working_scopes.push(scope);
                doc_vecs.push(vec_opt);
            }
        }
    }

    let items: Vec<RankItem<'_>> = working_candidates
        .iter()
        .enumerate()
        .map(|(i, c)| RankItem {
            key: &c.source.key,
            text: &c.text,
            known_at: c.known_at,
            vector: doc_vecs.get(i).and_then(Option::as_deref),
            last_accessed_at: c.last_accessed_at,
            importance_bp: c.importance_bp,
            ttl_days: c.ttl_days,
            decay_type: c.decay_type,
            pinned: c.pinned,
            graph_score: c.graph_score,
        })
        .collect();
    let k = plan.top_k.clamp(4, 64);

    // Stage 1: Dual-path fusion (sparse + dense + graph + intent + importance/decay), pre-MMR pool.
    let pre_mmr_limit = (k * 2).max(32).min(items.len());
    let mut fused_scored = rank_candidates_v2(
        effective_query,
        query_vec.as_deref(),
        &items,
        now,
        &RankOptions {
            limit: pre_mmr_limit,
            mmr_lambda: 1.0,
            recency_reserve: 0,
            protect_importance_bp: plan.protect_importance_bp,
        },
    );

    // Stage 2: Optional external Rerank with strict `allow_private` isolation & fail-safe fallback.
    let mut rerank_used = false;
    if let Some(rr) = reranker
        && fused_scored.len() > 1
    {
        let top_n = fused_scored.len().min(20);
        let (top_slice, tail_slice) = fused_scored.split_at(top_n);
        let touches_private = plan.is_private_reader
            || top_slice
                .iter()
                .any(|(idx, _)| working_candidates.get(*idx).is_some_and(|c| c.is_private));
        if !touches_private || rr.allows_private() {
            let docs: Vec<&str> = top_slice
                .iter()
                .filter_map(|(idx, _)| working_candidates.get(*idx).map(|c| c.text.as_str()))
                .collect();
            match rr.rerank(effective_query, &docs, top_n) {
                Ok(rr_scores) => {
                    let mut seen_local = HashSet::new();
                    let mut valid = !rr_scores.is_empty();
                    let mut reranked: Vec<(usize, f32)> = Vec::with_capacity(fused_scored.len());
                    for (local_idx, score) in rr_scores {
                        let Some(&(global_idx, _)) = top_slice.get(local_idx) else {
                            valid = false;
                            break;
                        };
                        if !score.is_finite() || !seen_local.insert(local_idx) {
                            valid = false;
                            break;
                        }
                        reranked.push((global_idx, score.max(0.0)));
                    }
                    if valid {
                        // Preserve any tail entries after top_n with downscaled scores.
                        for (local_idx, &(global_idx, old_score)) in top_slice.iter().enumerate() {
                            if !seen_local.contains(&local_idx) {
                                reranked.push((global_idx, old_score * 0.01));
                            }
                        }
                        for &(global_idx, old_score) in tail_slice {
                            reranked.push((global_idx, old_score * 0.01));
                        }
                        fused_scored = reranked;
                        rerank_used = true;
                    } else {
                        tracing::warn!(
                            turn_id,
                            model = rr.model(),
                            "reranker returned invalid or duplicate indices; keeping dual-path order"
                        );
                    }
                }
                Err(err) => {
                    tracing::warn!(
                        turn_id,
                        model = rr.model(),
                        error = ?err,
                        "reranker call failed; keeping dual-path order"
                    );
                }
            }
        } else {
            tracing::debug!(
                turn_id,
                model = rr.model(),
                "skipped reranker due to allow_private=false privacy gate"
            );
        }
    }

    // Stage 3: Recency reserve + MMR diversity reranking.
    let ranked = select_with_mmr_and_recency(
        &items,
        &fused_scored,
        &RankOptions {
            limit: k,
            mmr_lambda: plan.mmr_lambda,
            recency_reserve: plan.recency_reserve,
            protect_importance_bp: plan.protect_importance_bp,
        },
    );

    tracing::info!(
        turn_id,
        total_candidates = working_candidates.len(),
        vector_pool = plan.vector_pool.len(),
        vector_hits,
        query_embedded = query_vec.is_some(),
        rerank_used,
        selected_k = ranked.len(),
        "hybrid recall prefilter completed"
    );

    let mut out =
        Vec::with_capacity(plan.commitments.len() + plan.graph_hints.len() + ranked.len());
    for comm in &plan.commitments {
        out.push(CandidateFact {
            source: None,
            text: comm.clone(),
            scope: "commitment".into(),
            known_at: now,
            room_label: None,
        });
    }
    for hint in &plan.graph_hints {
        out.push(CandidateFact {
            source: None,
            text: hint.clone(),
            scope: "graph".into(),
            known_at: now,
            room_label: None,
        });
    }
    for (idx, _) in ranked {
        let Some(c) = working_candidates.get(idx) else {
            continue;
        };
        let scope = working_scopes.get(idx).cloned().unwrap_or_else(|| {
            if c.is_private {
                "private".into()
            } else {
                "group".into()
            }
        });
        out.push(CandidateFact {
            source: Some(c.source.clone()),
            text: c.text.clone(),
            scope,
            known_at: c.known_at,
            room_label: c.room_label.clone(),
        });
    }
    out
}

fn execute_search(plan: &SearchPlan, embedder: Option<&dyn Embedder>, now: i64) -> String {
    let mut query_vec: Option<Vec<f32>> = None;
    let mut doc_vecs: Vec<Option<Vec<f32>>> = plan
        .candidates
        .iter()
        .map(|c| {
            let emb = embedder?;
            let (fp, dim, vec) = c.cached_vector.as_ref()?;
            if fp == emb.fingerprint()
                && *dim == emb.dimension()
                && vec.len() == emb.dimension()
                && vec.iter().all(|x| x.is_finite())
            {
                Some(vec.clone())
            } else {
                None
            }
        })
        .collect();

    if let Some(emb) = embedder {
        let can_send_query = !plan.is_private_reader || emb.allows_private();
        if can_send_query {
            let mut batch_texts: Vec<&str> = vec![plan.query.as_str()];
            let mut missing_indices: Vec<usize> = Vec::new();
            for (idx, c) in plan.candidates.iter().enumerate() {
                if doc_vecs.get(idx).is_some_and(Option::is_none)
                    && (!c.is_private || emb.allows_private())
                {
                    missing_indices.push(idx);
                    batch_texts.push(c.text.as_str());
                }
            }
            if let Ok(mut encoded) = emb.embed(&batch_texts)
                && encoded.len() == batch_texts.len()
            {
                let q = encoded.remove(0);
                if q.as_ref().is_some_and(|v| v.len() == emb.dimension()) {
                    query_vec = q;
                }
                for (idx, vec_opt) in missing_indices.into_iter().zip(encoded) {
                    if vec_opt.as_ref().is_some_and(|v| v.len() == emb.dimension())
                        && let Some(slot) = doc_vecs.get_mut(idx)
                    {
                        *slot = vec_opt;
                    }
                }
            }
        }
    }

    let items: Vec<RankItem<'_>> = plan
        .candidates
        .iter()
        .enumerate()
        .map(|(i, c)| RankItem {
            key: &c.source.key,
            text: &c.text,
            known_at: c.known_at,
            vector: doc_vecs.get(i).and_then(Option::as_deref),
            last_accessed_at: c.last_accessed_at,
            importance_bp: c.importance_bp,
            ttl_days: c.ttl_days,
            decay_type: c.decay_type,
            pinned: c.pinned,
            graph_score: c.graph_score,
        })
        .collect();

    let ranked = rank_candidates(&plan.query, query_vec.as_deref(), &items, now, 5);
    let mut results: Vec<String> = plan.commitments.clone();
    for (idx, _) in ranked {
        let Some(cand) = plan.candidates.get(idx) else {
            continue;
        };
        let text = &cand.text;
        if !results.iter().any(|r| r == text) {
            results.push(text.clone());
        }
    }
    if results.is_empty() {
        "没有可用记录。".into()
    } else {
        results.join("；")
    }
}

pub fn run_turn(
    store: &impl DecisionStore,
    gateway: &dyn RoleGateway,
    v: &TurnView,
    clock: impl Fn() -> Result<i64, Error>,
) -> Result<CommitRef, Error> {
    run_turn_with_options(store, gateway, None, None, v, clock)
}

pub fn run_turn_with_embedder(
    store: &impl DecisionStore,
    gateway: &dyn RoleGateway,
    embedder: Option<&dyn Embedder>,
    v: &TurnView,
    clock: impl Fn() -> Result<i64, Error>,
) -> Result<CommitRef, Error> {
    run_turn_with_options(store, gateway, embedder, None, v, clock)
}

pub fn run_turn_with_options(
    store: &impl DecisionStore,
    gateway: &dyn RoleGateway,
    embedder: Option<&dyn Embedder>,
    reranker: Option<&dyn Reranker>,
    v: &TurnView,
    clock: impl Fn() -> Result<i64, Error>,
) -> Result<CommitRef, Error> {
    run_turn_with_tools(store, gateway, embedder, reranker, None, v, clock)
}

fn parse_external_search_command(text: &str) -> Option<&str> {
    let t = text.trim();
    let rest = t.strip_prefix("/搜索")?;
    let arg = rest.trim();
    if arg.is_empty() || matches!(arg, "开" | "关" | "状态") {
        return None;
    }
    Some(arg)
}

fn format_search_command_reply(out: &ToolOutput) -> String {
    match out.status {
        ToolOutcomeStatus::Ok => out.content.clone(),
        ToolOutcomeStatus::Disabled | ToolOutcomeStatus::NotFound => {
            "外部搜索服务未启用或未配置搜索密钥，无法执行搜索。".into()
        }
        ToolOutcomeStatus::DeniedFeature => "当前会话的搜索功能已关闭。".into(),
        ToolOutcomeStatus::DeniedSensitive => {
            "搜索词包含敏感信息或个人标识符，已拦截，未执行搜索。".into()
        }
        ToolOutcomeStatus::DeniedMemoryLeak => {
            "搜索词包含私域记忆内容，已拦截，未执行搜索。".into()
        }
        ToolOutcomeStatus::InvalidArgs => "搜索词无效：请提供 1–128 字符的非空搜索词。".into(),
        ToolOutcomeStatus::RateLimited => "搜索调用过于频繁或已达配额上限，请稍后再试。".into(),
        ToolOutcomeStatus::Timeout | ToolOutcomeStatus::Deadline => {
            "搜索请求超时，未能取得结果。".into()
        }
        ToolOutcomeStatus::AuthError => "搜索服务鉴权失败，请检查搜索密钥配置。".into(),
        ToolOutcomeStatus::PaymentRequired => "搜索服务余额不足，未能执行搜索。".into(),
        ToolOutcomeStatus::Forbidden => "搜索服务拒绝了本次请求。".into(),
        ToolOutcomeStatus::Empty => "未找到相关的公开搜索结果。".into(),
        ToolOutcomeStatus::FilteredEmpty => {
            "搜索返回的结果均未通过安全链接清洗，暂无可用来源。".into()
        }
        _ => "搜索服务暂不可用，未能取得结果。".into(),
    }
}

pub fn run_turn_with_tools(
    store: &impl DecisionStore,
    gateway: &dyn RoleGateway,
    embedder: Option<&dyn Embedder>,
    reranker: Option<&dyn Reranker>,
    tools: Option<&ToolRegistry>,
    v: &TurnView,
    clock: impl Fn() -> Result<i64, Error>,
) -> Result<CommitRef, Error> {
    run_turn_with_runtime(
        store, gateway, embedder, reranker, tools, None, None, v, clock,
    )
}

struct StoreFeatureGateChecker<'a, S: DecisionStore + ?Sized>(&'a S);

impl<S: DecisionStore + ?Sized> FeatureGateChecker for StoreFeatureGateChecker<'_, S> {
    fn is_feature_enabled(&self, scope: &str, feature: &str) -> bool {
        self.0.is_feature_enabled(scope, feature).unwrap_or(false)
    }
}

#[allow(clippy::too_many_arguments)]
pub fn run_turn_with_runtime(
    store: &impl DecisionStore,
    gateway: &dyn RoleGateway,
    embedder: Option<&dyn Embedder>,
    reranker: Option<&dyn Reranker>,
    tools: Option<&ToolRegistry>,
    vision: Option<&dyn VisionGateway>,
    media_fetcher: Option<&dyn MediaFetcher>,
    v: &TurnView,
    clock: impl Fn() -> Result<i64, Error>,
) -> Result<CommitRef, Error> {
    if let Some(reference) = store.finished(v)? {
        return Ok(reference);
    }
    let resolved_owned;
    let v: &TurnView = if !v.pending_media.is_empty() {
        let now_ms = clock()?;
        let turn_deadline_ms = now_ms
            .saturating_add(i64::try_from(gateway.limits().turn_timeout_ms).unwrap_or(90_000));
        resolved_owned =
            resolve_turn_media(store, vision, media_fetcher, v, turn_deadline_ms, &clock)?;
        if store.finished(&resolved_owned)?.is_some() {
            return Err(Error::Conflict);
        }
        &resolved_owned
    } else {
        v
    };
    let default_registry;
    let registry: &ToolRegistry = match tools {
        Some(reg) => reg,
        None => {
            default_registry = ToolRegistry::with_builtin();
            &default_registry
        }
    };
    let mut last_diag: Option<String> = None;
    let mut aux_filter_role: Option<Role> = None;
    let mut aux_fact_suspects: Vec<(SourceRef, String, bool)> = Vec::new();
    let checked = (|| -> Result<CheckedDecision, Error> {
        if let Some(cmd) = v.presented.first().and_then(|s| silian_memory::command(s)) {
            match cmd {
                silian_memory::Command::Summary(_) => {
                    let Some(plan) = &v.summary_plan else {
                        return Ok(CheckedDecision::silent_with(
                            "stage=summarize | reason=no_summary_plan",
                        ));
                    };
                    if v.kind == "private"
                        && (!gateway.policy(Role::Summarize).allow_private
                            || !gateway.policy(Role::Review).allow_private)
                    {
                        return Ok(CheckedDecision::silent_with(
                            "stage=summarize | reason=private_egress_denied",
                        ));
                    }
                    let sum_now = clock()?;
                    let current_local_time = (sum_now >= silian_world::MIN_CALENDAR_TS_MS)
                        .then(|| silian_world::format_local_time_label(sum_now, v.tz_offset_ms));
                    let sources: Vec<SummarizeSource> = plan
                        .texts
                        .iter()
                        .enumerate()
                        .map(|(idx, text)| SummarizeSource {
                            id: format!("e{}", idx + 1),
                            text: text.clone(),
                            time: plan.source_times_ms.get(idx).copied().and_then(|ts| {
                                silian_world::format_local_datetime_hm(ts, v.tz_offset_ms)
                            }),
                        })
                        .collect();
                    let coverage = match (plan.first_seq, plan.last_seq) {
                        (Some(a), Some(b)) => format!("seq[{a}..{b}]"),
                        _ => format!("leaves[{}]", plan.leaves.len()),
                    };
                    let sum_input = SummarizeInput {
                        audience_kind: v.kind.clone(),
                        room: plan.room.clone(),
                        coverage,
                        current_local_time,
                        sources,
                    };
                    let sum_res = call_role(
                        store,
                        gateway,
                        v,
                        Role::Summarize,
                        None,
                        &clock,
                        &mut last_diag,
                        |cx, _| {
                            let res = gateway.summarize(cx, &sum_input)?;
                            let _ = validate_summarize(&sum_input, &res.value)?;
                            Ok(res)
                        },
                        |_| ("completed", None),
                    )?;
                    let sum_ref_now = plan
                        .source_times_ms
                        .iter()
                        .copied()
                        .max()
                        .filter(|&ts| ts >= silian_world::MIN_CALENDAR_TS_MS)
                        .unwrap_or(sum_now);
                    let sum_anchor = anchor_unanchored_relative_time(
                        &sum_res.value.text,
                        sum_ref_now,
                        v.tz_offset_ms,
                    );
                    let mut sum_rewrites = sum_anchor.rewrites;
                    let mut sum_tokens = sum_anchor.matched_tokens;
                    let summary_text = sum_anchor.text;
                    let mut summary_atoms = sum_res.value.key_facts;
                    for atom in &mut summary_atoms {
                        let rep = anchor_unanchored_relative_time(
                            &atom.text,
                            sum_ref_now,
                            v.tz_offset_ms,
                        );
                        if rep.rewrites > 0 {
                            sum_rewrites = sum_rewrites.saturating_add(rep.rewrites);
                            sum_tokens.extend(rep.matched_tokens);
                            atom.text = rep.text;
                        }
                    }
                    if sum_rewrites > 0 {
                        tracing::warn!(
                            role = "summarize",
                            turn_id = %v.turn,
                            conv = %v.audience,
                            rewrites = sum_rewrites,
                            tokens = ?sum_tokens,
                            "anchored unanchored relative time tokens in summarize output"
                        );
                    }
                    let summary_topics = sum_res.value.topics;
                    // Unified review gate for externally sent summaries (P7-04)!
                    let draft_id = format!("summary:{}:{}:1", v.turn, v.attempt);
                    let review_input = ReviewInput {
                        draft_id: draft_id.clone(),
                        draft: summary_text.clone(),
                        audience_kind: v.kind.clone(),
                        approved_intent: "publish_summary".into(),
                        presented: Vec::new(),
                        presented_messages: Vec::new(),
                        group_thread_context: Vec::new(),
                        permitted_claims: plan.texts.clone(),
                        protected_context: Vec::new(),
                        channel_purpose: "summary".into(),
                        speakers: v.speakers.clone(),
                        adversarial_flags: v.adversarial_flags.clone(),
                        negative_canon: v
                            .persona
                            .as_ref()
                            .map(|p| p.negative_canon.clone())
                            .unwrap_or_default(),
                        expression_rules: v
                            .persona
                            .as_ref()
                            .map(|p| p.expression_rules.clone())
                            .unwrap_or_default(),
                        persona_boundaries: v
                            .persona
                            .as_ref()
                            .map(|p| p.boundary_guidance.clone())
                            .unwrap_or_default(),
                        effective_tone: v
                            .persona
                            .as_ref()
                            .and_then(|p| p.effective_tone)
                            .map(|t| t.as_str().to_owned())
                            .unwrap_or_else(|| v.tone.clone()),
                        priority_boundary_directive: v
                            .persona
                            .as_ref()
                            .and_then(|p| p.priority_boundary_directive.clone()),
                    };
                    let rev_res = call_role(
                        store,
                        gateway,
                        v,
                        Role::Review,
                        Some(&draft_id),
                        &clock,
                        &mut last_diag,
                        |cx, _| {
                            let res = gateway.review(cx, &review_input)?;
                            validate_review(&res.value)?;
                            Ok(res)
                        },
                        |d| {
                            (
                                if d.allow {
                                    "review_allow"
                                } else {
                                    "review_block"
                                },
                                d.reason.clone(),
                            )
                        },
                    )?;
                    if !rev_res.value.allow {
                        return Ok(CheckedDecision::silent_with(
                            format_review_block_silent_reason(
                                "summary_review",
                                &v.kind,
                                rev_res.value.reason.as_deref(),
                            ),
                        ));
                    }
                    return Ok(CheckedDecision {
                        intent: Intent::Answer {},
                        reply: Some(summary_text.clone()),
                        summary: Some((plan.clone(), summary_text)),
                        summary_atoms,
                        summary_topics,
                        relations: Vec::new(),
                        recalled_sources: Vec::new(),
                        memorize: Vec::new(),
                        silent_reason: None,
                        used_private_context: false,
                        is_command_reply: false,
                        chat_hold: ChatHold::Normal,
                        provider_filtered: false,
                        quarantine_prior_history: false,
                    });
                }
                silian_memory::Command::Search(_) => {
                    if let Some(plan) = &v.search_plan {
                        let now = clock()?;
                        let reply = execute_search(plan, embedder, now);
                        return Ok(CheckedDecision {
                            intent: Intent::Answer {},
                            reply: Some(reply),
                            summary: None,
                            summary_atoms: Vec::new(),
                            summary_topics: Vec::new(),
                            relations: Vec::new(),
                            recalled_sources: Vec::new(),
                            memorize: Vec::new(),
                            silent_reason: None,
                            used_private_context: false,
                            is_command_reply: true,
                            chat_hold: ChatHold::Normal,
                            provider_filtered: false,
                            quarantine_prior_history: false,
                        });
                    }
                    return Ok(CheckedDecision::silent_with(
                        "stage=search | reason=no_search_plan",
                    ));
                }
                silian_memory::Command::Correct(target_id, new_body) => {
                    // Run Role::Reflect (allow_memorize=false) on corrected text so corrected sources
                    // update typed relations through the single-writer reflection contract.
                    let mut adopted_relations = Vec::new();
                    if v.relation_persons.len() >= 2
                        && (v.kind != "private" || gateway.policy(Role::Reflect).allow_private)
                    {
                        let speaker_id = v
                            .speakers
                            .first()
                            .map_or_else(|| "local:user".into(), |s| s.speaker_id.clone());
                        let speaker_label = v
                            .presented_evidence
                            .first()
                            .map_or_else(|| "user".into(), |e| e.speaker.clone());
                        let mut ev_id_to_msg = BTreeMap::new();
                        ev_id_to_msg.insert("m1".into(), target_id.to_owned());
                        let corr_now = clock()?;
                        let corr_time = (corr_now >= silian_world::MIN_CALENDAR_TS_MS).then(|| {
                            silian_world::format_local_time_label(corr_now, v.tz_offset_ms)
                        });
                        let ev_time = v
                            .presented_evidence
                            .first()
                            .map(|e| e.occurred_at)
                            .and_then(|ts| {
                                silian_world::format_local_datetime_hm(ts, v.tz_offset_ms)
                            });
                        let reflect_input = ReflectInput {
                            audience_kind: v.kind.clone(),
                            current_local_time: corr_time,
                            evidence: vec![ReflectEvidenceItem {
                                id: "m1".into(),
                                speaker_id,
                                speaker_label,
                                targets: Vec::new(),
                                reply_context: None,
                                time: ev_time,
                                text: new_body.to_owned(),
                            }],
                            assistant_reply: None,
                            recent_context: v.relation_recent_context.clone(),
                            persons: v.relation_persons.clone(),
                            speakers: v.speakers.clone(),
                            current_relations: v.existing_relations.clone(),
                            allow_memorize: false,
                        };
                        let mut ref_diag = None;
                        if let Ok(ref_res) = call_role(
                            store,
                            gateway,
                            v,
                            Role::Reflect,
                            None,
                            &clock,
                            &mut ref_diag,
                            |cx, _| {
                                let res = gateway.reflect(cx, &reflect_input)?;
                                validate_reflect_output(&reflect_input, &res.value)?;
                                Ok(res)
                            },
                            |d| {
                                (
                                    if d.relations.is_empty() {
                                        "reflect_empty"
                                    } else {
                                        "reflect_relations"
                                    },
                                    None,
                                )
                            },
                        ) && let Ok(valid) =
                            validate_reflect(&reflect_input, &ref_res.value, &ev_id_to_msg)
                        {
                            adopted_relations = valid.relations;
                        }
                    }
                    return Ok(CheckedDecision {
                        intent: Intent::Silent {},
                        reply: None,
                        summary: None,
                        summary_atoms: Vec::new(),
                        summary_topics: Vec::new(),
                        relations: adopted_relations,
                        recalled_sources: Vec::new(),
                        memorize: Vec::new(),
                        silent_reason: None,
                        used_private_context: false,
                        is_command_reply: false,
                        chat_hold: ChatHold::Release,
                        provider_filtered: false,
                        quarantine_prior_history: false,
                    });
                }
                _ => return Ok(CheckedDecision::silent()),
            }
        }
        // Out-of-transaction `/搜索 <query>` command execution sharing the exact ToolRegistry,
        // PrivacyGate, quota, and `tool_audits` pipeline (zero LLM token cost, non-segmented URL reply).
        if let Some(query) = v
            .presented
            .first()
            .and_then(|s| parse_external_search_command(s))
        {
            if !v.search_enabled {
                return Ok(CheckedDecision::command_reply(
                    "当前会话的搜索功能已关闭。".into(),
                ));
            }
            let tool_cfg = store.load_tool_config().unwrap_or_default();
            let started_ms = clock()?;
            let deadline_ms = started_ms.saturating_add(
                i64::try_from(tool_cfg.web_search.total_timeout_ms).unwrap_or(20_000),
            );
            let person_id = if !v.primary_person.is_empty() {
                v.primary_person.as_str()
            } else if let Some(bp) = &v.bound_person {
                bp.as_str()
            } else {
                "unknown"
            };
            let actor = if !v.primary_actor.is_empty() {
                v.primary_actor.as_str()
            } else {
                person_id
            };
            let feat_checker = StoreFeatureGateChecker(store);
            let tool_ctx = ToolContext {
                turn_id: &v.turn,
                attempt: v.attempt,
                conversation: &v.audience,
                audience_kind: &v.kind,
                person_id,
                actor,
                via: "command",
                now_ms: started_ms,
                deadline_ms,
                turn_step: 0,
                private_memories: &v.private_memory_guard_texts,
                presented_texts: &[],
                search_feature_enabled: v.search_enabled,
                feature_checker: Some(&feat_checker),
                calendar: store,
                tool_config: &tool_cfg,
            };
            let call = ToolCallProposal {
                id: Some(format!("cmd_{}_search", v.attempt)),
                name: "web_search".into(),
                arguments: json!({ "query": query }),
            };
            let out = registry.execute(&tool_ctx, &call);
            let finished_ms = clock()?;
            let audit = ToolAuditRecord {
                audit_id: format!("ta:{}:{}:cmd:0", v.turn, v.attempt),
                turn: v.turn.clone(),
                attempt: v.attempt,
                conversation: v.audience.clone(),
                audience_kind: v.kind.clone(),
                person_id: person_id.to_owned(),
                tool_name: "web_search".into(),
                side_effect: registry.side_effect_of("web_search"),
                via: "command".into(),
                status: out.status,
                elapsed_ms: finished_ms.saturating_sub(started_ms),
                meta: out.audit.clone(),
                created_at: finished_ms,
            };
            if let Err(err) = store.record_tool_audit(&audit) {
                tracing::warn!(turn_id = %v.turn, error = ?err, "failed to record command tool audit");
            }
            if store.finished(v)?.is_some() {
                return Err(Error::Conflict);
            }
            return Ok(CheckedDecision::command_reply(format_search_command_reply(
                &out,
            )));
        }
        // Hard invariant: ALL slash-prefixed messages (`/…`) bypass conversational LLM
        // (Deliberate / Express / Review). Built-in commands are committed in `decision.rs`;
        // any unrecognized or disabled slash command terminates silently with zero LLM calls.
        if v.presented
            .first()
            .is_some_and(|s| s.trim().starts_with('/'))
        {
            return Ok(CheckedDecision::silent_with(
                "stage=command_bypass | reason=unmatched_slash_command",
            ));
        }

        // Privacy gate: private conversation requires allow_private on Deliberate, Express, and Review.
        if v.kind == "private"
            && (!gateway.policy(Role::Deliberate).allow_private
                || !gateway.policy(Role::Express).allow_private
                || !gateway.policy(Role::Review).allow_private)
        {
            last_diag = Some("stage=privacy_gate | reason=private_egress_denied".into());
            return Err(Error::Unauthorized);
        }

        // 1. Dual-path hybrid prefilter + optional Rerank + MMR directly feeds Top-K (max 12)
        // authorized facts into `DeliberateInput.facts` (replaces legacy `Role::Recall`).
        let mut effective_candidates: Vec<CandidateFact> = if let Some(prefilter) =
            &v.recall_prefilter
            && (prefilter.candidates.len() > prefilter.top_k
                || !prefilter.vector_pool.is_empty()
                || !prefilter.graph_hints.is_empty()
                || reranker.is_some())
        {
            let pre_now = clock()?;
            let mut out =
                prefilter_recall_candidates(store, v, prefilter, embedder, reranker, pre_now, &v.turn);
            // Append non-memory contextual facts (e.g. quote facts, life progress facts) and
            // speaker ShareableProfile facts without duplicates so they are never crowded out.
            for cf in &v.candidate_facts {
                if (cf.source.is_none() || cf.scope == "shareable_profile")
                    && !out.iter().any(|e| e.text == cf.text)
                {
                    out.push(cf.clone());
                }
            }
            out
        } else {
            let mut out = v.candidate_facts.clone();
            if let Some(prefilter) = &v.recall_prefilter {
                let mut prefix = Vec::with_capacity(prefilter.commitments.len());
                for comm in &prefilter.commitments {
                    prefix.push(CandidateFact {
                        source: None,
                        text: comm.clone(),
                        scope: "commitment".into(),
                        known_at: clock()?,
                        room_label: None,
                    });
                }
                if !prefix.is_empty() {
                    prefix.extend(out);
                    out = prefix;
                }
            }
            out
        };

        // Prioritize commitments, shareable_profile, and top prefiltered candidates into a
        // focused initial Top-12 slice for Deliberate (deep recall uses built-in read-only tools).
        const MAX_INITIAL_DELIBERATE_FACTS: usize = 12;
        if effective_candidates.len() > MAX_INITIAL_DELIBERATE_FACTS {
            let mut prioritized: Vec<CandidateFact> =
                Vec::with_capacity(MAX_INITIAL_DELIBERATE_FACTS);
            for cf in &effective_candidates {
                if (cf.scope == "commitment" || cf.scope == "shareable_profile")
                    && !prioritized.iter().any(|e| e.text == cf.text)
                    && prioritized.len() < MAX_INITIAL_DELIBERATE_FACTS
                {
                    prioritized.push(cf.clone());
                }
            }
            for cf in &effective_candidates {
                if prioritized.len() >= MAX_INITIAL_DELIBERATE_FACTS {
                    break;
                }
                if !prioritized.iter().any(|e| e.text == cf.text) {
                    prioritized.push(cf.clone());
                }
            }
            effective_candidates = prioritized;
        }

        let turn_started_ms = clock()?;
        let turn_deadline_ms = turn_started_ms.saturating_add(
            i64::try_from(gateway.limits().turn_timeout_ms).unwrap_or(90_000),
        );
        let mut offered_facts: Vec<DeliberateFact> = Vec::new();
        let mut fact_sources: BTreeMap<String, SourceRef> = BTreeMap::new();
        let mut next_mem_fact_idx = 1usize;
        if !effective_candidates.is_empty() {
            for cf in &effective_candidates {
                let fid = format!("e{next_mem_fact_idx}");
                next_mem_fact_idx += 1;
                let fact_time = cf.source.as_ref().and_then(|_| {
                    silian_world::format_memory_time_tag(
                        cf.known_at,
                        turn_started_ms,
                        v.tz_offset_ms,
                    )
                });
                if let Some(src) = &cf.source {
                    fact_sources.insert(fid.clone(), src.clone());
                    let is_private = cf.scope == "private"
                        || cf.scope == "original_private"
                        || v.kind == "private";
                    aux_fact_suspects.push((src.clone(), cf.text.clone(), is_private));
                }
                offered_facts.push(DeliberateFact {
                    id: fid,
                    text: cf.text.clone(),
                    time: fact_time,
                    room_label: cf.room_label.clone(),
                });
            }
        } else {
            for text in &v.public_facts {
                let fid = format!("e{next_mem_fact_idx}");
                next_mem_fact_idx += 1;
                offered_facts.push(DeliberateFact {
                    id: fid,
                    text: text.clone(),
                    time: None,
                    room_label: None,
                });
            }
        }

        // 2. Deliberate role (bounded finite-space planner + read-only memory tools + ToolRegistry).
        // Dual allow_private interlock (D1): group private_context is injected ONLY when BOTH
        // Role::Deliberate and Role::Review permit private data so Review always guards it.
        let allow_private_delib = gateway.policy(Role::Deliberate).allow_private
            && gateway.policy(Role::Review).allow_private;
        let private_for_deliberate = if allow_private_delib {
            v.private_context.clone()
        } else {
            Vec::new()
        };
        let mut used_private_context = !private_for_deliberate.is_empty();
        let tool_cfg = store.load_tool_config().unwrap_or_default();
        let person_id = if !v.primary_person.is_empty() {
            v.primary_person.as_str()
        } else if let Some(bp) = &v.bound_person {
            bp.as_str()
        } else {
            "unknown"
        };
        let primary_actor = if !v.primary_actor.is_empty() {
            v.primary_actor.as_str()
        } else {
            person_id
        };
        let feat_checker = StoreFeatureGateChecker(store);
        let initial_tool_ctx = ToolContext {
            turn_id: &v.turn,
            attempt: v.attempt,
            conversation: &v.audience,
            audience_kind: &v.kind,
            person_id,
            actor: primary_actor,
            via: "tool",
            now_ms: clock()?,
            deadline_ms: turn_deadline_ms,
            turn_step: 0,
            private_memories: &v.private_memory_guard_texts,
            presented_texts: &v.presented,
            search_feature_enabled: v.search_enabled,
            feature_checker: Some(&feat_checker),
            calendar: store,
            tool_config: &tool_cfg,
        };
        let mut available_tools = registry.specs_for_turn(&initial_tool_ctx);
        let max_memory_steps = v.agentic_recall_max_steps.min(4);
        if max_memory_steps > 0 {
            for spec in memory_tool_specs() {
                if !available_tools.iter().any(|t| t.name == spec.name) {
                    available_tools.push(spec);
                }
            }
        }
        let working_memory_texts: Vec<String> = v
            .working_memory
            .iter()
            .filter_map(|w| {
                let trimmed = w.text.trim();
                (!trimmed.is_empty()).then(|| trimmed.to_owned())
            })
            .collect();
        for wm in &v.working_memory {
            if let Some(src) = &wm.source
                && !aux_fact_suspects.iter().any(|(s, _, _)| s.key == src.key)
            {
                aux_fact_suspects.push((src.clone(), wm.text.clone(), wm.is_private));
            }
        }
        let mut delib_input = DeliberateInput {
            presented: v.presented.clone(),
            presented_messages: v.presented_messages.clone(),
            audience_kind: v.kind.clone(),
            current_group_name: v.current_group_name.clone(),
            shared_groups: v.shared_groups.clone(),
            private_context: private_for_deliberate.clone(),
            facts: offered_facts.clone(),
            availability: None,
            now: clock()?,
            trigger_kind: (v.trigger_kind == "natural_join").then(|| v.trigger_kind.clone()),
            group_thread_context: v.group_thread_context.clone(),
            persona: v.persona.clone(),
            speakers: v.speakers.clone(),
            adversarial_flags: v.adversarial_flags.clone(),
            cross_chat_context: v.cross_chat_context.clone(),
            working_memory: working_memory_texts.clone(),
            available_tools,
            tool_results: Vec::new(),
            closing_candidate: v.closing_candidate,
            history: v.history_rounds.clone(),
            active_tool_exchange: Vec::new(),
        };
        let mut tool_step = 0usize;
        let mut memory_tool_steps = 0usize;
        let mut next_web_fact_idx = 1usize;
        let mut next_tool_status_idx = 1usize;
        let max_tool_steps = tool_cfg.max_tool_steps_per_turn.clamp(1, 6);
        let max_calls_per_step = tool_cfg.max_tool_calls_per_step.clamp(1, 8);
        let mut isolate_history = false;
        let mut isolate_aux = false;
        let mut tool_filter_recovered = false;
        let base_offered_fact_count = offered_facts.len();
        let (intent, selected_fact_ids, raw_target_speaker_id, stance_hint, decided_chat_hold) =
            loop {
            let loop_now = clock()?;
            if loop_now >= turn_deadline_ms {
                last_diag = Some("stage=deliberate | reason=turn_deadline_exceeded".into());
                return Err(Error::Unavailable);
            }
            if tool_step >= max_tool_steps {
                delib_input.available_tools.clear();
            } else if memory_tool_steps >= max_memory_steps {
                delib_input
                    .available_tools
                    .retain(|t| !is_memory_tool_name(&t.name));
            }
            delib_input.now = loop_now;
            let res = match call_role_detailed(
                store,
                gateway,
                v,
                Role::Deliberate,
                None,
                &clock,
                &mut last_diag,
                |cx, _| {
                    let out = gateway.deliberate(cx, &delib_input)?;
                    if let Proposal::Decide {
                        fact_ids,
                        target_speaker_id,
                        ..
                    } = &out.value
                    {
                        if fact_ids
                            .iter()
                            .any(|fid| !offered_facts.iter().any(|f| f.id == *fid))
                        {
                            return Err(ModelError::InvalidOutput);
                        }
                        if let Some(tid) = target_speaker_id
                            .as_deref()
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            && tid != "group"
                            && !v.speakers.iter().any(|s| s.speaker_id == tid)
                        {
                            return Err(ModelError::InvalidOutput);
                        }
                    }
                    Ok(out)
                },
                |p| match p {
                    Proposal::CheckAvailability { .. } => ("deliberate_check_availability", None),
                    Proposal::ToolCalls { .. } => ("deliberate_tool_calls", None),
                    Proposal::Decide { .. } => ("deliberate_decide", None),
                },
            ) {
                Ok(r) => r,
                Err(RoleCallErr::Model(ModelError::ContentFiltered { .. })) => {
                    if store.finished(v)?.is_some() {
                        return Err(Error::Conflict);
                    }
                    if tool_step > 0 && !tool_filter_recovered && clock()? < turn_deadline_ms {
                        // Step 0 already succeeded with the user's message and history; isolate
                        // the tool output that triggered the provider content filter.
                        tracing::warn!(
                            turn_id = %v.turn,
                            conv = %v.audience,
                            tool_step,
                            "deliberate hit provider content filter after tool step; isolating tool results and retrying"
                        );
                        delib_input.active_tool_exchange.clear();
                        delib_input.tool_results.clear();
                        delib_input.available_tools.clear();
                        offered_facts.truncate(base_offered_fact_count);
                        delib_input.facts.truncate(base_offered_fact_count);
                        let fid = format!("t{next_tool_status_idx}");
                        next_tool_status_idx += 1;
                        let safe_fact = DeliberateFact {
                            id: fid,
                            text: "[tool_filtered] 工具返回内容触发模型安全过滤，无法直接引用，请基于已知信息简短回复或如实说明暂无法查看。".into(),
                            time: None,
                            room_label: None,
                        };
                        offered_facts.push(safe_fact.clone());
                        delib_input.facts.push(safe_fact);
                        tool_filter_recovered = true;
                        if memory_tool_steps > 0 {
                            aux_filter_role.get_or_insert(Role::Deliberate);
                        }
                        continue;
                    }
                    let has_bucket1 = !delib_input.history.is_empty()
                        || !delib_input.group_thread_context.is_empty();
                    let has_bucket2 = !delib_input.facts.is_empty()
                        || !delib_input.cross_chat_context.is_empty()
                        || !delib_input.working_memory.is_empty()
                        || !delib_input.private_context.is_empty();
                    if tool_step == 0 && has_bucket1 && clock()? < turn_deadline_ms {
                        tracing::warn!(
                            turn_id = %v.turn,
                            conv = %v.audience,
                            dropped_rounds = delib_input.history.len(),
                            "deliberate hit provider content filter; retrying without recent room history/thread context"
                        );
                        delib_input.history.clear();
                        delib_input.group_thread_context.clear();
                        isolate_history = true;
                        continue;
                    }
                    if tool_step == 0 && has_bucket2 && clock()? < turn_deadline_ms {
                        tracing::warn!(
                            turn_id = %v.turn,
                            conv = %v.audience,
                            dropped_facts = delib_input.facts.len(),
                            "deliberate hit provider content filter; retrying without recalled/cross-chat/private background context"
                        );
                        delib_input.facts.clear();
                        delib_input.cross_chat_context.clear();
                        delib_input.working_memory.clear();
                        delib_input.private_context.clear();
                        offered_facts.clear();
                        isolate_aux = true;
                        aux_filter_role.get_or_insert(Role::Deliberate);
                        used_private_context = false;
                        continue;
                    }
                    let reason = last_diag
                        .take()
                        .unwrap_or_else(|| "stage=deliberate | reason=content_filtered".into());
                    return Ok(CheckedDecision::provider_filtered_with(reason));
                }
                Err(err) => return Err(err.into_store_error()),
            };
            let pending_calls: Vec<ToolCallProposal> = match res.value {
                Proposal::Decide {
                    intent,
                    fact_ids,
                    target_speaker_id,
                    stance_hint,
                    chat_hold,
                } => break (intent, fact_ids, target_speaker_id, stance_hint, chat_hold),
                Proposal::CheckAvailability { window } => {
                    if delib_input.availability.is_some() || !window.valid(clock()?) {
                        last_diag = Some("stage=deliberate | reason=invalid_proposal".into());
                        return Err(Error::Invalid);
                    }
                    vec![ToolCallProposal {
                        id: Some(format!("call_{}_avail", v.attempt)),
                        name: "check_availability".into(),
                        arguments: json!({
                            "resource": window.resource,
                            "start": window.start,
                            "end": window.end,
                        }),
                    }]
                }
                Proposal::ToolCalls { calls } => calls,
            };

            if tool_step >= max_tool_steps
                || pending_calls.is_empty()
                || pending_calls.len() > max_calls_per_step
            {
                last_diag = Some("stage=deliberate | reason=invalid_tool_calls".into());
                return Err(Error::Invalid);
            }

            let mut step_declared: Vec<ToolCall> = Vec::with_capacity(pending_calls.len());
            let mut step_obs: Vec<ToolObservation> = Vec::with_capacity(pending_calls.len());
            let mut step_views: Vec<ToolResultView> = Vec::with_capacity(pending_calls.len());

            for (idx, call) in pending_calls.into_iter().enumerate() {
                let tc_id = call
                    .id
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
                    .unwrap_or_else(|| format!("call_{}_s{}_{}", v.attempt, tool_step, idx));
                let started_ms = clock()?;
                let (out, added_fact_ids, side_effect) = if is_memory_tool_name(&call.name) {
                    let mut added_ids = Vec::new();
                    let args_str =
                        serde_json::to_string(&call.arguments).unwrap_or_else(|_| "{}".into());
                    let base_audit = ToolAuditMeta {
                        provider: Some("local_memory".into()),
                        input_len: args_str.chars().count(),
                        input_sha256: silian_memory::sha256_hex(args_str.as_bytes()),
                        ..ToolAuditMeta::default()
                    };
                    let tool_out = if max_memory_steps == 0 || memory_tool_steps >= max_memory_steps
                    {
                        ToolOutput {
                            status: ToolOutcomeStatus::RateLimited,
                            content: json!({"error": "memory_tool_step_limit_reached"}).to_string(),
                            disclosable_facts: Vec::new(),
                            availability_update: None,
                            audit: ToolAuditMeta {
                                reason: Some("memory_tool_step_limit_reached".into()),
                                ..base_audit
                            },
                        }
                    } else {
                        match parse_memory_tool_call(&call) {
                            Err(reason) => ToolOutput {
                                status: ToolOutcomeStatus::InvalidArgs,
                                content: json!({"error": reason}).to_string(),
                                disclosable_facts: Vec::new(),
                                availability_update: None,
                                audit: ToolAuditMeta {
                                    reason: Some(reason.into()),
                                    ..base_audit
                                },
                            },
                            Ok(sub) => {
                                let offered_ids: Vec<&str> =
                                    offered_facts.iter().map(|f| f.id.as_str()).collect();
                                if validate_recall_subquery_against_ids(&offered_ids, &sub).is_err()
                                {
                                    ToolOutput {
                                        status: ToolOutcomeStatus::InvalidArgs,
                                        content: json!({"error": "invalid_memory_subquery"})
                                            .to_string(),
                                        disclosable_facts: Vec::new(),
                                        availability_update: None,
                                        audit: ToolAuditMeta {
                                            reason: Some("invalid_memory_subquery".into()),
                                            ..base_audit
                                        },
                                    }
                                } else {
                                    memory_tool_steps += 1;
                                    match store.execute_recall_subquery(
                                        v,
                                        &sub,
                                        &effective_candidates,
                                        started_ms,
                                    ) {
                                        Ok(extra) => {
                                            let mut added_items = Vec::new();
                                            for item in extra.into_iter().take(8) {
                                                let dup = effective_candidates.iter().any(
                                                    |existing| match (&existing.source, &item.source)
                                                    {
                                                        (Some(a), Some(b)) => a.key == b.key,
                                                        _ => existing.text == item.text,
                                                    },
                                                );
                                                if dup {
                                                    continue;
                                                }
                                                let fid = format!("e{next_mem_fact_idx}");
                                                next_mem_fact_idx += 1;
                                                let fact_time = item.source.as_ref().and_then(|_| {
                                                    silian_world::format_memory_time_tag(
                                                        item.known_at,
                                                        started_ms,
                                                        v.tz_offset_ms,
                                                    )
                                                });
                                                if let Some(src) = &item.source {
                                                    fact_sources.insert(fid.clone(), src.clone());
                                                    let is_private = item.scope == "private"
                                                        || item.scope == "original_private"
                                                        || v.kind == "private";
                                                    aux_fact_suspects.push((
                                                        src.clone(),
                                                        item.text.clone(),
                                                        is_private,
                                                    ));
                                                }
                                                let df = DeliberateFact {
                                                    id: fid.clone(),
                                                    text: item.text.clone(),
                                                    time: fact_time,
                                                    room_label: item.room_label.clone(),
                                                };
                                                effective_candidates.push(item);
                                                offered_facts.push(df.clone());
                                                delib_input.facts.push(df.clone());
                                                added_ids.push(fid);
                                                let mut item_json = json!({
                                                    "id": df.id,
                                                    "text": df.text,
                                                });
                                                if let Some(t) = &df.time
                                                    && let Some(obj) = item_json.as_object_mut()
                                                {
                                                    obj.insert("time".into(), json!(t));
                                                }
                                                if let Some(rl) = &df.room_label
                                                    && let Some(obj) = item_json.as_object_mut()
                                                {
                                                    obj.insert("room_label".into(), json!(rl));
                                                }
                                                added_items.push(item_json);
                                            }
                                            let status = if added_items.is_empty() {
                                                ToolOutcomeStatus::Empty
                                            } else {
                                                ToolOutcomeStatus::Ok
                                            };
                                            ToolOutput {
                                                status,
                                                content: json!({
                                                    "status": status.as_str(),
                                                    "added_facts": added_items,
                                                })
                                                .to_string(),
                                                disclosable_facts: Vec::new(),
                                                availability_update: None,
                                                audit: ToolAuditMeta {
                                                    result_count: added_ids.len() as u32,
                                                    ..base_audit
                                                },
                                            }
                                        }
                                        Err(_) => ToolOutput {
                                            status: ToolOutcomeStatus::ExecutionError,
                                            content: json!({"error": "memory_subquery_failed"})
                                                .to_string(),
                                            disclosable_facts: Vec::new(),
                                            availability_update: None,
                                            audit: ToolAuditMeta {
                                                reason: Some("memory_subquery_failed".into()),
                                                ..base_audit
                                            },
                                        },
                                    }
                                }
                            }
                        }
                    };
                    (tool_out, added_ids, SideEffectClass::ReadOnlyLocal)
                } else {
                    let tool_ctx = ToolContext {
                        turn_id: &v.turn,
                        attempt: v.attempt,
                        conversation: &v.audience,
                        audience_kind: &v.kind,
                        person_id,
                        actor: primary_actor,
                        via: "tool",
                        now_ms: started_ms,
                        deadline_ms: turn_deadline_ms,
                        turn_step: tool_step,
                        private_memories: &v.private_memory_guard_texts,
                        presented_texts: &v.presented,
                        search_feature_enabled: v.search_enabled,
                        feature_checker: Some(&feat_checker),
                        calendar: store,
                        tool_config: &tool_cfg,
                    };
                    let out = registry.execute(&tool_ctx, &call);
                    if let Some((win, free)) = out.availability_update.clone() {
                        delib_input.availability = Some((win, free));
                    }
                    let mut added_ids = Vec::new();
                    for fact in &out.disclosable_facts {
                        let (fid, text) = if fact.label.as_deref() == Some("W") || fact.url.is_some()
                        {
                            let n = next_web_fact_idx;
                            next_web_fact_idx += 1;
                            let fid = format!("w{n}");
                            let text = fact.text.replace("[W#]", &format!("[W{n}]"));
                            (fid, text)
                        } else {
                            let n = next_tool_status_idx;
                            next_tool_status_idx += 1;
                            (format!("t{n}"), fact.text.clone())
                        };
                        let df = DeliberateFact {
                            id: fid.clone(),
                            text,
                            time: None,
                            room_label: None,
                        };
                        offered_facts.push(df.clone());
                        delib_input.facts.push(df);
                        added_ids.push(fid);
                    }
                    let se = registry.side_effect_of(&call.name);
                    (out, added_ids, se)
                };
                let finished_ms = clock()?;
                let audit = ToolAuditRecord {
                    audit_id: format!("ta:{}:{}:s{}:{}", v.turn, v.attempt, tool_step, idx),
                    turn: v.turn.clone(),
                    attempt: v.attempt,
                    conversation: v.audience.clone(),
                    audience_kind: v.kind.clone(),
                    person_id: person_id.to_owned(),
                    tool_name: call.name.clone(),
                    side_effect,
                    via: "tool".into(),
                    status: out.status,
                    elapsed_ms: finished_ms.saturating_sub(started_ms),
                    meta: out.audit.clone(),
                    created_at: finished_ms,
                };
                if let Err(err) = store.record_tool_audit(&audit) {
                    tracing::warn!(
                        turn_id = %v.turn,
                        tool = %call.name,
                        error = ?err,
                        "failed to record tool audit"
                    );
                }
                step_declared.push(ToolCall {
                    id: tc_id.clone(),
                    name: call.name.clone(),
                    arguments: serde_json::to_string(&call.arguments).unwrap_or_else(|_| "{}".into()),
                });
                step_obs.push(ToolObservation {
                    tool_call_id: tc_id.clone(),
                    name: call.name.clone(),
                    content: out.content.clone(),
                    same_domain: true,
                });
                step_views.push(ToolResultView {
                    tool_call_id: tc_id,
                    name: call.name,
                    status: out.status,
                    content: out.content,
                    fact_ids: added_fact_ids,
                });
            }

            let paired =
                pair_tool_exchange(&step_declared, &step_obs).map_err(|_| Error::Invalid)?;
            delib_input.active_tool_exchange.extend(paired);
            delib_input.tool_results.extend(step_views);

            // Re-check turn freshness & deadline after out-of-tx tool I/O.
            if store.finished(v)?.is_some() {
                return Err(Error::Conflict);
            }
            if clock()? >= turn_deadline_ms {
                last_diag = Some("stage=deliberate | reason=tool_deadline_exceeded".into());
                return Err(Error::Unavailable);
            }
            tool_step += 1;
        };

        // Strictly validate closed target_speaker_id against speakers[] or "group".
        let target_speaker_id: Option<String> = match raw_target_speaker_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            None => None,
            Some("group") => Some("group".into()),
            Some(tid) => {
                if v.speakers.iter().any(|s| s.speaker_id == tid) {
                    Some(tid.to_owned())
                } else {
                    last_diag = Some("stage=deliberate | reason=invalid_target_speaker_id".into());
                    return Err(Error::Invalid);
                }
            }
        };

        // Validate fact_ids strictly against offered_facts (no out-of-range / fabricated IDs)
        // and collect actually selected memory SourceRefs for access reinforcement.
        let fact_map: BTreeMap<&str, (&str, Option<&str>, Option<&str>)> = offered_facts
            .iter()
            .map(|f| {
                (
                    f.id.as_str(),
                    (f.text.as_str(), f.time.as_deref(), f.room_label.as_deref()),
                )
            })
            .collect();
        let mut seen_fact = HashSet::new();
        let mut disclosable_facts = Vec::new();
        let mut recalled_sources: Vec<SourceRef> = Vec::new();
        for fid in selected_fact_ids {
            let Some(&(text, time_opt, room_opt)) = fact_map.get(fid.as_str()) else {
                last_diag = Some("stage=deliberate | reason=invalid_fact_id".into());
                return Err(Error::Invalid);
            };
            if seen_fact.insert(fid.clone()) {
                let rendered = match (room_opt, time_opt) {
                    (Some(r), Some(t)) => format!("[{r}][{t}] {text}"),
                    (Some(r), None) => format!("[{r}] {text}"),
                    (None, Some(t)) => format!("[{t}] {text}"),
                    (None, None) => text.to_owned(),
                };
                disclosable_facts.push(rendered);
                if let Some(src) = fact_sources.get(&fid)
                    && !recalled_sources.iter().any(|s| s.key == src.key)
                {
                    recalled_sources.push(src.clone());
                }
            }
        }

        // If Deliberate succeeded right after dropping Bucket 1 (room history/group thread) while
        // keeping Bucket 2 (or when Bucket 2 was empty), we have strong evidence that prior room
        // history contained a provider-poisoning entry and should advance the room's checkpoint.
        let mut quarantine_prior_history = isolate_history && !isolate_aux;

        let now = clock()?;
        let act = match &intent {
            Intent::Silent {} => {
                return Ok(CheckedDecision {
                    intent: Intent::Silent {},
                    reply: None,
                    summary: None,
                    summary_atoms: Vec::new(),
                    summary_topics: Vec::new(),
                    relations: Vec::new(),
                    recalled_sources,
                    memorize: Vec::new(),
                    silent_reason: Some(format!(
                        "stage=deliberate | reason=intent_silent (trigger={})",
                        v.trigger_kind
                    )),
                    used_private_context,
                    is_command_reply: false,
                    chat_hold: ChatHold::Release,
                    provider_filtered: false,
                    quarantine_prior_history,
                });
            }
            Intent::Defer { until } if *until > now => {
                return Ok(CheckedDecision {
                    intent,
                    reply: None,
                    summary: None,
                    summary_atoms: Vec::new(),
                    summary_topics: Vec::new(),
                    relations: Vec::new(),
                    recalled_sources,
                    memorize: Vec::new(),
                    silent_reason: Some("stage=deliberate | reason=intent_defer".into()),
                    used_private_context,
                    is_command_reply: false,
                    chat_hold: ChatHold::Release,
                    provider_filtered: false,
                    quarantine_prior_history,
                });
            }
            Intent::VolunteerFirst {} => "volunteer_first",
            Intent::AskPreferredTime {} => "ask_preferred_time",
            Intent::Answer {} if matches!(delib_input.availability, Some((_, false))) => {
                "unavailable_slot"
            }
            Intent::Answer {} => "answer",
            Intent::Clarify {} => "clarify",
            Intent::Accept { window }
                if window.valid(now)
                    && delib_input.availability.as_ref() == Some(&(window.clone(), true)) =>
            {
                "accept_slot"
            }
            _ => {
                last_diag = Some("stage=deliberate | reason=invalid_intent_or_window".into());
                return Err(Error::Invalid);
            }
        };

        // 3 & 4. Express + Review with bounded single self-healing retry on non-security slips
        // (`AttributionMixup` / `UnverifiedClaim` / `InternalTagLeak`).
        // `PrivateLeak` / `AdversarialUnsafe` / `None` NEVER retry -> immediate hard silence.
        let protected_for_review = if allow_private_delib && used_private_context {
            v.private_context.clone()
        } else {
            Vec::new()
        };
        let mut permitted_claims = Vec::with_capacity(
            1 + disclosable_facts.len()
                + v.cross_chat_context.len()
                + working_memory_texts.len(),
        );
        permitted_claims.push(act.to_owned());
        if !isolate_aux {
            permitted_claims.extend(disclosable_facts.iter().cloned());
            for wm in &working_memory_texts {
                permitted_claims.push(format!("[working_memory] {wm}"));
            }
            for cc in &v.cross_chat_context {
                permitted_claims.push(format!("[cross_chat:{}] {}", cc.room_label, cc.text));
            }
        }
        let permitted_claims_for_guard = permitted_claims.clone();
        // Provide same-room recent history (already verified against `event_readers` for this
        // audience) and the persona's own live non-secret situation to `Role::Review` so it
        // never false-blocks natural replies that continue recent turns or mention live
        // world_life location/activity/identity.
        {
            if !isolate_history {
                let mut recent_msgs: Vec<(&'static str, Option<&str>, &str)> = Vec::new();
                for hr in &v.history_rounds {
                    let t_lbl = hr
                        .time_label
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty());
                    for m in &hr.messages {
                        match m {
                            WireMessage::User { content } if !content.trim().is_empty() => {
                                recent_msgs.push(("user", t_lbl, content.trim()));
                            }
                            WireMessage::Assistant {
                                content: Some(content),
                                ..
                            } if !content.trim().is_empty() => {
                                recent_msgs.push(("assistant", t_lbl, content.trim()));
                            }
                            _ => {}
                        }
                    }
                }
                // Match `load_history_rounds` (up to 24 messages) so Review sees the exact same
                // recent conversation window as Express and never false-blocks references to
                // user-stated facts from earlier in the active history window.
                let keep_from = recent_msgs.len().saturating_sub(24);
                for &(speaker_role, t_lbl, text) in
                    recent_msgs.get(keep_from..).unwrap_or_default()
                {
                    let snippet: String = text.chars().take(320).collect();
                    let tag = if speaker_role == "assistant" {
                        "[recent_assistant_said]"
                    } else {
                        "[recent_chat:user]"
                    };
                    if let Some(tp) = t_lbl {
                        permitted_claims.push(format!("{tag} [{tp}] {snippet}"));
                    } else {
                        permitted_claims.push(format!("{tag} {snippet}"));
                    }
                }
            }
            if let Some(p) = &v.persona {
                let mut sit_parts: Vec<String> = Vec::new();
                if !p.display_name.trim().is_empty() {
                    sit_parts.push(format!("name={}", p.display_name.trim()));
                }
                if !p.identity_brief.trim().is_empty() {
                    let brief: String = p.identity_brief.trim().chars().take(180).collect();
                    sit_parts.push(format!("identity={brief}"));
                }
                if let Some(t) = p.local_time_label.as_deref().filter(|s| !s.trim().is_empty()) {
                    sit_parts.push(format!("time={}", t.trim()));
                }
                if let Some(loc) = p.current_location.as_deref().filter(|s| !s.trim().is_empty()) {
                    sit_parts.push(format!("location={}", loc.trim()));
                }
                if let Some(act_lbl) = p.current_activity.as_deref().filter(|s| !s.trim().is_empty()) {
                    sit_parts.push(format!("activity={}", act_lbl.trim()));
                }
                if let Some(w) = p.weather_label.as_deref().filter(|s| !s.trim().is_empty()) {
                    sit_parts.push(format!("weather={}", w.trim()));
                }
                if let Some(r) = p.sleep_phase_label.as_deref().filter(|s| !s.trim().is_empty()) {
                    sit_parts.push(format!("rhythm={}", r.trim()));
                }
                if let Some(d) = p.delay_context.as_deref().filter(|s| !s.trim().is_empty()) {
                    sit_parts.push(format!("delay={}", d.trim()));
                }
                if let Some(intr) = p
                    .interruption_context
                    .as_deref()
                    .filter(|s| !s.trim().is_empty())
                {
                    sit_parts.push(format!("interruption={}", intr.trim()));
                }
                if let Some(sf) = p
                    .social_feed_self_context
                    .as_deref()
                    .filter(|s| !s.trim().is_empty())
                {
                    let sf_s: String = sf.trim().chars().take(240).collect();
                    sit_parts.push(format!("social_feed={sf_s}"));
                }
                if let Some(h) = p
                    .hunger_label
                    .as_deref()
                    .filter(|s| !s.trim().is_empty())
                {
                    sit_parts.push(format!("hunger={}", h.trim()));
                }
                if let Some(dl) = p
                    .daily_life_context
                    .as_deref()
                    .filter(|s| !s.trim().is_empty())
                {
                    let dl_s: String = dl.trim().chars().take(600).collect();
                    sit_parts.push(format!("daily_life={dl_s}"));
                }
                for snip in &p.plugin_context_snippets {
                    let s = snip.trim();
                    if !s.is_empty() {
                        let clipped: String = s.chars().take(240).collect();
                        sit_parts.push(format!("plugin_context={clipped}"));
                    }
                }
                if !sit_parts.is_empty() {
                    permitted_claims.push(format!("[persona_situation] {}", sit_parts.join(" | ")));
                }
            }
        }

        let current_local_time = (now >= silian_world::MIN_CALENDAR_TS_MS)
            .then(|| silian_world::format_local_time_label(now, v.tz_offset_ms));
        let mut express_input = ExpressInput {
            act: act.to_owned(),
            intent_kind: intent.kind_name().to_owned(),
            presented: v.presented.clone(),
            presented_messages: v.presented_messages.clone(),
            group_thread_context: if isolate_history {
                Vec::new()
            } else {
                v.group_thread_context.clone()
            },
            target_speaker_id,
            stance_hint,
            retry_guidance: None,
            facts: if isolate_aux {
                Vec::new()
            } else {
                disclosable_facts
            },
            audience_kind: v.kind.clone(),
            current_group_name: v.current_group_name.clone(),
            shared_groups: v.shared_groups.clone(),
            tone: v.tone.clone(),
            current_local_time,
            persona: v.persona.clone(),
            speakers: v.speakers.clone(),
            adversarial_flags: v.adversarial_flags.clone(),
            cross_chat_context: if isolate_aux {
                Vec::new()
            } else {
                v.cross_chat_context.clone()
            },
            working_memory: if isolate_aux {
                Vec::new()
            } else {
                working_memory_texts.clone()
            },
            history: if isolate_history {
                Vec::new()
            } else {
                v.history_rounds.clone()
            },
        };

        let mut final_approved: Option<(String, String, ReviewInput)> = None;
        for review_attempt in 0..=1usize {
            let mut express_dropped_b1 = false;
            let mut express_dropped_b2 = false;
            let express_res = loop {
                match call_role_detailed(
                    store,
                    gateway,
                    v,
                    Role::Express,
                    None,
                    &clock,
                    &mut last_diag,
                    |cx, _| {
                        let res = gateway.express(cx, &express_input)?;
                        validate_express(&res.value)?;
                        Ok(res)
                    },
                    |_| ("express_draft", None),
                ) {
                    Ok(r) => break r,
                    Err(RoleCallErr::Model(ModelError::ContentFiltered { .. })) => {
                        if store.finished(v)?.is_some() {
                            return Err(Error::Conflict);
                        }
                        let has_b1 = !express_input.history.is_empty()
                            || !express_input.group_thread_context.is_empty();
                        let has_b2 = !express_input.facts.is_empty()
                            || !express_input.cross_chat_context.is_empty()
                            || !express_input.working_memory.is_empty();
                        if has_b1 && clock()? < turn_deadline_ms {
                            tracing::warn!(
                                turn_id = %v.turn,
                                conv = %v.audience,
                                dropped_rounds = express_input.history.len(),
                                "express hit provider content filter; retrying without recent room history/thread context"
                            );
                            express_input.history.clear();
                            express_input.group_thread_context.clear();
                            express_dropped_b1 = true;
                            continue;
                        }
                        if has_b2 && clock()? < turn_deadline_ms {
                            tracing::warn!(
                                turn_id = %v.turn,
                                conv = %v.audience,
                                dropped_facts = express_input.facts.len(),
                                "express hit provider content filter; retrying without facts/cross-chat background"
                            );
                            express_input.facts.clear();
                            express_input.cross_chat_context.clear();
                            express_input.working_memory.clear();
                            express_dropped_b2 = true;
                            continue;
                        }
                        let reason = last_diag
                            .take()
                            .unwrap_or_else(|| "stage=express | reason=content_filtered".into());
                        return Ok(CheckedDecision::provider_filtered_with(reason));
                    }
                    Err(err) => return Err(err.into_store_error()),
                }
            };
            if express_dropped_b1 {
                isolate_history = true;
                if !express_dropped_b2 {
                    quarantine_prior_history = true;
                }
                permitted_claims.retain(|c| {
                    !c.starts_with("[recent_chat:") && !c.starts_with("[recent_assistant_said]")
                });
            }
            if express_dropped_b2 {
                isolate_aux = true;
                aux_filter_role.get_or_insert(Role::Express);
            }
            let draft_text = express_res.value.text;
            let draft_id = format!("draft:{}:{}:{}", v.turn, v.attempt, review_attempt + 1);

            // Pre-Review deterministic guard (zero LLM cost): catches forbidden action brackets,
            // Markdown formatting, and literal negative_canon self-claims BEFORE invoking Role::Review.
            let pre_violation = check_pre_review_expression_guards(
                &draft_text,
                v.persona
                    .as_ref()
                    .and_then(|p| p.expression_config.as_ref()),
                v.persona
                    .as_ref()
                    .map(|p| p.negative_canon.as_slice())
                    .unwrap_or(&[]),
            );
            if let Some(violation) = pre_violation {
                if review_attempt == 0 && clock()? < turn_deadline_ms {
                    tracing::info!(
                        turn_id = %v.turn,
                        conv = %v.audience,
                        draft_id = %draft_id,
                        reject_code = violation.code.as_str(),
                        reason = %violation.reason,
                        "pre-review deterministic guard rejected draft 1; triggering targeted Express retry"
                    );
                    express_input.retry_guidance = Some(violation.retry_guidance);
                    continue;
                }
                let guard_now = clock().unwrap_or(now);
                tracing::warn!(
                    turn_id = %v.turn,
                    conv = %v.audience,
                    draft_id = %draft_id,
                    reject_code = violation.code.as_str(),
                    reason = %violation.reason,
                    "pre-review deterministic guard blocked draft after retry exhausted (fail-closed)"
                );
                let _ = store.record_call_audit(&CallAuditRecord {
                    call_id: format!("preguard:{}:{}:{}", v.turn, v.attempt, review_attempt + 1),
                    turn: v.turn.clone(),
                    attempt: v.attempt,
                    conversation: v.audience.clone(),
                    role: Role::Review,
                    provider_id: "pre_review_guard".into(),
                    model: "deterministic".into(),
                    input_watermark: v.revision,
                    started_at: guard_now,
                    finished_at: guard_now,
                    outcome_kind: "pre_review_guard_block".into(),
                    meta: CallMeta::default(),
                    draft_id: Some(draft_id),
                    review_reason: Some(violation.reason.clone()),
                    config_summary_json: gateway.policy(Role::Review).effective_config_summary().to_string(),
                });
                return Ok(CheckedDecision {
                    intent: Intent::Silent {},
                    reply: None,
                    summary: None,
                    summary_atoms: Vec::new(),
                    summary_topics: Vec::new(),
                    relations: Vec::new(),
                    recalled_sources,
                    memorize: Vec::new(),
                    silent_reason: Some(format_review_block_silent_reason(
                        "pre_review_guard",
                        &v.kind,
                        Some(&violation.reason),
                    )),
                    used_private_context,
                    is_command_reply: false,
                    chat_hold: ChatHold::Release,
                    provider_filtered: false,
                    quarantine_prior_history,
                });
            }

            let mut review_input = ReviewInput {
                draft_id: draft_id.clone(),
                draft: draft_text.clone(),
                audience_kind: v.kind.clone(),
                approved_intent: intent.kind_name().to_owned(),
                presented: v.presented.clone(),
                presented_messages: v.presented_messages.clone(),
                group_thread_context: if isolate_history {
                    Vec::new()
                } else {
                    v.group_thread_context.clone()
                },
                permitted_claims: if isolate_aux {
                    permitted_claims
                        .iter()
                        .filter(|c| {
                            !c.starts_with("[cross_chat:") && !c.starts_with("[working_memory]")
                        })
                        .cloned()
                        .collect()
                } else {
                    permitted_claims.clone()
                },
                protected_context: protected_for_review.clone(),
                channel_purpose: "chat".into(),
                speakers: v.speakers.clone(),
                adversarial_flags: v.adversarial_flags.clone(),
                negative_canon: v
                    .persona
                    .as_ref()
                    .map(|p| p.negative_canon.clone())
                    .unwrap_or_default(),
                expression_rules: v
                    .persona
                    .as_ref()
                    .map(|p| p.expression_rules.clone())
                    .unwrap_or_default(),
                persona_boundaries: v
                    .persona
                    .as_ref()
                    .map(|p| p.boundary_guidance.clone())
                    .unwrap_or_default(),
                effective_tone: v
                    .persona
                    .as_ref()
                    .and_then(|p| p.effective_tone)
                    .map(|t| t.as_str().to_owned())
                    .unwrap_or_else(|| v.tone.clone()),
                priority_boundary_directive: v
                    .persona
                    .as_ref()
                    .and_then(|p| p.priority_boundary_directive.clone()),
            };
            let review_res = loop {
                match call_role_detailed(
                    store,
                    gateway,
                    v,
                    Role::Review,
                    Some(&draft_id),
                    &clock,
                    &mut last_diag,
                    |cx, _| {
                        let res = gateway.review(cx, &review_input)?;
                        validate_review(&res.value)?;
                        Ok(res)
                    },
                    |d| {
                        (
                            if d.allow {
                                "review_allow"
                            } else {
                                "review_block"
                            },
                            d.reason.clone(),
                        )
                    },
                ) {
                    Ok(r) => break r,
                    Err(RoleCallErr::Model(ModelError::ContentFiltered { .. })) => {
                        if store.finished(v)?.is_some() {
                            return Err(Error::Conflict);
                        }
                        // Strip ONLY recent room history snippets from ReviewInput (NEVER drop
                        // `protected_context`, `draft`, or `presented` so privacy/safety review
                        // stays strictly fail-closed!).
                        let has_recent_hist = !review_input.group_thread_context.is_empty()
                            || review_input.permitted_claims.iter().any(|c| {
                                c.starts_with("[recent_chat:")
                                    || c.starts_with("[recent_assistant_said]")
                            });
                        if has_recent_hist && clock()? < turn_deadline_ms {
                            tracing::warn!(
                                turn_id = %v.turn,
                                conv = %v.audience,
                                draft_id = %draft_id,
                                "review hit provider content filter; retrying without recent room history claims"
                            );
                            review_input.group_thread_context.clear();
                            review_input.permitted_claims.retain(|c| {
                                !c.starts_with("[recent_chat:")
                                    && !c.starts_with("[recent_assistant_said]")
                            });
                            isolate_history = true;
                            quarantine_prior_history = true;
                            continue;
                        }
                        let has_aux_claims = review_input.permitted_claims.iter().any(|c| {
                            c.starts_with("[working_memory]") || c.starts_with("[cross_chat:")
                        });
                        if has_aux_claims && clock()? < turn_deadline_ms {
                            tracing::warn!(
                                turn_id = %v.turn,
                                conv = %v.audience,
                                draft_id = %draft_id,
                                "review hit provider content filter; retrying without working_memory/cross_chat claims"
                            );
                            review_input.permitted_claims.retain(|c| {
                                !c.starts_with("[working_memory]") && !c.starts_with("[cross_chat:")
                            });
                            isolate_aux = true;
                            aux_filter_role.get_or_insert(Role::Review);
                            continue;
                        }
                        let reason = last_diag
                            .take()
                            .unwrap_or_else(|| "stage=review | reason=content_filtered".into());
                        return Ok(CheckedDecision::provider_filtered_with(reason));
                    }
                    Err(err) => return Err(err.into_store_error()),
                }
            };
            if review_res.value.allow {
                final_approved = Some((draft_text, draft_id, review_input));
                break;
            }
            let code = review_res.value.reject_code;
            if review_attempt == 0
                && code.is_retryable()
                && let Some(static_hint) = code.static_retry_guidance()
                && clock()? < turn_deadline_ms
            {
                tracing::info!(
                    turn_id = %v.turn,
                    conv = %v.audience,
                    draft_id = %draft_id,
                    reject_code = code.as_str(),
                    "review rejected draft with retryable code; triggering single static self-healing retry"
                );
                express_input.retry_guidance = Some(static_hint);
                continue;
            }
            tracing::info!(
                turn_id = %v.turn,
                conv = %v.audience,
                draft_id = %draft_id,
                reject_code = code.as_str(),
                review_attempt,
                "review gate blocked draft (hard silent)"
            );
            // Abandon turn-dependent commitments (e.g. Accept) together with blocked draft!
            return Ok(CheckedDecision {
                intent: Intent::Silent {},
                reply: None,
                summary: None,
                summary_atoms: Vec::new(),
                summary_topics: Vec::new(),
                relations: Vec::new(),
                recalled_sources,
                memorize: Vec::new(),
                silent_reason: Some(format_review_block_silent_reason(
                    "review",
                    &v.kind,
                    review_res.value.reason.as_deref(),
                )),
                used_private_context,
                is_command_reply: false,
                chat_hold: ChatHold::Release,
                provider_filtered: false,
                quarantine_prior_history,
            });
        }

        let Some((draft_text, draft_id, review_input)) = final_approved else {
            return Ok(CheckedDecision::silent_with(
                "stage=review | reason=review_block",
            ));
        };

        // 5. Post-Review deterministic code guards (OutputLeakGuard + OutputSafetyGuard + (u:ID) + GroupPrivateLeakGuard).
        let mut rendered_system_prompts: Vec<String> = Vec::new();
        if let Some(sp) = gateway.deliberate_system_prompt(&delib_input) {
            rendered_system_prompts.push(sp);
        }
        if let Some(sp) = gateway.express_system_prompt(&express_input) {
            rendered_system_prompts.push(sp);
        }
        if let Some(sp) = gateway.review_system_prompt(&review_input) {
            rendered_system_prompts.push(sp);
        }
        let system_prompt_refs: Vec<&str> =
            rendered_system_prompts.iter().map(String::as_str).collect();
        let mut guard_sources: Vec<&str> = Vec::new();
        for s in &v.persona_guard_snippets {
            guard_sources.push(s.as_str());
        }
        if let Some(p) = &v.persona {
            guard_sources.push(&p.identity_brief);
            guard_sources.push(&p.mood_guidance);
            guard_sources.push(&p.relationship_stance);
            for r in &p.expression_rules {
                guard_sources.push(r.as_str());
            }
            for b in &p.boundary_guidance {
                guard_sources.push(b.as_str());
            }
            for wb in &p.worldbook_snippets {
                guard_sources.push(wb.as_str());
            }
            for nc in &p.negative_canon {
                guard_sources.push(nc.as_str());
            }
            for dt in &p.daily_texture {
                guard_sources.push(dt.as_str());
            }
            for vc in &p.voice_cues {
                guard_sources.push(vc.as_str());
            }
            for om in &p.origin_memories {
                guard_sources.push(om.as_str());
            }
        }
        let mut guard_block =
            check_output_guards(&draft_text, &system_prompt_refs, &guard_sources).err();
        if guard_block.is_none() && v.kind == "group" && !protected_for_review.is_empty() {
            let mut allowed_public_texts: Vec<&str> = Vec::new();
            for p in &v.presented {
                allowed_public_texts.push(p.as_str());
            }
            for c in &permitted_claims_for_guard {
                allowed_public_texts.push(c.as_str());
            }
            for hr in &v.history_rounds {
                for m in &hr.messages {
                    match m {
                        WireMessage::User { content } => allowed_public_texts.push(content.as_str()),
                        WireMessage::Assistant {
                            content: Some(content),
                            ..
                        } => allowed_public_texts.push(content.as_str()),
                        _ => {}
                    }
                }
            }
            guard_block = check_group_private_leak(
                &draft_text,
                &protected_for_review,
                &allowed_public_texts,
            )
            .err();
        }
        if let Some(block) = guard_block {
            let guard_now = clock().unwrap_or(now);
            let outcome_kind = block.outcome_kind();
            let detail = block.detail();
            tracing::warn!(
                turn_id = %v.turn,
                attempt = v.attempt,
                conv = %v.audience,
                outcome = outcome_kind,
                detail,
                "post-review code guard blocked outbound draft"
            );
            let policy = gateway.policy(Role::Review);
            let _ = store.record_call_audit(&CallAuditRecord {
                call_id: format!("guard:{}:{}", v.turn, v.attempt),
                turn: v.turn.clone(),
                attempt: v.attempt,
                conversation: v.audience.clone(),
                role: Role::Review,
                provider_id: "code_guard".into(),
                model: "deterministic".into(),
                input_watermark: v.revision,
                started_at: guard_now,
                finished_at: guard_now,
                outcome_kind: outcome_kind.to_owned(),
                meta: CallMeta::default(),
                draft_id: Some(draft_id),
                review_reason: None,
                config_summary_json: policy.effective_config_summary().to_string(),
            });
            let _ = store.record_guard_anomaly(v, outcome_kind, detail, guard_now);
            return Ok(CheckedDecision {
                intent: Intent::Silent {},
                reply: None,
                summary: None,
                summary_atoms: Vec::new(),
                summary_topics: Vec::new(),
                relations: Vec::new(),
                recalled_sources,
                memorize: Vec::new(),
                silent_reason: Some(format!(
                    "stage=code_guard | reason={outcome_kind} ({detail})"
                )),
                used_private_context,
                is_command_reply: false,
                chat_hold: ChatHold::Release,
                provider_filtered: false,
                quarantine_prior_history,
            });
        }

        let effective_chat_hold = if decided_chat_hold == ChatHold::Release
            && reply_ends_with_question(&draft_text)
        {
            ChatHold::Normal
        } else {
            decided_chat_hold
        };

        Ok(CheckedDecision {
            intent,
            reply: Some(draft_text),
            summary: None,
            summary_atoms: Vec::new(),
            summary_topics: Vec::new(),
            relations: Vec::new(),
            recalled_sources,
            memorize: Vec::new(),
            silent_reason: None,
            used_private_context,
            is_command_reply: false,
            chat_hold: effective_chat_hold,
            provider_filtered: false,
            quarantine_prior_history,
        })
    })()
    .unwrap_or_else(|err| {
        let reason = last_diag
            .take()
            .unwrap_or_else(|| format!("stage=pipeline | reason={err:?}"));
        tracing::warn!(
            turn_id = %v.turn,
            attempt = v.attempt,
            conv = %v.audience,
            error = ?err,
            diag = %reason,
            "turn execution degraded to silent"
        );
        CheckedDecision::silent_with(reason)
    });
    let commit_now = clock()?;
    let commit_ref = store.commit(v, &checked, commit_now)?;
    tracing::info!(
        turn_id = %v.turn,
        attempt = v.attempt,
        conv = %v.audience,
        trigger = %v.trigger_kind,
        replied = commit_ref.message.is_some(),
        action_id = ?commit_ref.action,
        "turn committed"
    );

    // 6. Post-commit single-writer `Role::Reflect` (runs sequentially on the same writer thread
    // right after reply is committed to `delivery(pending)` so outbound latency is 0, failure is
    // 100% isolated from the already-sent reply, and leaf-source fence prevents stale writes).
    // Also runs on intentional/guarded silent turns that were directly addressed to the persona
    // (private chats or group @self/reply-to-self) so semantic `SocialGrade::SevereAbuse` still
    // escalates self-protection gates and cooldowns even when cold-shouldered or safety-guarded.
    let should_reflect_on_reply = commit_ref.message.is_some() && checked.reply().is_some();
    let is_guarded_or_intentional_silent = checked.reply().is_none()
        && checked.silent_reason().is_some_and(|r| {
            r.starts_with("stage=deliberate | reason=intent_silent")
                || r.starts_with("stage=code_guard |")
                || r.starts_with("stage=review |")
                || r.starts_with("stage=pre_review_guard |")
        });
    let is_addressed_silent = is_guarded_or_intentional_silent
        && (v.kind == "private" || !v.direct_addressed_actors.is_empty());
    if (should_reflect_on_reply || is_addressed_silent)
        && !checked.is_command_reply()
        && checked.summary().is_none()
        && !v.presented_evidence.is_empty()
    {
        let ref_policy = gateway.policy(Role::Reflect);
        if v.kind == "private" && !ref_policy.allow_private {
            if should_reflect_on_reply
                && let Err(err) = store.commit_reflection(v, None, clock().unwrap_or(commit_now))
            {
                tracing::warn!(
                    turn_id = %v.turn,
                    error = ?err,
                    "fallback commit_reflection failed after private reflect egress gate"
                );
            }
        } else {
            let mut ev_id_to_msg = BTreeMap::new();
            let ev_items: Vec<ReflectEvidenceItem> = v
                .presented_evidence
                .iter()
                .enumerate()
                .map(|(i, ev)| {
                    let id = format!("m{}", i + 1);
                    ev_id_to_msg.insert(id.clone(), ev.message_id.clone());
                    let pm = v.presented_messages.get(i);
                    let speaker_id = pm.map(|m| m.speaker_id.clone()).unwrap_or_else(|| {
                        if let Some(uid) = ev.speaker.rsplit_once(":user:").map(|(_, u)| u) {
                            format!("user:{uid}")
                        } else {
                            format!("local:{}", ev.speaker)
                        }
                    });
                    let speaker_label = pm
                        .map(|m| m.speaker_label.clone())
                        .unwrap_or_else(|| ev.speaker.clone());
                    let targets = pm.map(|m| m.mentions.clone()).unwrap_or_default();
                    let reply_context =
                        pm.and_then(|m| match (&m.reply_to_speaker, &m.reply_to_text) {
                            (Some(s), Some(t)) => Some(format!("reply({s}): {t}")),
                            (Some(s), None) => Some(format!("reply({s})")),
                            (None, Some(t)) => Some(format!("reply: {t}")),
                            (None, None) => None,
                        });
                    ReflectEvidenceItem {
                        id,
                        speaker_id,
                        speaker_label,
                        targets,
                        reply_context,
                        time: silian_world::format_local_datetime_hm(
                            ev.occurred_at,
                            v.tz_offset_ms,
                        ),
                        text: ev.text.clone(),
                    }
                })
                .collect();
            let reflect_local_time = (commit_now >= silian_world::MIN_CALENDAR_TS_MS)
                .then(|| silian_world::format_local_time_label(commit_now, v.tz_offset_ms));
            let mut reflect_input = ReflectInput {
                audience_kind: v.kind.clone(),
                current_local_time: reflect_local_time,
                evidence: ev_items,
                assistant_reply: checked.reply().map(str::to_owned),
                recent_context: if checked.quarantine_prior_history() {
                    Vec::new()
                } else {
                    v.relation_recent_context.clone()
                },
                persons: v.relation_persons.clone(),
                speakers: v.speakers.clone(),
                current_relations: v.existing_relations.clone(),
                allow_memorize: v.agentic_memorize_enabled,
            };
            let started = clock().unwrap_or(commit_now);
            let timeout_i64 = i64::try_from(ref_policy.timeout_ms)
                .unwrap_or(15_000)
                .max(100);
            let call_id = format!("reflect:{}:{}", v.turn, v.attempt);
            let cx = CallContext {
                id: call_id.clone(),
                deadline: started.saturating_add(timeout_i64),
            };
            let reflect_ref_now = v
                .presented_evidence
                .first()
                .map(|e| e.occurred_at)
                .filter(|&ts| ts >= silian_world::MIN_CALENDAR_TS_MS)
                .unwrap_or(commit_now);
            let raw_reflect = match gateway.reflect(&cx, &reflect_input) {
                Err(ModelError::ContentFiltered { .. })
                    if !reflect_input.recent_context.is_empty() =>
                {
                    tracing::warn!(
                        turn_id = %v.turn,
                        conv = %v.audience,
                        "post-commit reflect hit provider content filter; retrying once without recent_context"
                    );
                    reflect_input.recent_context.clear();
                    gateway.reflect(&cx, &reflect_input)
                }
                other => other,
            };
            let call_res = raw_reflect.and_then(|r| {
                let mut validated = validate_reflect(&reflect_input, &r.value, &ev_id_to_msg)?;
                let mut reflect_rewrites = 0usize;
                let mut reflect_tokens: Vec<&'static str> = Vec::new();
                for prop in &mut validated.memorize {
                    let rep = anchor_unanchored_relative_time(
                        &prop.text,
                        reflect_ref_now,
                        v.tz_offset_ms,
                    );
                    if rep.rewrites > 0 {
                        reflect_rewrites = reflect_rewrites.saturating_add(rep.rewrites);
                        reflect_tokens.extend(rep.matched_tokens);
                        prop.text = rep.text;
                    }
                }
                for fu in &mut validated.followups {
                    let rep = anchor_unanchored_relative_time(
                        &fu.context_fact,
                        reflect_ref_now,
                        v.tz_offset_ms,
                    );
                    if rep.rewrites > 0 {
                        reflect_rewrites = reflect_rewrites.saturating_add(rep.rewrites);
                        reflect_tokens.extend(rep.matched_tokens);
                        fu.context_fact = rep.text;
                    }
                }
                if reflect_rewrites > 0 {
                    tracing::warn!(
                        role = "reflect",
                        turn_id = %v.turn,
                        conv = %v.audience,
                        rewrites = reflect_rewrites,
                        tokens = ?reflect_tokens,
                        "anchored unanchored relative time tokens in reflect output"
                    );
                }
                Ok((validated, r.meta))
            });
            let finished = clock().unwrap_or(started);
            let (validated_opt, outcome_kind, meta) = match call_res {
                Ok((validated, meta)) => (Some(validated), "reflect_completed".to_owned(), meta),
                Err(err) => {
                    tracing::warn!(
                        turn_id = %v.turn,
                        attempt = v.attempt,
                        conv = %v.audience,
                        error = ?err,
                        "post-commit reflect failed; keeping sent reply and falling back social observation"
                    );
                    (
                        None,
                        err.outcome_kind().to_owned(),
                        CallMeta {
                            http_status: err.http_status(),
                            ..CallMeta::default()
                        },
                    )
                }
            };
            let _ = store.record_call_audit(&CallAuditRecord {
                call_id,
                turn: v.turn.clone(),
                attempt: v.attempt,
                conversation: v.audience.clone(),
                role: Role::Reflect,
                provider_id: ref_policy.provider_id.clone(),
                model: ref_policy.model.clone(),
                input_watermark: v.revision,
                started_at: started,
                finished_at: finished,
                outcome_kind,
                meta,
                draft_id: None,
                review_reason: None,
                config_summary_json: ref_policy.effective_config_summary().to_string(),
            });
            if (should_reflect_on_reply || validated_opt.is_some())
                && let Err(err) = store.commit_reflection(v, validated_opt.as_ref(), finished)
            {
                tracing::warn!(
                    turn_id = %v.turn,
                    error = ?err,
                    "commit_reflection failed; reply remains committed"
                );
            }
        }
    }

    // 7. Post-commit bounded bisection quarantine for previously-persisted long-term memories
    // that now trigger an upstream provider content filter (e.g. provider policy tightening or
    // switching to a stricter provider). Runs AFTER `store.commit` so outbound reply latency is 0,
    // probes the exact rejecting role with `max_tokens = 1`, and ONLY quarantines a `SourceRef`
    // after a mandatory single-item confirmation probe returns `Ok(true)` (zero false positives).
    if let Some(probe_role) = aux_filter_role
        && !checked.provider_filtered()
    {
        let mut suspects: Vec<(SourceRef, String, bool)> = Vec::new();
        let mut seen_keys: HashSet<silian_memory::SourceKey> = HashSet::new();
        let mut push_suspect = |src: SourceRef, text: String, is_private: bool| {
            let trimmed = text.trim();
            if trimmed.is_empty() || suspects.len() >= 32 {
                return;
            }
            if seen_keys.insert(src.key.clone()) {
                suspects.push((src, trimmed.to_owned(), is_private));
            }
        };
        for (src, text, is_private) in aux_fact_suspects {
            push_suspect(src, text, is_private);
        }
        if probe_role == Role::Deliberate
            && !v.protected_sources.is_empty()
            && let Ok(rows) = store.load_memory_source_texts(v, &v.protected_sources)
        {
            for (src, text, is_private) in rows {
                push_suspect(src, text, is_private);
            }
        }
        if !v.cross_chat_context.is_empty()
            && !v.sources.is_empty()
            && let Ok(rows) = store.load_memory_source_texts(v, &v.sources)
        {
            for (src, text, is_private) in rows {
                push_suspect(src, text, is_private);
            }
        }
        if !suspects.is_empty() {
            let (confirmed, probes_used) =
                bisect_poisoned_memory_sources(gateway, probe_role, &suspects, 10);
            if !confirmed.is_empty() {
                let q_now = clock().unwrap_or(commit_now);
                match store.quarantine_memory_sources(
                    v,
                    &confirmed,
                    "provider_content_filter_bisect",
                    q_now,
                ) {
                    Ok(quarantined) => {
                        tracing::warn!(
                            turn_id = %v.turn,
                            conv = %v.audience,
                            role = probe_role.as_str(),
                            suspects = suspects.len(),
                            probes_used,
                            quarantined,
                            "post-commit bisection quarantined persisted memory sources triggering provider content filter"
                        );
                    }
                    Err(err) => {
                        tracing::warn!(
                            turn_id = %v.turn,
                            conv = %v.audience,
                            error = ?err,
                            "post-commit quarantine_memory_sources failed"
                        );
                    }
                }
            } else {
                tracing::info!(
                    turn_id = %v.turn,
                    conv = %v.audience,
                    role = probe_role.as_str(),
                    suspects = suspects.len(),
                    probes_used,
                    "post-commit bisection found no single persisted memory source triggering provider content filter"
                );
            }
        }
    }

    Ok(commit_ref)
}

/// Binary-search suspect persisted memory sources against `probe_role` using lightweight
/// `probe_content_filter` calls (`max_tokens = 1`), capped at `max_probes`.
///
/// Safety invariants:
/// - **Zero false positives**: a `SourceRef` is returned ONLY after probing that single item
///   alone returns `Ok(true)`.
/// - **Fail-safe on transient/budget/auth errors**: any `Err(_)` from `probe_content_filter`
///   aborts further probing immediately without quarantining unverified items.
/// - **Privacy-safe**: propagates `contains_private = slice.iter().any(|(_, _, p)| *p)` so
///   private sources are never sent to a role with `allow_private = false`.
fn bisect_poisoned_memory_sources(
    gateway: &dyn RoleGateway,
    probe_role: Role,
    suspects: &[(SourceRef, String, bool)],
    max_probes: usize,
) -> (Vec<SourceRef>, usize) {
    if suspects.is_empty() || max_probes == 0 {
        return (Vec::new(), 0);
    }
    let mut probes_used = 0usize;
    let mut probe_range = |lo: usize, hi: usize| -> Option<bool> {
        if probes_used >= max_probes {
            return None;
        }
        let slice = suspects.get(lo..hi)?;
        if slice.is_empty() {
            return Some(false);
        }
        let contains_private = slice.iter().any(|(_, _, is_priv)| *is_priv);
        let mut payload = String::new();
        for (idx, (_, text, _)) in slice.iter().enumerate() {
            if idx > 0 {
                payload.push('\n');
            }
            for ch in text.chars().take(500) {
                payload.push(ch);
            }
        }
        probes_used += 1;
        gateway
            .probe_content_filter(probe_role, &payload, contains_private)
            .ok()
    };

    let mut confirmed: Vec<SourceRef> = Vec::new();
    let mut stack: Vec<(usize, usize, bool)> = vec![(0, suspects.len(), false)];
    while let Some((lo, hi, known_positive)) = stack.pop() {
        let len = hi.saturating_sub(lo);
        if len == 0 {
            continue;
        }
        if len == 1 {
            // Mandatory single-item confirmation probe before quarantining.
            match probe_range(lo, hi) {
                Some(true) => {
                    if let Some((src, _, _)) = suspects.get(lo) {
                        confirmed.push(src.clone());
                    }
                }
                Some(false) => {}
                None => break,
            }
            continue;
        }
        if !known_positive {
            match probe_range(lo, hi) {
                Some(true) => {}
                Some(false) => continue,
                None => break,
            }
        }
        let mid = lo + len / 2;
        match probe_range(lo, mid) {
            Some(true) => {
                // Check right half afterwards if budget allows (handles multiple poisoned rows).
                stack.push((mid, hi, false));
                if mid - lo == 1 {
                    if let Some((src, _, _)) = suspects.get(lo) {
                        confirmed.push(src.clone());
                    }
                } else {
                    stack.push((lo, mid, true));
                }
            }
            Some(false) => {
                stack.push((mid, hi, true));
            }
            None => break,
        }
    }
    (confirmed, probes_used)
}

/// Evaluate a proactive share draft through the unified binary `Role::Review` gate.
/// Returns `(allowed, audit_record)` — caller commits delivery ONLY when `allowed == true`.
#[allow(clippy::too_many_arguments)]
pub fn review_proactive_draft(
    gateway: &dyn RoleGateway,
    reason_key: &str,
    conversation: &str,
    audience_kind: &str,
    draft_text: &str,
    permitted_claims: Vec<String>,
    input_watermark: i64,
    started_at: i64,
    finished_at: impl FnOnce() -> i64,
) -> (bool, CallAuditRecord) {
    review_proactive_draft_with_slot(
        gateway,
        None,
        reason_key,
        conversation,
        audience_kind,
        draft_text,
        permitted_claims,
        None,
        "",
        input_watermark,
        started_at,
        finished_at,
    )
}

#[allow(clippy::too_many_arguments)]
fn review_proactive_draft_with_slot(
    gateway: &dyn RoleGateway,
    slot: Option<&str>,
    reason_key: &str,
    conversation: &str,
    audience_kind: &str,
    draft_text: &str,
    permitted_claims: Vec<String>,
    persona: Option<&PersonaContext>,
    effective_tone: &str,
    input_watermark: i64,
    started_at: i64,
    finished_at: impl FnOnce() -> i64,
) -> (bool, CallAuditRecord) {
    let policy = match slot {
        Some(s) => gateway.policy_for_slot(s, Role::Review),
        None => gateway.policy(Role::Review),
    };
    let call_id = format!("proactive-review:{reason_key}:{started_at}");
    let draft_id = format!("proactive:{reason_key}");
    if audience_kind == "private" && !policy.allow_private {
        let end = finished_at();
        return (
            false,
            CallAuditRecord {
                call_id,
                turn: format!("proactive:{reason_key}"),
                attempt: 1,
                conversation: conversation.to_owned(),
                role: Role::Review,
                provider_id: policy.provider_id.clone(),
                model: policy.model.clone(),
                input_watermark,
                started_at,
                finished_at: end,
                outcome_kind: "unauthorized".into(),
                meta: CallMeta::default(),
                draft_id: Some(draft_id),
                review_reason: None,
                config_summary_json: policy.effective_config_summary().to_string(),
            },
        );
    }
    let timeout_i64 = i64::try_from(policy.timeout_ms).unwrap_or(15_000).max(100);
    let ctx = CallContext {
        id: call_id.clone(),
        deadline: started_at.saturating_add(timeout_i64),
    };
    let mut input = ReviewInput {
        draft_id: draft_id.clone(),
        draft: draft_text.to_owned(),
        audience_kind: audience_kind.to_owned(),
        approved_intent: "proactive_share".into(),
        presented: Vec::new(),
        presented_messages: Vec::new(),
        group_thread_context: Vec::new(),
        permitted_claims,
        protected_context: Vec::new(),
        channel_purpose: "proactive".into(),
        speakers: Vec::new(),
        adversarial_flags: Vec::new(),
        negative_canon: persona
            .map(|p| p.negative_canon.clone())
            .unwrap_or_default(),
        expression_rules: persona
            .map(|p| p.expression_rules.clone())
            .unwrap_or_default(),
        persona_boundaries: persona
            .map(|p| p.boundary_guidance.clone())
            .unwrap_or_default(),
        effective_tone: persona
            .and_then(|p| p.effective_tone)
            .map(|t| t.as_str().to_owned())
            .unwrap_or_else(|| effective_tone.to_owned()),
        priority_boundary_directive: persona.and_then(|p| p.priority_boundary_directive.clone()),
    };
    let invoke_review = |inp: &ReviewInput| match slot {
        Some(s) => gateway.review_slot(s, &ctx, inp),
        None => gateway.review(&ctx, inp),
    };
    let call_res = match invoke_review(&input) {
        Err(ModelError::ContentFiltered { .. })
            if input.permitted_claims.iter().any(|c| {
                c.starts_with("[recent_chat:")
                    || c.starts_with("[recent_assistant_said]")
                    || c.starts_with("[working_memory]")
            }) =>
        {
            tracing::warn!(
                conv = conversation,
                reason_key,
                "proactive review hit provider content filter; retrying once without recent chat history/working memory claims"
            );
            input.permitted_claims.retain(|c| {
                !c.starts_with("[recent_chat:")
                    && !c.starts_with("[recent_assistant_said]")
                    && !c.starts_with("[working_memory]")
            });
            invoke_review(&input)
        }
        other => other,
    };
    let res = call_res.and_then(|r| {
        validate_review(&r.value)?;
        Ok(r)
    });
    let end = finished_at();
    let (allowed, outcome_kind, meta, review_reason) = match res {
        Ok(r) => (
            r.value.allow,
            if r.value.allow {
                "review_allow".to_owned()
            } else {
                "review_block".to_owned()
            },
            r.meta,
            r.value.reason,
        ),
        Err(err) => (
            false,
            err.outcome_kind().to_owned(),
            CallMeta {
                http_status: err.http_status(),
                ..CallMeta::default()
            },
            None,
        ),
    };
    (
        allowed,
        CallAuditRecord {
            call_id,
            turn: format!("proactive:{reason_key}"),
            attempt: 1,
            conversation: conversation.to_owned(),
            role: Role::Review,
            provider_id: policy.provider_id.clone(),
            model: policy.model.clone(),
            input_watermark,
            started_at,
            finished_at: end,
            outcome_kind,
            meta,
            draft_id: Some(draft_id),
            review_reason,
            config_summary_json: policy.effective_config_summary().to_string(),
        },
    )
}

/// Request payload for out-of-transaction persona-voiced proactive drafting & binary review.
#[derive(Clone, Debug)]
pub struct ProactiveDraftRequest {
    pub candidate_id: String,
    pub conversation: String,
    pub trigger_kind: String,
    pub topic: String,
    pub permitted_claims: Vec<String>,
    pub tone: String,
    pub persona: Option<PersonaContext>,
    pub persona_guard_snippets: Vec<String>,
    pub history: Vec<HistoryRound>,
    pub working_memory: Vec<WorkingMemoryItem>,
    pub input_watermark: i64,
}

pub struct ProactiveDraftOutcome {
    pub draft: Result<String, &'static str>,
    pub audits: Vec<CallAuditRecord>,
}

/// Execute `Role::Express` -> `check_output_guards` -> `Role::Review` completely outside SQLite
/// transactions for a proactive companion candidate.
pub fn draft_and_review_proactive(
    gateway: &dyn RoleGateway,
    req: &ProactiveDraftRequest,
    now_fn: impl Fn() -> i64,
) -> ProactiveDraftOutcome {
    let mut audits = Vec::new();
    let exp_policy = gateway.policy(Role::Express);
    let started_at = now_fn();
    let exp_call_id = format!("proactive-express:{}:{started_at}", req.candidate_id);

    if !exp_policy.allow_private {
        audits.push(CallAuditRecord {
            call_id: exp_call_id,
            turn: format!("proactive:{}", req.candidate_id),
            attempt: 1,
            conversation: req.conversation.clone(),
            role: Role::Express,
            provider_id: exp_policy.provider_id.clone(),
            model: exp_policy.model.clone(),
            input_watermark: req.input_watermark,
            started_at,
            finished_at: now_fn(),
            outcome_kind: "unauthorized".into(),
            meta: CallMeta::default(),
            draft_id: None,
            review_reason: None,
            config_summary_json: exp_policy.effective_config_summary().to_string(),
        });
        return ProactiveDraftOutcome {
            draft: Err("express_private_denied"),
            audits,
        };
    }

    let timeout_i64 = i64::try_from(exp_policy.timeout_ms)
        .unwrap_or(15_000)
        .max(100);
    let ctx = CallContext {
        id: exp_call_id.clone(),
        deadline: started_at.saturating_add(timeout_i64),
    };
    let mut express_input = ExpressInput {
        act: "proactive_share".into(),
        intent_kind: req.trigger_kind.clone(),
        presented: vec![format!("主动发起主题：{}", req.topic)],
        presented_messages: Vec::new(),
        group_thread_context: Vec::new(),
        target_speaker_id: None,
        stance_hint: StanceHint::Normal,
        retry_guidance: None,
        facts: req.permitted_claims.clone(),
        audience_kind: "private".into(),
        current_group_name: None,
        shared_groups: Vec::new(),
        tone: req.tone.clone(),
        current_local_time: req
            .persona
            .as_ref()
            .and_then(|p| p.local_time_label.clone()),
        persona: req.persona.clone(),
        speakers: Vec::new(),
        adversarial_flags: Vec::new(),
        cross_chat_context: Vec::new(),
        working_memory: req
            .working_memory
            .iter()
            .filter_map(|w| {
                let trimmed = w.text.trim();
                (!trimmed.is_empty()).then(|| trimmed.to_owned())
            })
            .collect(),
        history: req.history.clone(),
    };

    let mut proactive_history_isolated = false;
    let mut proactive_wm_isolated = false;
    let raw_exp_res = match gateway.express(&ctx, &express_input) {
        Err(ModelError::ContentFiltered { .. })
            if !express_input.history.is_empty() || !express_input.working_memory.is_empty() =>
        {
            tracing::warn!(
                conv = %req.conversation,
                candidate_id = %req.candidate_id,
                "proactive express hit provider content filter; retrying once without recent history/working memory"
            );
            if !express_input.history.is_empty() {
                express_input.history.clear();
                proactive_history_isolated = true;
            }
            if !express_input.working_memory.is_empty() {
                express_input.working_memory.clear();
                proactive_wm_isolated = true;
            }
            gateway.express(&ctx, &express_input)
        }
        other => other,
    };
    let exp_res = raw_exp_res.and_then(|r| {
        validate_express(&r.value)?;
        Ok(r)
    });
    let exp_end = now_fn();
    let draft_text = match exp_res {
        Ok(r) => {
            audits.push(CallAuditRecord {
                call_id: exp_call_id,
                turn: format!("proactive:{}", req.candidate_id),
                attempt: 1,
                conversation: req.conversation.clone(),
                role: Role::Express,
                provider_id: exp_policy.provider_id.clone(),
                model: exp_policy.model.clone(),
                input_watermark: req.input_watermark,
                started_at,
                finished_at: exp_end,
                outcome_kind: "express_ok".into(),
                meta: r.meta,
                draft_id: Some(format!("proactive:{}", req.candidate_id)),
                review_reason: None,
                config_summary_json: exp_policy.effective_config_summary().to_string(),
            });
            r.value.text.trim().to_owned()
        }
        Err(err) => {
            audits.push(CallAuditRecord {
                call_id: exp_call_id,
                turn: format!("proactive:{}", req.candidate_id),
                attempt: 1,
                conversation: req.conversation.clone(),
                role: Role::Express,
                provider_id: exp_policy.provider_id.clone(),
                model: exp_policy.model.clone(),
                input_watermark: req.input_watermark,
                started_at,
                finished_at: exp_end,
                outcome_kind: err.outcome_kind().to_owned(),
                meta: CallMeta {
                    http_status: err.http_status(),
                    ..CallMeta::default()
                },
                draft_id: None,
                review_reason: None,
                config_summary_json: exp_policy.effective_config_summary().to_string(),
            });
            return ProactiveDraftOutcome {
                draft: Err("express_failed"),
                audits,
            };
        }
    };

    if is_proactive_skip_signal(&draft_text) {
        return ProactiveDraftOutcome {
            draft: Err("skipped_by_model"),
            audits,
        };
    }

    // Deterministic pre-review leak/safety guard.
    let mut guard_sources = req.persona_guard_snippets.clone();
    if let Some(p) = &req.persona {
        guard_sources.extend(p.negative_canon.iter().cloned());
        guard_sources.extend(p.daily_texture.iter().cloned());
        guard_sources.extend(p.voice_cues.iter().cloned());
        guard_sources.extend(p.origin_memories.iter().cloned());
    }
    let guard_refs: Vec<&str> = guard_sources.iter().map(String::as_str).collect();
    if check_output_guards(&draft_text, &guard_refs, &[]).is_err() {
        return ProactiveDraftOutcome {
            draft: Err("output_guard_blocked"),
            audits,
        };
    }

    // Unified binary Review gate: supply recent same-conversation history (including
    // standalone prior proactive assistant messages and user replies) plus live persona
    // situation so Review can catch repeated questions without false-blocking grounded drafts.
    let mut review_claims = req.permitted_claims.clone();
    {
        if !proactive_wm_isolated {
            for wm in &req.working_memory {
                let trimmed = wm.text.trim();
                if !trimmed.is_empty() {
                    review_claims.push(format!("[working_memory] {trimmed}"));
                }
            }
        }
        if !proactive_history_isolated {
            let mut recent_msgs: Vec<(&'static str, Option<&str>, &str)> = Vec::new();
            for hr in &req.history {
                let t_lbl = hr
                    .time_label
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                for m in &hr.messages {
                    match m {
                        WireMessage::User { content } if !content.trim().is_empty() => {
                            recent_msgs.push(("user", t_lbl, content.trim()));
                        }
                        WireMessage::Assistant {
                            content: Some(content),
                            ..
                        } if !content.trim().is_empty() => {
                            recent_msgs.push(("assistant", t_lbl, content.trim()));
                        }
                        _ => {}
                    }
                }
            }
            let keep_from = recent_msgs.len().saturating_sub(24);
            for &(speaker_role, t_lbl, text) in recent_msgs.get(keep_from..).unwrap_or_default() {
                let snippet: String = text.chars().take(320).collect();
                if let Some(tp) = t_lbl {
                    review_claims.push(format!("[recent_chat:{speaker_role}] [{tp}] {snippet}"));
                } else {
                    review_claims.push(format!("[recent_chat:{speaker_role}] {snippet}"));
                }
            }
        }
        if let Some(p) = &req.persona {
            let mut sit_parts: Vec<String> = Vec::new();
            if !p.display_name.trim().is_empty() {
                sit_parts.push(format!("name={}", p.display_name.trim()));
            }
            if let Some(t) = p
                .local_time_label
                .as_deref()
                .filter(|s| !s.trim().is_empty())
            {
                sit_parts.push(format!("time={}", t.trim()));
            }
            if let Some(loc) = p
                .current_location
                .as_deref()
                .filter(|s| !s.trim().is_empty())
            {
                sit_parts.push(format!("location={}", loc.trim()));
            }
            if let Some(act_lbl) = p
                .current_activity
                .as_deref()
                .filter(|s| !s.trim().is_empty())
            {
                sit_parts.push(format!("activity={}", act_lbl.trim()));
            }
            if let Some(w) = p.weather_label.as_deref().filter(|s| !s.trim().is_empty()) {
                sit_parts.push(format!("weather={}", w.trim()));
            }
            if let Some(r) = p
                .sleep_phase_label
                .as_deref()
                .filter(|s| !s.trim().is_empty())
            {
                sit_parts.push(format!("rhythm={}", r.trim()));
            }
            if let Some(h) = p.hunger_label.as_deref().filter(|s| !s.trim().is_empty()) {
                sit_parts.push(format!("hunger={}", h.trim()));
            }
            if !sit_parts.is_empty() {
                review_claims.push(format!("[persona_situation] {}", sit_parts.join(" | ")));
            }
        }
    }
    let rev_start = now_fn();
    let (allowed, rev_audit) = review_proactive_draft_with_slot(
        gateway,
        None,
        &req.candidate_id,
        &req.conversation,
        "private",
        &draft_text,
        review_claims,
        req.persona.as_ref(),
        &req.tone,
        req.input_watermark,
        rev_start,
        &now_fn,
    );
    audits.push(rev_audit);
    if !allowed {
        return ProactiveDraftOutcome {
            draft: Err("review_blocked"),
            audits,
        };
    }
    ProactiveDraftOutcome {
        draft: Ok(draft_text),
        audits,
    }
}

/// Request payload for out-of-transaction persona-voiced social feed post drafting & binary review.
#[derive(Clone, Debug)]
pub struct SocialFeedDraftRequest {
    pub request_id: String,
    pub topic_hint: String,
    pub permitted_claims: Vec<String>,
    pub persona: Option<PersonaContext>,
    pub persona_guard_snippets: Vec<String>,
}

pub struct SocialFeedDraftOutcome {
    pub draft: Result<String, &'static str>,
    pub audits: Vec<CallAuditRecord>,
}

/// Execute `Role::Express` (`act="social_feed_post"`) -> `check_output_guards` -> `Role::Review`
/// completely outside SQLite transactions for social feed posting / dry-run preview.
pub fn draft_and_review_social_feed_post(
    gateway: &dyn RoleGateway,
    req: &SocialFeedDraftRequest,
    now_fn: impl Fn() -> i64,
) -> SocialFeedDraftOutcome {
    let mut audits = Vec::new();
    let exp_policy = gateway.policy_for_slot("social_feed.draft", Role::Express);
    let started_at = now_fn();
    let exp_call_id = format!("social-feed-express:{}:{started_at}", req.request_id);

    let timeout_i64 = i64::try_from(exp_policy.timeout_ms)
        .unwrap_or(15_000)
        .max(100);
    let ctx = CallContext {
        id: exp_call_id.clone(),
        deadline: started_at.saturating_add(timeout_i64),
    };
    let tone = req
        .persona
        .as_ref()
        .map(|p| p.tone.clone())
        .unwrap_or_else(|| "calm".into());
    let express_input = ExpressInput {
        act: "social_feed_post".into(),
        intent_kind: "social_feed_post".into(),
        presented: vec![format!("动态发布主题提示：{}", req.topic_hint)],
        presented_messages: Vec::new(),
        group_thread_context: Vec::new(),
        target_speaker_id: None,
        stance_hint: StanceHint::Normal,
        retry_guidance: None,
        facts: req.permitted_claims.clone(),
        audience_kind: "group".into(),
        current_group_name: None,
        shared_groups: Vec::new(),
        tone,
        current_local_time: req
            .persona
            .as_ref()
            .and_then(|p| p.local_time_label.clone()),
        persona: req.persona.clone(),
        speakers: Vec::new(),
        adversarial_flags: Vec::new(),
        cross_chat_context: Vec::new(),
        working_memory: Vec::new(),
        history: Vec::new(),
    };

    let exp_res = gateway
        .express_slot("social_feed.draft", &ctx, &express_input)
        .and_then(|r| {
            validate_express(&r.value)?;
            Ok(r)
        });
    let exp_end = now_fn();
    let draft_text = match exp_res {
        Ok(r) => {
            audits.push(CallAuditRecord {
                call_id: exp_call_id,
                turn: format!("social_feed:{}", req.request_id),
                attempt: 1,
                conversation: "social_feed:self".into(),
                role: Role::Express,
                provider_id: exp_policy.provider_id.clone(),
                model: exp_policy.model.clone(),
                input_watermark: 0,
                started_at,
                finished_at: exp_end,
                outcome_kind: "express_ok".into(),
                meta: r.meta,
                draft_id: Some(format!("social_feed:{}", req.request_id)),
                review_reason: None,
                config_summary_json: exp_policy.effective_config_summary().to_string(),
            });
            r.value.text.trim().to_owned()
        }
        Err(err) => {
            audits.push(CallAuditRecord {
                call_id: exp_call_id,
                turn: format!("social_feed:{}", req.request_id),
                attempt: 1,
                conversation: "social_feed:self".into(),
                role: Role::Express,
                provider_id: exp_policy.provider_id.clone(),
                model: exp_policy.model.clone(),
                input_watermark: 0,
                started_at,
                finished_at: exp_end,
                outcome_kind: err.outcome_kind().to_owned(),
                meta: CallMeta {
                    http_status: err.http_status(),
                    ..CallMeta::default()
                },
                draft_id: None,
                review_reason: None,
                config_summary_json: exp_policy.effective_config_summary().to_string(),
            });
            return SocialFeedDraftOutcome {
                draft: Err("express_failed"),
                audits,
            };
        }
    };

    let mut guard_sources = req.persona_guard_snippets.clone();
    if let Some(p) = &req.persona {
        guard_sources.extend(p.negative_canon.iter().cloned());
        guard_sources.extend(p.daily_texture.iter().cloned());
        guard_sources.extend(p.voice_cues.iter().cloned());
        guard_sources.extend(p.origin_memories.iter().cloned());
    }
    let guard_refs: Vec<&str> = guard_sources.iter().map(String::as_str).collect();
    if check_output_guards(&draft_text, &guard_refs, &[]).is_err() {
        return SocialFeedDraftOutcome {
            draft: Err("output_guard_blocked"),
            audits,
        };
    }

    let rev_start = now_fn();
    let (allowed, rev_audit) = review_proactive_draft_with_slot(
        gateway,
        Some("social_feed.review"),
        &format!("social_feed:{}", req.request_id),
        "social_feed:self",
        "group",
        &draft_text,
        req.permitted_claims.clone(),
        req.persona.as_ref(),
        &express_input.tone,
        0,
        rev_start,
        &now_fn,
    );
    audits.push(rev_audit);
    if !allowed {
        return SocialFeedDraftOutcome {
            draft: Err("review_blocked"),
            audits,
        };
    }
    SocialFeedDraftOutcome {
        draft: Ok(draft_text),
        audits,
    }
}
