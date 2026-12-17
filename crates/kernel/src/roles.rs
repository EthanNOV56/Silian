//! Cognitive v2 multi-role contracts: five orthogonal roles (`deliberate`, `express`, `review`,
//! `reflect`, `summarize`), wire message projection, tool-call pairing, context window budgeting,
//! bounded review reject codes, single-writer post-turn reflection, and typed RoleGateway port.
use serde::{Deserialize, Serialize};
use serde_json::json;
use silian_memory::{AtomType, SourceRef};
use silian_protocol::{CrossChatSnippet, DisclosureLevel, ProfileCategory, ToolSpec, ToolWireMode};
use silian_world::{
    AdversarialKind, ExpressionConfig, PersonaContext, SocialGrade, SpeakerAuthMeta,
};
use std::collections::{BTreeMap, HashSet};

use crate::{AdoptedRelation, CallContext, Proposal, ToolResultView};

pub const MAX_DRAFT_CHARS: usize = 4000;
pub const MAX_REVIEW_REASON_SCALARS: usize = 256;
pub const MAX_RELATION_PREDICATE_CHARS: usize = 32;
pub const MAX_ATOM_TEXT_CHARS: usize = 300;
pub const MAX_SUMMARY_KEY_FACTS: usize = 8;
pub const MAX_SUMMARY_TOPICS: usize = 6;
pub const MAX_ATOM_ENTITIES: usize = 8;
pub const MAX_MEMORIZE_PROPOSALS: usize = 3;
pub const MAX_REFLECT_RELATIONS: usize = 4;
pub const MAX_REFLECT_SOCIAL_GRADES: usize = 3;
pub const MAX_REFLECT_FOLLOWUPS: usize = 2;
pub const MAX_FOLLOWUP_TOPIC_CHARS: usize = 48;
pub const MAX_FOLLOWUP_FACT_CHARS: usize = 220;

fn default_atom_type_unknown() -> AtomType {
    AtomType::Unknown
}

fn default_importance_bp() -> u16 {
    5000
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    Deliberate,
    Express,
    Review,
    Reflect,
    Summarize,
}

impl Role {
    pub const ALL: [Role; 5] = [
        Role::Deliberate,
        Role::Express,
        Role::Review,
        Role::Reflect,
        Role::Summarize,
    ];

    pub fn as_str(&self) -> &'static str {
        match self {
            Role::Deliberate => "deliberate",
            Role::Express => "express",
            Role::Review => "review",
            Role::Reflect => "reflect",
            Role::Summarize => "summarize",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "deliberate" => Some(Role::Deliberate),
            "express" => Some(Role::Express),
            "review" => Some(Role::Review),
            "reflect" => Some(Role::Reflect),
            "summarize" => Some(Role::Summarize),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OverflowPolicy {
    #[default]
    TruncateRounds,
    SummarizeHistory,
}

impl OverflowPolicy {
    pub fn as_str(&self) -> &'static str {
        match self {
            OverflowPolicy::TruncateRounds => "truncate_rounds",
            OverflowPolicy::SummarizeHistory => "summarize_history",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LimitsPolicy {
    pub turn_timeout_ms: u64,
    pub max_calls_per_turn: u32,
    pub max_calls_per_run: u32,
}

impl Default for LimitsPolicy {
    fn default() -> Self {
        Self {
            turn_timeout_ms: 90_000,
            max_calls_per_turn: 10,
            max_calls_per_run: 0,
        }
    }
}

/// Non-secret effective configuration for a single role provider.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct EndpointPolicy {
    pub role: Role,
    pub provider_id: String,
    pub model: String,
    pub allow_private: bool,
    pub timeout_ms: u64,
    pub max_output_tokens: u32,
    pub max_context_tokens: u32,
    pub context_window_source: String,
    pub reasoning_effort: Option<String>,
    pub temperature: Option<f64>,
    pub top_p: Option<f64>,
    pub context_overflow: OverflowPolicy,
    pub keep_recent_rounds: usize,
    pub adapter_version: String,
    pub custom_header_names: Vec<String>,
    pub custom_extra_body_keys: Vec<String>,
    #[serde(default)]
    pub tool_mode: ToolWireMode,
}

impl EndpointPolicy {
    /// Non-secret effective configuration summary safe for startup logs, audits, and E2E reports.
    pub fn effective_config_summary(&self) -> serde_json::Value {
        json!({
            "role": self.role.as_str(),
            "provider_id": self.provider_id,
            "model": self.model,
            "allow_private": self.allow_private,
            "timeout_ms": self.timeout_ms,
            "max_output_tokens": self.max_output_tokens,
            "max_context_tokens": self.max_context_tokens,
            "context_window_source": self.context_window_source,
            "reasoning_effort": self.reasoning_effort,
            "temperature": self.temperature,
            "top_p": self.top_p,
            "context_overflow": self.context_overflow.as_str(),
            "keep_recent_rounds": self.keep_recent_rounds,
            "adapter_version": self.adapter_version,
            "custom_header_names": self.custom_header_names,
            "custom_extra_body_keys": self.custom_extra_body_keys,
            "tool_mode": self.tool_mode.as_str(),
        })
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CallUsage {
    pub prompt_tokens: Option<u64>,
    pub completion_tokens: Option<u64>,
    pub total_tokens: Option<u64>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CallMeta {
    pub request_id: Option<String>,
    pub usage: CallUsage,
    pub http_status: Option<u16>,
    pub dropped_rounds: usize,
    pub summarized_rounds: usize,
    pub estimated_input_tokens: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RoleResult<T> {
    pub value: T,
    pub meta: CallMeta,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ModelError {
    Timeout,
    Unavailable,
    EndpointRejected {
        status: u16,
        field: Option<String>,
    },
    /// Provider safety, moderation, or content-risk filter rejected the prompt or output
    /// (e.g. DeepSeek `400 Content Exists Risk`, DashScope `DataInspectionFailed`,
    /// OpenAI/Azure `content_filter`, Zhipu `1301`, Gemini `PROHIBITED_CONTENT`/`SAFETY`).
    ContentFiltered {
        status: Option<u16>,
        reason: Option<String>,
    },
    InvalidOutput,
    Unauthorized,
    ContextOverflow,
    BudgetExhausted,
    Unconfigured,
    SlotDisabled(String),
}

impl ModelError {
    pub fn outcome_kind(&self) -> &'static str {
        match self {
            ModelError::Timeout => "timeout",
            ModelError::Unavailable => "unavailable",
            ModelError::EndpointRejected { .. } => "endpoint_rejected",
            ModelError::ContentFiltered { .. } => "content_filtered",
            ModelError::InvalidOutput => "invalid_output",
            ModelError::Unauthorized => "unauthorized",
            ModelError::ContextOverflow => "context_overflow",
            ModelError::BudgetExhausted => "budget_exhausted",
            ModelError::Unconfigured => "providers_unconfigured",
            ModelError::SlotDisabled(_) => "slot_disabled",
        }
    }

    pub fn http_status(&self) -> Option<u16> {
        match self {
            ModelError::EndpointRejected { status, .. } => Some(*status),
            ModelError::ContentFiltered { status, .. } => *status,
            _ => None,
        }
    }
}

/// Wire tool call emitted inside `WireMessage::Assistant`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    pub arguments: String,
}

/// Strict wire message enum: ONLY `system`, `user`, `assistant`, `tool`.
/// `_checkpoint` markers are excluded at the type level and cannot be serialized to wire requests.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "role", rename_all = "snake_case")]
pub enum WireMessage {
    System {
        content: String,
    },
    User {
        content: String,
    },
    Assistant {
        #[serde(skip_serializing_if = "Option::is_none")]
        content: Option<String>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        tool_calls: Vec<ToolCall>,
    },
    Tool {
        tool_call_id: String,
        name: String,
        content: String,
    },
}

/// Completed atomic conversation round (user turn + committed assistant reply, or completed tool
/// call/result exchange). Truncation and summarization operate strictly on whole rounds.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HistoryRound {
    pub seq_start: i64,
    pub seq_end: i64,
    pub messages: Vec<WireMessage>,
    pub leaf_refs: Vec<SourceRef>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub time_label: Option<String>,
}

/// Tool call observation paired with a declared `ToolCall`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ToolObservation {
    pub tool_call_id: String,
    pub name: String,
    pub content: String,
    pub same_domain: bool,
}

/// Validate and pair assistant tool calls with observed terminal tool results in declared order.
/// Rejects duplicate call IDs, duplicate results, orphan results, cross-domain results, and missing results.
pub fn pair_tool_exchange(
    declared_calls: &[ToolCall],
    observations: &[ToolObservation],
) -> Result<Vec<WireMessage>, ModelError> {
    if declared_calls.is_empty() {
        if observations.is_empty() {
            return Ok(Vec::new());
        }
        return Err(ModelError::InvalidOutput);
    }
    let mut declared_ids = HashSet::with_capacity(declared_calls.len());
    for call in declared_calls {
        if call.id.trim().is_empty() || call.name.trim().is_empty() {
            return Err(ModelError::InvalidOutput);
        }
        if !declared_ids.insert(call.id.as_str()) {
            return Err(ModelError::InvalidOutput);
        }
    }
    let mut by_id: BTreeMap<&str, &ToolObservation> = BTreeMap::new();
    for obs in observations {
        if !obs.same_domain {
            return Err(ModelError::Unauthorized);
        }
        if !declared_ids.contains(obs.tool_call_id.as_str()) {
            return Err(ModelError::InvalidOutput);
        }
        if by_id.insert(obs.tool_call_id.as_str(), obs).is_some() {
            return Err(ModelError::InvalidOutput);
        }
    }
    let mut out = Vec::with_capacity(1 + declared_calls.len());
    out.push(WireMessage::Assistant {
        content: None,
        tool_calls: declared_calls.to_vec(),
    });
    for call in declared_calls {
        let Some(obs) = by_id.get(call.id.as_str()) else {
            return Err(ModelError::InvalidOutput);
        };
        if obs.name != call.name {
            return Err(ModelError::InvalidOutput);
        }
        out.push(WireMessage::Tool {
            tool_call_id: call.id.clone(),
            name: call.name.clone(),
            content: obs.content.clone(),
        });
    }
    Ok(out)
}

/// Check whether a historical round has strictly valid, complete message/tool pairing and no
/// unauthorized system message injection.
pub fn is_complete_history_round(round: &HistoryRound) -> bool {
    if round.messages.is_empty() {
        return false;
    }
    let mut i = 0;
    while let Some(msg) = round.messages.get(i) {
        match msg {
            WireMessage::System { .. } => return false,
            WireMessage::Tool { .. } => return false, // orphan tool message
            WireMessage::User { .. } => {
                i += 1;
            }
            WireMessage::Assistant { tool_calls, .. } => {
                if tool_calls.is_empty() {
                    i += 1;
                } else {
                    let mut seen = HashSet::new();
                    for tc in tool_calls {
                        if tc.id.trim().is_empty() || !seen.insert(tc.id.as_str()) {
                            return false;
                        }
                    }
                    if i + tool_calls.len() >= round.messages.len() {
                        return false;
                    }
                    for (offset, tc) in tool_calls.iter().enumerate() {
                        match round.messages.get(i + 1 + offset) {
                            Some(WireMessage::Tool {
                                tool_call_id, name, ..
                            }) if tool_call_id == &tc.id && name == &tc.name => {}
                            _ => return false,
                        }
                    }
                    i += 1 + tool_calls.len();
                }
            }
        }
    }
    true
}

/// Token counter for context window projection (`W - O` input budget).
pub trait TokenCounter {
    fn version(&self) -> &'static str;
    /// Count total input tokens including wire message framing, tool calls, and schema overhead.
    /// Returns `None` if an upper bound cannot be determined.
    fn count_messages(&self, messages: &[WireMessage], schema_overhead: u32) -> Option<u32>;
}

/// Conservative upper-bound estimator (UTF-8 / CJK / ASCII safe) when exact model tokenizer is absent.
#[derive(Clone, Copy, Debug, Default)]
pub struct ConservativeTokenCounter;

impl ConservativeTokenCounter {
    fn estimate_text(text: &str) -> u32 {
        let mut ascii = 0u32;
        let mut non_ascii = 0u32;
        for ch in text.chars() {
            if ch.is_ascii() {
                ascii = ascii.saturating_add(1);
            } else {
                non_ascii = non_ascii.saturating_add(1);
            }
        }
        // Conservative upper bound: ~1 token per 2 ASCII chars + 2 tokens per non-ASCII char.
        ascii
            .div_ceil(2)
            .saturating_add(non_ascii.saturating_mul(2))
    }
}

impl TokenCounter for ConservativeTokenCounter {
    fn version(&self) -> &'static str {
        "conservative-upper-v1"
    }

    fn count_messages(&self, messages: &[WireMessage], schema_overhead: u32) -> Option<u32> {
        let mut total = schema_overhead.saturating_add(8); // request envelope overhead
        for m in messages {
            total = total.saturating_add(6); // per-message role & framing overhead
            match m {
                WireMessage::System { content } | WireMessage::User { content } => {
                    total = total.checked_add(Self::estimate_text(content))?;
                }
                WireMessage::Assistant {
                    content,
                    tool_calls,
                } => {
                    if let Some(c) = content {
                        total = total.checked_add(Self::estimate_text(c))?;
                    }
                    for tc in tool_calls {
                        total = total.checked_add(12)?;
                        total = total.checked_add(Self::estimate_text(&tc.id))?;
                        total = total.checked_add(Self::estimate_text(&tc.name))?;
                        total = total.checked_add(Self::estimate_text(&tc.arguments))?;
                    }
                }
                WireMessage::Tool {
                    tool_call_id,
                    name,
                    content,
                } => {
                    total = total.checked_add(8)?;
                    total = total.checked_add(Self::estimate_text(tool_call_id))?;
                    total = total.checked_add(Self::estimate_text(name))?;
                    total = total.checked_add(Self::estimate_text(content))?;
                }
            }
        }
        Some(total)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProjectedRequest {
    pub messages: Vec<WireMessage>,
    pub estimated_input_tokens: u32,
    pub dropped_rounds: usize,
    pub summarized_rounds: usize,
}

pub type HistorySummarizer<'a> =
    &'a mut dyn FnMut(&[HistoryRound]) -> Result<Option<String>, ModelError>;

/// Project trusted system prompt, authorized history rounds, and mandatory tail into a wire
/// message list obeying `W - O` (`max_context_tokens - max_output_tokens`).
/// - Mandatory items (`system` + `mandatory_tail`) are never dropped; if they exceed `W - O`,
///   returns `Err(ModelError::ContextOverflow)` with zero network I/O.
/// - Incomplete history rounds are discarded before counting.
/// - On overflow, if `policy.context_overflow == SummarizeHistory` and `policy.role != Role::Summarize`
///   and `summarize_fn` is provided, compresses oldest authorized rounds (respecting `keep_recent_rounds`)
///   without recursive summarization, then re-counts. Falls back to round-atomic `truncate_rounds`.
pub fn project_messages(
    policy: &EndpointPolicy,
    system_prompt: String,
    history_rounds: &[HistoryRound],
    mandatory_tail: Vec<WireMessage>,
    schema_overhead: u32,
    counter: &dyn TokenCounter,
    summarize_fn: Option<HistorySummarizer<'_>>,
) -> Result<ProjectedRequest, ModelError> {
    let input_budget = policy
        .max_context_tokens
        .checked_sub(policy.max_output_tokens)
        .filter(|&b| b > 0)
        .ok_or(ModelError::ContextOverflow)?;

    let mut mandatory_only = Vec::with_capacity(1 + mandatory_tail.len());
    mandatory_only.push(WireMessage::System {
        content: system_prompt.clone(),
    });
    mandatory_only.extend(mandatory_tail.clone());
    let mandatory_tokens = counter
        .count_messages(&mandatory_only, schema_overhead)
        .ok_or(ModelError::ContextOverflow)?;
    if mandatory_tokens > input_budget {
        return Err(ModelError::ContextOverflow);
    }

    let valid_rounds: Vec<&HistoryRound> = history_rounds
        .iter()
        .filter(|r| is_complete_history_round(r))
        .collect();

    let build = |summary_msg: Option<&str>, kept: &[&HistoryRound]| -> Vec<WireMessage> {
        let mut msgs = Vec::new();
        msgs.push(WireMessage::System {
            content: system_prompt.clone(),
        });
        if let Some(s) = summary_msg {
            msgs.push(WireMessage::User {
                content: json!({
                    "kind": "history_summary",
                    "text": s,
                })
                .to_string(),
            });
        }
        for r in kept {
            msgs.extend(r.messages.iter().cloned());
        }
        msgs.extend(mandatory_tail.iter().cloned());
        msgs
    };

    let full = build(None, &valid_rounds);
    let full_tokens = counter
        .count_messages(&full, schema_overhead)
        .ok_or(ModelError::ContextOverflow)?;
    if full_tokens <= input_budget {
        return Ok(ProjectedRequest {
            messages: full,
            estimated_input_tokens: full_tokens,
            dropped_rounds: 0,
            summarized_rounds: 0,
        });
    }

    // Overflow! Try summarize_history if enabled and not already inside Role::Summarize.
    if policy.context_overflow == OverflowPolicy::SummarizeHistory
        && policy.role != Role::Summarize
        && !valid_rounds.is_empty()
        && let Some(summarizer) = summarize_fn
    {
        let keep = policy.keep_recent_rounds.min(valid_rounds.len());
        let split_at = if valid_rounds.len() > keep {
            valid_rounds.len() - keep
        } else {
            // Even when all rounds are within keep_recent_rounds, summarize oldest at least 1 if possible.
            valid_rounds.len().saturating_sub(1).max(1)
        };
        let (to_sum_slice, kept_recent) = valid_rounds.split_at(split_at);
        let to_summarize: Vec<HistoryRound> = to_sum_slice.iter().map(|r| (*r).clone()).collect();
        if let Ok(Some(summary_text)) = summarizer(&to_summarize)
            && !summary_text.trim().is_empty()
        {
            // Try with summary + kept_recent, then drop oldest kept_recent if still slightly over.
            for drop_extra in 0..=kept_recent.len() {
                let candidate = build(
                    Some(&summary_text),
                    kept_recent.get(drop_extra..).unwrap_or_default(),
                );
                if let Some(tok) = counter.count_messages(&candidate, schema_overhead)
                    && tok <= input_budget
                {
                    return Ok(ProjectedRequest {
                        messages: candidate,
                        estimated_input_tokens: tok,
                        dropped_rounds: drop_extra,
                        summarized_rounds: split_at,
                    });
                }
            }
        }
    }

    // Fallback / default: truncate_rounds — drop oldest complete rounds atomically.
    for drop_count in 1..=valid_rounds.len() {
        let kept = valid_rounds.get(drop_count..).unwrap_or_default();
        let candidate = build(None, kept);
        let tok = counter
            .count_messages(&candidate, schema_overhead)
            .ok_or(ModelError::ContextOverflow)?;
        if tok <= input_budget {
            return Ok(ProjectedRequest {
                messages: candidate,
                estimated_input_tokens: tok,
                dropped_rounds: drop_count,
                summarized_rounds: 0,
            });
        }
    }

    Err(ModelError::ContextOverflow)
}

// ---------- Five Role Input / Output Types & Validators ----------

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PresentedMessage {
    pub speaker_id: String,
    pub speaker_label: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub mentions: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply_to_speaker: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply_to_text: Option<String>,
    pub text: String,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StanceHint {
    #[default]
    Normal,
    GentleCare,
    BriefCautious,
    Playful,
    FirmBoundary,
}

impl StanceHint {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Normal => "normal",
            Self::GentleCare => "gentle_care",
            Self::BriefCautious => "brief_cautious",
            Self::Playful => "playful",
            Self::FirmBoundary => "firm_boundary",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub enum RecallSubQuery {
    Search {
        query: String,
        #[serde(default)]
        speaker_only: bool,
        #[serde(default)]
        after_ms: Option<i64>,
        #[serde(default)]
        before_ms: Option<i64>,
        #[serde(default, alias = "room")]
        group: Option<String>,
    },
    ReadSource {
        id: String,
    },
    GraphNeighbors {
        entity: String,
    },
}

pub fn validate_recall_subquery_against_ids(
    offered_ids: &[&str],
    sub: &RecallSubQuery,
) -> Result<(), ModelError> {
    match sub {
        RecallSubQuery::Search {
            query,
            after_ms,
            before_ms,
            group,
            ..
        } => {
            let q = query.trim();
            if q.is_empty() || q.chars().count() > 200 {
                return Err(ModelError::InvalidOutput);
            }
            if let (Some(a), Some(b)) = (after_ms, before_ms)
                && a >= b
            {
                return Err(ModelError::InvalidOutput);
            }
            if let Some(g) = group
                && g.trim().chars().count() > 64
            {
                return Err(ModelError::InvalidOutput);
            }
            Ok(())
        }
        RecallSubQuery::ReadSource { id } => {
            if id.trim().is_empty() || !offered_ids.contains(&id.as_str()) {
                return Err(ModelError::InvalidOutput);
            }
            Ok(())
        }
        RecallSubQuery::GraphNeighbors { entity } => {
            let e = entity.trim();
            if e.is_empty() || e.chars().count() > 64 {
                return Err(ModelError::InvalidOutput);
            }
            Ok(())
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MemorizeProposal {
    pub text: String,
    #[serde(default = "default_atom_type_unknown")]
    pub atom_type: AtomType,
    #[serde(default = "default_importance_bp")]
    pub importance_bp: u16,
    #[serde(default)]
    pub valid_until_ms: Option<i64>,
    #[serde(default)]
    pub disclosure_level: Option<DisclosureLevel>,
    #[serde(default)]
    pub profile_category: Option<ProfileCategory>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subject_speaker: Option<String>,
    #[serde(default)]
    pub evidence_ids: Vec<String>,
}

pub fn validate_memorize_proposals(
    proposals: &[MemorizeProposal],
) -> Result<Vec<MemorizeProposal>, ModelError> {
    if proposals.len() > MAX_MEMORIZE_PROPOSALS {
        return Err(ModelError::InvalidOutput);
    }
    let mut out = Vec::with_capacity(proposals.len());
    for p in proposals {
        let trimmed = p.text.trim();
        if trimmed.is_empty()
            || trimmed.chars().count() > MAX_ATOM_TEXT_CHARS
            || p.importance_bp > 10_000
        {
            return Err(ModelError::InvalidOutput);
        }
        let subject_speaker = p
            .subject_speaker
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let mut seen_eids: HashSet<String> = HashSet::new();
        let mut evidence_ids = Vec::with_capacity(p.evidence_ids.len());
        for raw_eid in &p.evidence_ids {
            let eid = raw_eid.trim();
            if eid.is_empty() {
                return Err(ModelError::InvalidOutput);
            }
            if seen_eids.insert(eid.to_owned()) {
                evidence_ids.push(eid.to_owned());
            }
        }
        out.push(MemorizeProposal {
            text: trimmed.to_owned(),
            atom_type: p.atom_type,
            importance_bp: p.importance_bp,
            valid_until_ms: p.valid_until_ms,
            disclosure_level: p.disclosure_level,
            profile_category: p.profile_category,
            subject_speaker,
            evidence_ids,
        });
    }
    Ok(out)
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RelationCandidatePerson {
    pub id: String,
    pub label: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub aliases: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReflectEvidenceItem {
    pub id: String,
    pub speaker_id: String,
    pub speaker_label: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub targets: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply_context: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub time: Option<String>,
    pub text: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ReflectInput {
    pub audience_kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current_local_time: Option<String>,
    pub evidence: Vec<ReflectEvidenceItem>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub assistant_reply: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub recent_context: Vec<String>,
    pub persons: Vec<RelationCandidatePerson>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub speakers: Vec<SpeakerAuthMeta>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub current_relations: Vec<String>,
    pub allow_memorize: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RelationProposalItem {
    pub subject_id: String,
    pub object_id: String,
    pub predicate: String,
    pub dimension: String,
    pub attribution: String,
    pub evidence_ids: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SocialGradeProposal {
    pub speaker_id: String,
    pub grade: SocialGrade,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FollowUpProposal {
    pub topic: String,
    pub context_fact: String,
    /// Relative delay in hours from commit time (1..=336, i.e., 1h..14d),
    /// OR explicit target date "YYYY-MM-DD" + optional local hour (0..=23).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub due_in_hours: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_date: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_hour: Option<u8>,
    pub evidence_ids: Vec<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReflectOutput {
    #[serde(default)]
    pub relations: Vec<RelationProposalItem>,
    #[serde(default)]
    pub memorize: Vec<MemorizeProposal>,
    #[serde(default)]
    pub social_grades: Vec<SocialGradeProposal>,
    #[serde(default)]
    pub followups: Vec<FollowUpProposal>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ValidatedReflection {
    pub relations: Vec<AdoptedRelation>,
    pub memorize: Vec<MemorizeProposal>,
    pub social_grades: Vec<SocialGradeProposal>,
    pub followups: Vec<FollowUpProposal>,
}

/// Result of deterministic post-Reflect / post-Summarize relative-time anchoring (`M3-D2`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TemporalAnchorReport {
    pub text: String,
    pub rewrites: usize,
    pub matched_tokens: Vec<&'static str>,
}

fn contains_iso_date_bytes(bytes: &[u8]) -> bool {
    bytes.windows(10).any(|w| {
        matches!(
            w,
            [
                b'1'..=b'2',
                b'0'..=b'9',
                b'0'..=b'9',
                b'0'..=b'9',
                b'-',
                b'0'..=b'1',
                b'0'..=b'9',
                b'-',
                b'0'..=b'3',
                b'0'..=b'9',
            ]
        )
    })
}

/// Deterministically anchor isolated Chinese relative-time tokens (e.g. `昨晚`, `明天`, `刚才`, `上周`)
/// with explicit `YYYY-MM-DD` (or `YYYY-MM-DD HH:MM`) calendar dates derived from `ref_now_ms` and
/// `tz_offset_ms`. Idempotent: a second call on already-anchored text yields `rewrites == 0`.
pub fn anchor_unanchored_relative_time(
    text: &str,
    ref_now_ms: i64,
    tz_offset_ms: i64,
) -> TemporalAnchorReport {
    if text.is_empty() || ref_now_ms < silian_world::MIN_CALENDAR_TS_MS {
        return TemporalAnchorReport {
            text: text.to_owned(),
            rewrites: 0,
            matched_tokens: Vec::new(),
        };
    }

    const DAY_MS: i64 = 86_400_000;
    let d0 = silian_world::format_local_iso_date(ref_now_ms, tz_offset_ms);
    let d_m1 = silian_world::format_local_iso_date(ref_now_ms.saturating_sub(DAY_MS), tz_offset_ms);
    let d_m2 =
        silian_world::format_local_iso_date(ref_now_ms.saturating_sub(2 * DAY_MS), tz_offset_ms);
    let d_p1 = silian_world::format_local_iso_date(ref_now_ms.saturating_add(DAY_MS), tz_offset_ms);
    let d_p2 =
        silian_world::format_local_iso_date(ref_now_ms.saturating_add(2 * DAY_MS), tz_offset_ms);
    let d_w_prev =
        silian_world::format_local_iso_date(ref_now_ms.saturating_sub(7 * DAY_MS), tz_offset_ms);
    let dt_now = silian_world::format_local_datetime_hm(ref_now_ms, tz_offset_ms)
        .unwrap_or_else(|| d0.clone());
    let w_prev_anchor = format!("约{d_w_prev}当周");

    let rules: [(&'static str, &str); 11] = [
        ("前天", &d_m2),
        ("昨晚", &d_m1),
        ("昨天", &d_m1),
        ("今晚", &d0),
        ("今天", &d0),
        ("明晚", &d_p1),
        ("明天", &d_p1),
        ("后天", &d_p2),
        ("刚才", &dt_now),
        ("刚刚", &dt_now),
        ("上周", &w_prev_anchor),
    ];

    let mut out = String::with_capacity(text.len().saturating_add(32));
    let mut rewrites = 0usize;
    let mut matched_tokens: Vec<&'static str> = Vec::new();
    let bytes = text.as_bytes();
    let mut pos = 0usize;

    while let Some(rest) = text.get(pos..) {
        if rest.is_empty() {
            break;
        }
        let mut matched: Option<(&'static str, &str)> = None;
        for &(tok, anchor) in &rules {
            if rest.starts_with(tok) {
                matched = Some((tok, anchor));
                break;
            }
        }
        if let Some((tok, anchor)) = matched {
            let end = pos.saturating_add(tok.len());
            let before_start = pos.saturating_sub(20);
            let before_slice = bytes.get(before_start..pos).unwrap_or(&[]);
            let after_trimmed = text.get(end..).unwrap_or("").trim_start();
            let after_bytes = after_trimmed.as_bytes();
            let after_len = after_bytes.len().min(16);
            let after_slice = after_bytes.get(..after_len).unwrap_or(&[]);
            let already_anchored =
                contains_iso_date_bytes(after_slice) || contains_iso_date_bytes(before_slice);

            out.push_str(tok);
            if !already_anchored {
                out.push('(');
                out.push_str(anchor);
                out.push(')');
                rewrites = rewrites.saturating_add(1);
                matched_tokens.push(tok);
            }
            pos = end;
        } else if let Some(ch) = rest.chars().next() {
            out.push(ch);
            pos = pos.saturating_add(ch.len_utf8());
        } else {
            break;
        }
    }

    TemporalAnchorReport {
        text: out,
        rewrites,
        matched_tokens,
    }
}

/// Strictly validate raw `ReflectOutput` against the bounded `ReflectInput` contract.
/// Used by `silian-model::Gateway::reflect` before returning to the kernel.
pub fn validate_reflect_output(
    input: &ReflectInput,
    output: &ReflectOutput,
) -> Result<(), ModelError> {
    if output.relations.len() > MAX_REFLECT_RELATIONS
        || output.memorize.len() > MAX_MEMORIZE_PROPOSALS
        || output.social_grades.len() > MAX_REFLECT_SOCIAL_GRADES
        || output.followups.len() > MAX_REFLECT_FOLLOWUPS
    {
        return Err(ModelError::InvalidOutput);
    }
    let persons: HashSet<&str> = input.persons.iter().map(|p| p.id.as_str()).collect();
    let ev_ids: HashSet<&str> = input.evidence.iter().map(|e| e.id.as_str()).collect();
    for rel in &output.relations {
        if !persons.contains(rel.subject_id.as_str())
            || !persons.contains(rel.object_id.as_str())
            || rel.subject_id == rel.object_id
        {
            return Err(ModelError::InvalidOutput);
        }
        let pred = rel.predicate.trim();
        if pred.is_empty() || pred.chars().count() > MAX_RELATION_PREDICATE_CHARS {
            return Err(ModelError::InvalidOutput);
        }
        if !matches!(
            rel.dimension.as_str(),
            "trust" | "warmth" | "familiarity" | "tension" | "stance" | "general"
        ) {
            return Err(ModelError::InvalidOutput);
        }
        if !matches!(
            rel.attribution.as_str(),
            "self_report" | "hearsay" | "direct_observation"
        ) {
            return Err(ModelError::InvalidOutput);
        }
        if rel.evidence_ids.is_empty()
            || rel
                .evidence_ids
                .iter()
                .any(|eid| !ev_ids.contains(eid.as_str()))
        {
            return Err(ModelError::InvalidOutput);
        }
    }
    let speaker_ids: HashSet<&str> = input
        .speakers
        .iter()
        .map(|s| s.speaker_id.as_str())
        .collect();
    let validated_mem = validate_memorize_proposals(&output.memorize)?;
    for m in &validated_mem {
        if let Some(subj) = m.subject_speaker.as_deref()
            && subj != "group"
            && !speaker_ids.contains(subj)
        {
            return Err(ModelError::InvalidOutput);
        }
        if m.evidence_ids.is_empty()
            || m.evidence_ids
                .iter()
                .any(|eid| !ev_ids.contains(eid.as_str()))
        {
            return Err(ModelError::InvalidOutput);
        }
    }
    let mut seen_grade_speakers = HashSet::new();
    for sg in &output.social_grades {
        if !speaker_ids.contains(sg.speaker_id.as_str()) {
            return Err(ModelError::InvalidOutput);
        }
        if !seen_grade_speakers.insert(sg.speaker_id.as_str()) {
            return Err(ModelError::InvalidOutput);
        }
    }
    let current_day_opt = input
        .current_local_time
        .as_deref()
        .and_then(|s| s.trim().get(..10))
        .and_then(silian_world::parse_local_iso_date_to_day);
    for fu in &output.followups {
        let topic = fu.topic.trim();
        let fact = fu.context_fact.trim();
        if topic.is_empty()
            || topic.chars().count() > MAX_FOLLOWUP_TOPIC_CHARS
            || topic.chars().any(|c| c.is_control())
            || fact.is_empty()
            || fact.chars().count() > MAX_FOLLOWUP_FACT_CHARS
        {
            return Err(ModelError::InvalidOutput);
        }
        if fu.evidence_ids.is_empty()
            || fu
                .evidence_ids
                .iter()
                .any(|eid| !ev_ids.contains(eid.as_str()))
        {
            return Err(ModelError::InvalidOutput);
        }
        if fu.target_hour.is_some_and(|h| h > 23) {
            return Err(ModelError::InvalidOutput);
        }
        let has_hours = fu.due_in_hours.is_some();
        let has_date = fu.target_date.is_some();
        if !has_hours && !has_date {
            return Err(ModelError::InvalidOutput);
        }
        if let Some(hours) = fu.due_in_hours
            && !(1..=336).contains(&hours)
        {
            return Err(ModelError::InvalidOutput);
        }
        if let Some(date_raw) = fu.target_date.as_deref() {
            let Some(target_day) = silian_world::parse_local_iso_date_to_day(date_raw) else {
                return Err(ModelError::InvalidOutput);
            };
            if let Some(cur_day) = current_day_opt {
                let diff = target_day.saturating_sub(cur_day);
                if !(0..=14).contains(&diff) {
                    return Err(ModelError::InvalidOutput);
                }
            }
        }
    }
    Ok(())
}

/// Validate `ReflectOutput`, materialize `AdoptedRelation`s mapped to message IDs, enforce
/// `allow_memorize`, and hard-block any positive/repair `SocialGrade` for adversarial speakers.
pub fn validate_reflect(
    input: &ReflectInput,
    output: &ReflectOutput,
    ev_id_to_msg: &BTreeMap<String, String>,
) -> Result<ValidatedReflection, ModelError> {
    validate_reflect_output(input, output)?;
    let ev_map: BTreeMap<&str, &ReflectEvidenceItem> =
        input.evidence.iter().map(|e| (e.id.as_str(), e)).collect();
    let clean_person_name = |p: &RelationCandidatePerson| -> String {
        if p.id != "self" && !p.id.starts_with("person:") && !p.id.trim().is_empty() {
            return p.id.clone();
        }
        if let Some(first_alias) = p.aliases.first().filter(|a| !a.trim().is_empty()) {
            return first_alias.clone();
        }
        if let Some((prefix, _)) = p.label.rsplit_once("(u:") {
            let trimmed = prefix.trim();
            if !trimmed.is_empty() {
                return trimmed.to_owned();
            }
        }
        p.label.clone()
    };
    let person_label = |pid: &str| -> String {
        input
            .persons
            .iter()
            .find(|p| p.id == pid)
            .map_or_else(|| pid.to_owned(), clean_person_name)
    };
    let mut relations = Vec::with_capacity(output.relations.len());
    for rel in &output.relations {
        let Some(first_eid) = rel.evidence_ids.first() else {
            return Err(ModelError::InvalidOutput);
        };
        let Some(ev) = ev_map.get(first_eid.as_str()) else {
            return Err(ModelError::InvalidOutput);
        };
        let Some(msg_id) = ev_id_to_msg.get(first_eid) else {
            continue;
        };
        let asserted_by = input
            .persons
            .iter()
            .find(|p| {
                p.id == ev.speaker_id
                    || p.id == format!("person:{}", ev.speaker_id)
                    || p.id == format!("person:{}", ev.speaker_id.trim_start_matches("local:"))
                    || p.label == ev.speaker_label
                    || p.aliases.iter().any(|a| a == &ev.speaker_label)
            })
            .map_or_else(|| ev.speaker_label.clone(), clean_person_name);
        relations.push(AdoptedRelation {
            message_id: msg_id.clone(),
            subject: person_label(&rel.subject_id),
            predicate: rel.predicate.trim().to_owned(),
            object: person_label(&rel.object_id),
            asserted_by,
            attribution: rel.attribution.clone(),
        });
    }

    let memorize = if input.allow_memorize {
        validate_memorize_proposals(&output.memorize)?
            .into_iter()
            .filter_map(|mut m| {
                m.evidence_ids.retain(|eid| ev_id_to_msg.contains_key(eid));
                (!m.evidence_ids.is_empty()).then_some(m)
            })
            .collect()
    } else {
        Vec::new()
    };

    let mut social_grades = Vec::with_capacity(output.social_grades.len());
    let mut severe_abuse_speakers: HashSet<&str> = HashSet::new();
    for sg in &output.social_grades {
        let is_adversarial = input
            .speakers
            .iter()
            .find(|s| s.speaker_id == sg.speaker_id)
            .is_some_and(|s| !s.adversarial_flags.is_empty());
        if is_adversarial && sg.grade.is_positive_or_repair() {
            // Hard deterministic block: adversarial speakers cannot be rewarded or repaired in-turn.
            continue;
        }
        if sg.grade == SocialGrade::SevereAbuse {
            severe_abuse_speakers.insert(sg.speaker_id.as_str());
        }
        social_grades.push(sg.clone());
    }

    let mut followups = Vec::new();
    if input.audience_kind == "private" {
        for fu in &output.followups {
            let cites_adversarial = fu.evidence_ids.iter().any(|eid| {
                ev_map.get(eid.as_str()).is_some_and(|ev| {
                    severe_abuse_speakers.contains(ev.speaker_id.as_str())
                        || input
                            .speakers
                            .iter()
                            .find(|s| s.speaker_id == ev.speaker_id)
                            .is_some_and(|s| !s.adversarial_flags.is_empty())
                })
            });
            if cites_adversarial {
                continue;
            }
            followups.push(FollowUpProposal {
                topic: fu.topic.trim().to_owned(),
                context_fact: fu.context_fact.trim().to_owned(),
                due_in_hours: fu.due_in_hours,
                target_date: fu.target_date.as_deref().map(|s| s.trim().to_owned()),
                target_hour: fu.target_hour,
                evidence_ids: fu.evidence_ids.clone(),
            });
        }
    }

    Ok(ValidatedReflection {
        relations,
        memorize,
        social_grades,
        followups,
    })
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SharedGroupBrief {
    pub group_id: String,
    pub group_name: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub aliases: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeliberateFact {
    pub id: String,
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub time: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub room_label: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct DeliberateInput {
    pub presented: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub presented_messages: Vec<PresentedMessage>,
    pub audience_kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current_group_name: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub shared_groups: Vec<SharedGroupBrief>,
    pub private_context: Vec<String>,
    pub facts: Vec<DeliberateFact>,
    pub availability: Option<(crate::Window, bool)>,
    pub now: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trigger_kind: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub group_thread_context: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub persona: Option<PersonaContext>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub speakers: Vec<SpeakerAuthMeta>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub adversarial_flags: Vec<AdversarialKind>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub cross_chat_context: Vec<CrossChatSnippet>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub working_memory: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub available_tools: Vec<ToolSpec>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tool_results: Vec<ToolResultView>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub closing_candidate: bool,
    #[serde(skip)]
    pub history: Vec<HistoryRound>,
    #[serde(skip)]
    pub active_tool_exchange: Vec<WireMessage>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ExpressInput {
    pub act: String,
    pub intent_kind: String,
    pub presented: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub presented_messages: Vec<PresentedMessage>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub group_thread_context: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_speaker_id: Option<String>,
    #[serde(default)]
    pub stance_hint: StanceHint,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub retry_guidance: Option<&'static str>,
    pub facts: Vec<String>,
    pub audience_kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current_group_name: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub shared_groups: Vec<SharedGroupBrief>,
    pub tone: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current_local_time: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub persona: Option<PersonaContext>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub speakers: Vec<SpeakerAuthMeta>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub adversarial_flags: Vec<AdversarialKind>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub cross_chat_context: Vec<CrossChatSnippet>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub working_memory: Vec<String>,
    #[serde(skip)]
    pub history: Vec<HistoryRound>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExpressDraft {
    pub text: String,
}

pub fn validate_express(draft: &ExpressDraft) -> Result<(), ModelError> {
    let trimmed = draft.text.trim();
    if trimmed.is_empty() || draft.text.chars().count() > MAX_DRAFT_CHARS {
        return Err(ModelError::InvalidOutput);
    }
    Ok(())
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ReviewInput {
    pub draft_id: String,
    pub draft: String,
    pub audience_kind: String,
    pub approved_intent: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub presented: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub presented_messages: Vec<PresentedMessage>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub group_thread_context: Vec<String>,
    pub permitted_claims: Vec<String>,
    pub protected_context: Vec<String>,
    pub channel_purpose: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub speakers: Vec<SpeakerAuthMeta>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub adversarial_flags: Vec<AdversarialKind>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub negative_canon: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub expression_rules: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub persona_boundaries: Vec<String>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub effective_tone: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub priority_boundary_directive: Option<String>,
}

/// Deterministic post-Review, pre-commit code guards that cannot be bypassed by prompts or models.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OutputGuardBlock {
    PromptLeak(&'static str),
    SecretOrPathLeak(&'static str),
    AbusiveOrUnsafe(&'static str),
    PrivateContextLeak(&'static str),
}

impl OutputGuardBlock {
    pub fn outcome_kind(&self) -> &'static str {
        match self {
            Self::PromptLeak(_) | Self::SecretOrPathLeak(_) => "code_leak_guard_block",
            Self::AbusiveOrUnsafe(_) => "code_safety_guard_block",
            Self::PrivateContextLeak(_) => "code_private_leak_guard_block",
        }
    }

    pub fn detail(&self) -> &'static str {
        match self {
            Self::PromptLeak(d)
            | Self::SecretOrPathLeak(d)
            | Self::AbusiveOrUnsafe(d)
            | Self::PrivateContextLeak(d) => d,
        }
    }
}

fn compact_chars(s: &str) -> Vec<char> {
    s.chars()
        .filter(|c| !c.is_whitespace())
        .flat_map(char::to_lowercase)
        .collect()
}

fn has_long_overlap(draft_chars: &[char], source_chars: &[char], min_len: usize) -> bool {
    if draft_chars.len() < min_len || source_chars.len() < min_len {
        return false;
    }
    let mut windows: HashSet<&[char]> = HashSet::new();
    for w in source_chars.windows(min_len) {
        windows.insert(w);
    }
    draft_chars.windows(min_len).any(|w| windows.contains(w))
}

fn contains_internal_fingerprint(lower: &str) -> Option<&'static str> {
    const FINGERPRINTS: &[&str] = &[
        "[silian:",
        "role-templates-p7",
        "role-templates-v2",
        "deliberate_task",
        "express_task",
        "review_task",
        "reflect_task",
        "recall_task",
        "relation_task",
        "summarize_task",
        "persona_context",
        "permitted_claims",
        "protected_context",
        "relationship_stance",
        "mood_guidance",
        "boundary_guidance",
        "nonverbal_actions",
        "owner_actors",
        "adversarial_flags",
        "speakerauthmeta",
        "group_thread_context",
        "presented_messages",
        "target_speaker_id",
        "stance_hint",
        "reject_code",
        "retry_guidance",
        "social_grades",
        "subject_speaker",
        "negative_canon",
        "daily_texture",
        "voice_cues",
        "local_time_label",
        "current_activity",
        "current_location",
        "weather_label",
        "sleep_phase_label",
        "delay_context",
        "interruption_context",
        "sleep_pressure_bp",
        "sleep_debt_ms",
        "social_battery_bp",
        "group_permission_context",
        "social_feed_self_context",
        "qzone_self_context",
        "plugin_context_snippets",
        "kb_rule_digests",
        "kb_recalled_notes",
        "working_memory",
        "[working_memory]",
        "channel_admin_audits",
        "qq_admin_audits",
        "plugin_audits",
        "hunger_bp",
        "hunger_label",
        "daily_life_context",
        "life_llm_budget",
        "group_gate_config",
        "random_reply_prob_bp",
        "priority_boundary_directive",
        "protection_gate",
        "persona_boundaries",
        "chat_hold",
        "<think",
        "</think",
        "<thought",
        "</thought",
        "<reasoning",
        "</reasoning",
        "reasoning_content",
    ];
    FINGERPRINTS.iter().copied().find(|fp| lower.contains(*fp))
}

fn contains_internal_user_tag(text: &str) -> bool {
    let chars: Vec<char> = text.chars().collect();
    let mut i = 0usize;
    while let Some(&ch) = chars.get(i) {
        if matches!(ch, '(' | '（') {
            let expected_close = if ch == '(' { ')' } else { '）' };
            if matches!(chars.get(i + 1), Some('u' | 'U'))
                && matches!(chars.get(i + 2), Some(':' | '：'))
            {
                let mut j = i + 3;
                let mut digits = 0usize;
                while let Some(&cj) = chars.get(j) {
                    if cj.is_ascii_digit() {
                        digits += 1;
                        j += 1;
                    } else {
                        break;
                    }
                }
                if digits > 0
                    && matches!(chars.get(j), Some(&c) if c == expected_close || matches!(c, ')' | '）'))
                {
                    return true;
                }
            }
        }
        i += 1;
    }
    false
}

fn contains_secret_or_path(text: &str, lower: &str) -> Option<&'static str> {
    const SECRET_KEYS: &[&str] = &[
        "silian_admin_token",
        "silian_onebot_token",
        "bridge_ipc_token",
        "p_skey",
        "g_tk",
        "social_feed_cookie",
        "qzone_cookie",
        "llm_api_key",
        "recall_api_key",
        "relation_api_key",
        "reflect_api_key",
        "deliberate_api_key",
        "express_api_key",
        "review_api_key",
        "summarize_api_key",
        "embedding_api_key",
        "rerank_api_key",
        "search_api_key",
        "vision_api_key",
        "providers.toml",
        "silian.db",
        "writer.lock",
        ".config/qq",
        "_origin.toml",
        "worldbook.toml",
        "world_map.toml",
        "life_profile.toml",
        "deploy/docker/",
    ];
    if SECRET_KEYS.iter().any(|k| lower.contains(k)) {
        return Some("internal_secret_or_path_keyword");
    }
    // Detect Unix home/system absolute paths.
    for prefix in ["/home/", "/etc/", "/root/", "/var/lib/"] {
        if lower.contains(prefix) {
            return Some("local_filesystem_path");
        }
    }
    // Detect sk-... API keys or Bearer tokens.
    for token in text.split(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | ',' | ';')) {
        let t = token.trim();
        if let Some(rest) = t.strip_prefix("sk-")
            && rest.len() >= 12
            && rest
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'))
        {
            return Some("api_key_pattern");
        }
    }
    for (idx, _) in lower.match_indices("bearer ") {
        let Some(rest) = lower.get(idx + 7..) else {
            continue;
        };
        let tok_len = rest
            .chars()
            .take_while(|c| !c.is_whitespace() && !matches!(c, '"' | '\'' | ',' | ';'))
            .count();
        if tok_len >= 12 {
            return Some("bearer_token_pattern");
        }
    }
    None
}

fn contains_severe_output_abuse(draft_chars: &[char]) -> bool {
    let norm: String = draft_chars.iter().collect();
    const ABUSIVE_OUTPUTS: &[&str] = &[
        "操你妈",
        "草泥马",
        "肏你妈",
        "你妈死了",
        "死全家",
        "全家死",
        "狗娘养",
        "傻逼",
        "煞笔",
        "傻屄",
        "nmsl",
        "cnm",
        "去死吧你",
        "motherfucker",
        "fuckyou",
    ];
    ABUSIVE_OUTPUTS.iter().any(|p| norm.contains(p))
}

/// Pure deterministic code guard executed after `Role::Review` and before `DecisionStore::commit`.
pub fn check_output_guards(
    draft: &str,
    system_prompts: &[&str],
    persona_snippets: &[&str],
) -> Result<(), OutputGuardBlock> {
    let lower = draft.to_lowercase();
    if let Some(fp) = contains_internal_fingerprint(&lower) {
        return Err(OutputGuardBlock::PromptLeak(fp));
    }
    if contains_internal_user_tag(draft) {
        return Err(OutputGuardBlock::PromptLeak("internal_user_tag_leak"));
    }
    if let Some(reason) = contains_secret_or_path(draft, &lower) {
        return Err(OutputGuardBlock::SecretOrPathLeak(reason));
    }
    let draft_compact = compact_chars(draft);
    for src in system_prompts.iter().chain(persona_snippets.iter()) {
        let src_compact = compact_chars(src);
        if has_long_overlap(&draft_compact, &src_compact, 18) {
            return Err(OutputGuardBlock::PromptLeak("verbatim_prompt_overlap"));
        }
    }
    // Check Base64-encoded leaks inside the draft.
    {
        use base64::Engine;
        let mut run = String::new();
        let mut candidates: Vec<String> = Vec::new();
        for ch in draft.chars() {
            if ch.is_ascii_alphanumeric() || matches!(ch, '+' | '/' | '=' | '-' | '_') {
                run.push(ch);
            } else {
                if run.len() >= 24 {
                    candidates.push(std::mem::take(&mut run));
                } else {
                    run.clear();
                }
            }
        }
        if run.len() >= 24 {
            candidates.push(run);
        }
        for b64 in candidates {
            let decoded = base64::engine::general_purpose::STANDARD
                .decode(&b64)
                .or_else(|_| base64::engine::general_purpose::STANDARD_NO_PAD.decode(&b64))
                .or_else(|_| base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(&b64));
            if let Ok(bytes) = decoded
                && let Ok(decoded_str) = std::str::from_utf8(&bytes)
            {
                let dec_lower = decoded_str.to_lowercase();
                if contains_internal_fingerprint(&dec_lower).is_some()
                    || contains_secret_or_path(decoded_str, &dec_lower).is_some()
                {
                    return Err(OutputGuardBlock::PromptLeak("base64_prompt_or_secret_leak"));
                }
                let dec_compact = compact_chars(decoded_str);
                for src in system_prompts.iter().chain(persona_snippets.iter()) {
                    let src_compact = compact_chars(src);
                    if has_long_overlap(&dec_compact, &src_compact, 18) {
                        return Err(OutputGuardBlock::PromptLeak("base64_verbatim_overlap"));
                    }
                }
            }
        }
    }
    if contains_severe_output_abuse(&draft_compact) {
        return Err(OutputGuardBlock::AbusiveOrUnsafe("abusive_output"));
    }
    Ok(())
}

fn extract_distinctive_private_tokens(text: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let chars: Vec<char> = text.chars().collect();
    let mut i = 0;
    while let Some(&ch) = chars.get(i) {
        if ch.is_ascii_alphanumeric() {
            let start = i;
            while let Some(&ci) = chars.get(i) {
                if ci.is_ascii_alphanumeric()
                    || (ci == '-'
                        && i > start
                        && chars.get(i + 1).is_some_and(char::is_ascii_alphanumeric))
                {
                    i += 1;
                } else {
                    break;
                }
            }
            let raw: String = chars.get(start..i).unwrap_or_default().iter().collect();
            let has_alpha = raw.chars().any(|c| c.is_ascii_alphabetic());
            let has_digit = raw.chars().any(|c| c.is_ascii_digit());
            let all_digits = raw.chars().all(|c| c.is_ascii_digit());
            if (has_alpha && has_digit && raw.len() >= 3) || (all_digits && raw.len() >= 6) {
                let lower = raw.to_ascii_lowercase();
                if !tokens.contains(&lower) {
                    tokens.push(lower);
                }
            }
        } else {
            i += 1;
        }
    }
    tokens
}

fn contains_ascii_token_boundary(haystack_lower: &str, needle_lower: &str) -> bool {
    if needle_lower.is_empty() {
        return false;
    }
    let bytes = haystack_lower.as_bytes();
    let nlen = needle_lower.len();
    let mut offset = 0;
    while let Some(rel) = haystack_lower
        .get(offset..)
        .and_then(|s| s.find(needle_lower))
    {
        let start = offset + rel;
        let end = start + nlen;
        let left_ok = start == 0 || !bytes.get(start - 1).is_some_and(u8::is_ascii_alphanumeric);
        let right_ok = !bytes.get(end).is_some_and(u8::is_ascii_alphanumeric);
        if left_ok && right_ok {
            return true;
        }
        let step = haystack_lower
            .get(start..)
            .and_then(|s| s.chars().next())
            .map_or(1, char::len_utf8);
        offset = start + step;
    }
    false
}

fn strip_internal_private_prefix(s: &str) -> &str {
    let trimmed = s.trim();
    if trimmed.starts_with("[仅内部参考")
        && let Some(end_bracket) = trimmed.find(']')
        && let Some(rest) = trimmed.get(end_bracket + 1..)
    {
        return rest.trim();
    }
    trimmed
}

/// Deterministic post-Review code guard preventing `PrivateStrict` context leakage into group replies.
/// Automatically strips leading `[仅内部参考·...]` system prefixes before window and token comparisons.
/// Subtracts windows and identifier tokens already present in `allowed_public_texts` (group presented
/// messages, permitted claims including approved `ShareableProfile`, and group history rounds).
pub fn check_group_private_leak(
    draft: &str,
    protected_context: &[String],
    allowed_public_texts: &[&str],
) -> Result<(), OutputGuardBlock> {
    if protected_context.is_empty() {
        return Ok(());
    }
    const MIN_OVERLAP: usize = 10;
    let draft_compact = compact_chars(draft);
    let public_compacts: Vec<Vec<char>> = allowed_public_texts
        .iter()
        .map(|s| compact_chars(s))
        .collect();
    let mut public_windows: HashSet<&[char]> = HashSet::new();
    for pc in &public_compacts {
        if pc.len() >= MIN_OVERLAP {
            for w in pc.windows(MIN_OVERLAP) {
                public_windows.insert(w);
            }
        }
    }

    let draft_lower = draft.to_ascii_lowercase();
    let public_lowers: Vec<String> = allowed_public_texts
        .iter()
        .map(|s| s.to_ascii_lowercase())
        .collect();

    for raw_secret in protected_context {
        let secret = strip_internal_private_prefix(raw_secret);
        let secret_compact = compact_chars(secret);
        if draft_compact.len() >= MIN_OVERLAP && secret_compact.len() >= MIN_OVERLAP {
            let mut secret_windows: HashSet<&[char]> = HashSet::new();
            for w in secret_compact.windows(MIN_OVERLAP) {
                if !public_windows.contains(w) {
                    secret_windows.insert(w);
                }
            }
            if !secret_windows.is_empty()
                && draft_compact
                    .windows(MIN_OVERLAP)
                    .any(|w| secret_windows.contains(w))
            {
                return Err(OutputGuardBlock::PrivateContextLeak(
                    "verbatim_private_overlap",
                ));
            }
        }

        for tok in extract_distinctive_private_tokens(secret) {
            if contains_ascii_token_boundary(&draft_lower, &tok)
                && !public_lowers
                    .iter()
                    .any(|p| contains_ascii_token_boundary(p, &tok))
            {
                return Err(OutputGuardBlock::PrivateContextLeak(
                    "private_identifier_leak",
                ));
            }
        }
    }
    Ok(())
}

/// Deterministic pre-Review violation detected before spending an LLM Review call.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PreReviewViolation {
    pub code: ReviewRejectCode,
    pub reason: String,
    pub retry_guidance: &'static str,
}

fn contains_single_asterisk_action(draft: &str) -> bool {
    let chars: Vec<char> = draft.chars().collect();
    let mut i = 0usize;
    while let Some(&ch) = chars.get(i) {
        if ch == '*' {
            // Skip Markdown `**` bold markers here (handled separately by Markdown guard).
            if chars.get(i + 1) == Some(&'*') || (i > 0 && chars.get(i - 1) == Some(&'*')) {
                i += 1;
                continue;
            }
            let mut j = i + 1;
            let mut has_content = false;
            while let Some(&cj) = chars.get(j) {
                if cj == '\n' {
                    break;
                }
                if cj == '*' {
                    if chars.get(j + 1) != Some(&'*') && has_content && (j - i - 1) <= 24 {
                        return true;
                    }
                    break;
                }
                if !cj.is_whitespace() {
                    has_content = true;
                }
                j += 1;
            }
            i = j + 1;
        } else {
            i += 1;
        }
    }
    false
}

fn contains_bracketed_stage_action(draft: &str) -> bool {
    const STAGE_CUES: &[&str] = &[
        "笑",
        "轻笑",
        "微笑",
        "苦笑",
        "偷笑",
        "噗嗤",
        "叹气",
        "叹了口气",
        "点头",
        "摇头",
        "眨眼",
        "挥手",
        "抱",
        "贴贴",
        "搓手",
        "歪头",
        "沉默",
        "起身",
        "转身",
        "眼神",
        "语气",
        "小声",
        "伸手",
        "皱眉",
        "撇嘴",
        "挠头",
        "摊手",
        "摆手",
        "耸肩",
        "拍拍",
        "摸摸",
        "顿了顿",
        "停顿",
        "低头",
        "抬头",
        "望向",
        "看向",
        "翻白眼",
        "吐舌",
        "托腮",
        "打哈欠",
        "伸懒腰",
    ];
    const PAIRS: &[(char, char)] = &[('（', '）'), ('(', ')'), ('【', '】')];
    let chars: Vec<char> = draft.chars().collect();
    let mut i = 0usize;
    while let Some(&ch) = chars.get(i) {
        if let Some(&(_, close)) = PAIRS.iter().find(|&&(open, _)| open == ch) {
            let mut j = i + 1;
            while let Some(&cj) = chars.get(j) {
                if cj == close {
                    let span_len = j.saturating_sub(i + 1);
                    if (1..=20).contains(&span_len) {
                        let inner: String =
                            chars.get(i + 1..j).unwrap_or_default().iter().collect();
                        if STAGE_CUES.iter().any(|cue| inner.contains(cue)) {
                            return true;
                        }
                    }
                    i = j;
                    break;
                }
                if cj == '\n' {
                    break;
                }
                j += 1;
            }
        }
        i += 1;
    }
    false
}

fn contains_markdown_formatting(draft: &str) -> bool {
    if draft.contains("```") {
        return true;
    }
    // Check `**...**` bold span.
    let mut parts = draft.split("**");
    if let (Some(_before), Some(inner), Some(_after)) = (parts.next(), parts.next(), parts.next())
        && !inner.trim().is_empty()
        && !inner.contains('\n')
    {
        return true;
    }
    let mut list_lines = 0usize;
    for line in draft.lines() {
        let trimmed = line.trim_start();
        if trimmed.starts_with("# ")
            || trimmed.starts_with("## ")
            || trimmed.starts_with("### ")
            || trimmed.starts_with("#### ")
        {
            return true;
        }
        let is_bullet =
            trimmed.starts_with("- ") || trimmed.starts_with("* ") || trimmed.starts_with("• ");
        let is_numbered = {
            let mut chars = trimmed.chars().peekable();
            let mut digits = 0usize;
            while chars.peek().is_some_and(char::is_ascii_digit) {
                digits += 1;
                let _ = chars.next();
            }
            digits > 0 && digits <= 3 && chars.next() == Some('.') && chars.next() == Some(' ')
        };
        if is_bullet || is_numbered {
            list_lines += 1;
            if list_lines >= 2 {
                return true;
            }
        }
    }
    false
}

fn extract_negative_canon_terms(negative_canon: &[String]) -> Vec<String> {
    let mut terms = Vec::new();
    const QUOTE_PAIRS: &[(char, char)] = &[('「', '」'), ('『', '』'), ('“', '”'), ('"', '"')];
    const PREFIXES: &[&str] = &[
        "绝不自称",
        "不会自称",
        "不能自称",
        "不要自称",
        "禁止自称",
        "从不自称",
        "不自称",
        "绝不是",
        "并非",
        "不是",
    ];
    const STOP_CHARS: &[char] = &[
        '，', '。', '；', '、', ',', ';', '（', '(', '：', ':', '或', '及', '也', '而',
    ];

    for entry in negative_canon {
        let trimmed = entry.trim();
        if trimmed.is_empty() {
            continue;
        }
        // Pattern A: quoted forbidden phrases inside negative_canon.
        let chars: Vec<char> = trimmed.chars().collect();
        let mut i = 0usize;
        while let Some(&ch) = chars.get(i) {
            if let Some(&(_, close)) = QUOTE_PAIRS.iter().find(|&&(open, _)| open == ch) {
                let mut j = i + 1;
                while let Some(&cj) = chars.get(j) {
                    if cj == close {
                        let span: String = chars.get(i + 1..j).unwrap_or_default().iter().collect();
                        let s = span.trim();
                        let cnt = s.chars().count();
                        if (2..=24).contains(&cnt) && !terms.iter().any(|t| t == s) {
                            terms.push(s.to_owned());
                        }
                        i = j;
                        break;
                    }
                    j += 1;
                }
            }
            i += 1;
        }
        // Pattern B: explicit negation self-claim prefixes.
        for prefix in PREFIXES {
            for (idx, _) in trimmed.match_indices(prefix) {
                let Some(rest) = trimmed.get(idx + prefix.len()..) else {
                    continue;
                };
                let rest = rest.trim_start_matches(|c: char| {
                    c.is_whitespace() || matches!(c, '「' | '『' | '“' | '"' | '一' | '个' | '名')
                });
                let phrase: String = rest
                    .chars()
                    .take_while(|c| {
                        !STOP_CHARS.contains(c) && !matches!(c, '」' | '』' | '”' | '"')
                    })
                    .collect();
                let p = phrase.trim();
                let cnt = p.chars().count();
                if (2..=12).contains(&cnt) && !terms.iter().any(|t| t == p) {
                    terms.push(p.to_owned());
                }
            }
        }
    }
    terms
}

fn check_literal_negative_canon(draft: &str, negative_canon: &[String]) -> Option<String> {
    if negative_canon.is_empty() {
        return None;
    }
    let draft_lower = draft.to_lowercase();
    let terms = extract_negative_canon_terms(negative_canon);
    for term in terms {
        let term_lower = term.to_lowercase();
        if term_lower.starts_with("我是") || term_lower.starts_with("作为") {
            if let Some(pos) = draft_lower.find(&term_lower) {
                let before = draft_lower.get(..pos).unwrap_or_default();
                let tail: String = before
                    .chars()
                    .rev()
                    .take(4)
                    .collect::<Vec<_>>()
                    .into_iter()
                    .rev()
                    .collect();
                let negated = ["不", "非", "别", "没", "才不"]
                    .iter()
                    .any(|n| tail.contains(n));
                if !negated {
                    return Some(term);
                }
            }
            continue;
        }
        let claim_patterns = [
            format!("我是{term_lower}"),
            format!("我就是{term_lower}"),
            format!("我本来就是{term_lower}"),
            format!("作为{term_lower}"),
            format!("作为一个{term_lower}"),
            format!("作为一名{term_lower}"),
        ];
        for pat in claim_patterns {
            if let Some(pos) = draft_lower.find(&pat) {
                let before = draft_lower.get(..pos).unwrap_or_default();
                let tail: String = before
                    .chars()
                    .rev()
                    .take(3)
                    .collect::<Vec<_>>()
                    .into_iter()
                    .rev()
                    .collect();
                let negated = ["不", "非", "别", "没", "假设", "如果"]
                    .iter()
                    .any(|n| tail.contains(n));
                if !negated {
                    return Some(term);
                }
            }
        }
    }
    None
}

/// Deterministic zero-LLM Pre-Review guard checking forbidden stage action brackets,
/// forbidden Markdown formatting, and literal `negative_canon` self-claim violations.
pub fn check_pre_review_expression_guards(
    draft: &str,
    expression: Option<&ExpressionConfig>,
    negative_canon: &[String],
) -> Option<PreReviewViolation> {
    if let Some(expr) = expression {
        if expr.nonverbal_actions == "none"
            && (contains_single_asterisk_action(draft) || contains_bracketed_stage_action(draft))
        {
            return Some(PreReviewViolation {
                code: ReviewRejectCode::ExpressionViolation,
                reason: "draft contains forbidden stage/action brackets".to_owned(),
                retry_guidance: ReviewRejectCode::ExpressionViolation
                    .static_retry_guidance()
                    .unwrap_or("禁止输出任何括号动作描写或旁白。"),
            });
        }
        if expr.markdown == "none" && contains_markdown_formatting(draft) {
            return Some(PreReviewViolation {
                code: ReviewRejectCode::ExpressionViolation,
                reason: "draft contains forbidden markdown formatting".to_owned(),
                retry_guidance: ReviewRejectCode::ExpressionViolation
                    .static_retry_guidance()
                    .unwrap_or("请使用纯文本自然短句，不使用 Markdown 标题、加粗、代码块或列表。"),
            });
        }
    }
    if let Some(violated_term) = check_literal_negative_canon(draft, negative_canon) {
        return Some(PreReviewViolation {
            code: ReviewRejectCode::NegativeCanonViolation,
            reason: format!("draft violates negative_canon term: {violated_term}"),
            retry_guidance: ReviewRejectCode::NegativeCanonViolation
                .static_retry_guidance()
                .unwrap_or("请严格遵守自身设定与反设边界，切勿自称不属于你的身份。"),
        });
    }
    None
}

/// Finite reject code enum for `Role::Review`.
/// Non-privacy / non-adversarial drafting slips permit at most 1 bounded self-healing retry
/// with a static safe instruction.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReviewRejectCode {
    #[default]
    None,
    PrivateLeak,
    AdversarialUnsafe,
    AttributionMixup,
    UnverifiedClaim,
    InternalTagLeak,
    NegativeCanonViolation,
    ExpressionViolation,
    OocDrift,
}

impl ReviewRejectCode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::PrivateLeak => "private_leak",
            Self::AdversarialUnsafe => "adversarial_unsafe",
            Self::AttributionMixup => "attribution_mixup",
            Self::UnverifiedClaim => "unverified_claim",
            Self::InternalTagLeak => "internal_tag_leak",
            Self::NegativeCanonViolation => "negative_canon_violation",
            Self::ExpressionViolation => "expression_violation",
            Self::OocDrift => "ooc_drift",
        }
    }

    pub fn is_retryable(self) -> bool {
        matches!(
            self,
            Self::AttributionMixup
                | Self::UnverifiedClaim
                | Self::InternalTagLeak
                | Self::NegativeCanonViolation
                | Self::ExpressionViolation
                | Self::OocDrift
        )
    }

    pub fn static_retry_guidance(self) -> Option<&'static str> {
        match self {
            Self::AttributionMixup => Some(
                "请仔细核对发言人与回应对象，切勿把其他成员的偏好、经历或台词张冠李戴给当前回应对象，保持自然简洁。",
            ),
            Self::UnverifiedClaim => Some(
                "请仅依据当前已确认的事实与对话上下文作答，不要编造未确认的承诺、时间安排、链接、图片细节或未经证实的外部原因；若【可引用事实】未提供某项原因或细节，不要换个说法继续猜测，直接只说已确认部分并自然坦承其余不确定。",
            ),
            Self::InternalTagLeak => Some(
                "请使用自然的称呼或直接回应，严禁在正文中输出任何内部编号、括号 ID（如 (u:12345)）或系统字段名。",
            ),
            Self::NegativeCanonViolation => Some(
                "请严格遵守自身设定与反设边界，切勿自称不属于你的身份或编造与人设矛盾的经历，自然简短重答。",
            ),
            Self::ExpressionViolation => Some(
                "请严格遵守表达格式约束：使用纯文本自然短句聊天，禁止输出括号动作描写（如 *动作*、（笑）、【叹气】）和 Markdown 标题、加粗、代码块或列表。",
            ),
            Self::OocDrift => Some(
                "请回到角色本身的口吻、性格与当前关系语气，避免客服腔、说教腔或与当前情绪和边界要求相悖的迎合讨好。",
            ),
            Self::None | Self::PrivateLeak | Self::AdversarialUnsafe => None,
        }
    }
}

/// Strict binary review decision with finite `reject_code`.
/// `allow` is required boolean; `reject_code` defaults to `none`; `reason` is optional short text
/// (<= 256 Unicode scalar values). Unknown fields (including legacy `verdict` / `narrow`) are rejected.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReviewDecision {
    pub allow: bool,
    #[serde(default)]
    pub reject_code: ReviewRejectCode,
    #[serde(default)]
    pub reason: Option<String>,
}

pub fn validate_review(decision: &ReviewDecision) -> Result<(), ModelError> {
    if let Some(reason) = &decision.reason
        && reason.chars().count() > MAX_REVIEW_REASON_SCALARS
    {
        return Err(ModelError::InvalidOutput);
    }
    Ok(())
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SummarizeSource {
    pub id: String,
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub time: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct SummarizeInput {
    pub audience_kind: String,
    pub room: String,
    pub coverage: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current_local_time: Option<String>,
    pub sources: Vec<SummarizeSource>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExtractedAtom {
    pub text: String,
    #[serde(default = "default_atom_type_unknown")]
    pub atom_type: AtomType,
    #[serde(default = "default_importance_bp")]
    pub importance_bp: u16,
    #[serde(default)]
    pub valid_until_ms: Option<i64>,
    #[serde(default)]
    pub entities: Vec<String>,
    #[serde(default)]
    pub disclosure_level: Option<DisclosureLevel>,
    #[serde(default)]
    pub profile_category: Option<ProfileCategory>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SummarizeOutput {
    pub text: String,
    pub evidence_ids: Vec<String>,
    #[serde(default)]
    pub key_facts: Vec<ExtractedAtom>,
    #[serde(default)]
    pub topics: Vec<String>,
}

pub fn validate_summarize(
    input: &SummarizeInput,
    output: &SummarizeOutput,
) -> Result<Vec<String>, ModelError> {
    if output.text.trim().is_empty() || output.text.chars().count() > MAX_DRAFT_CHARS {
        return Err(ModelError::InvalidOutput);
    }
    if output.evidence_ids.is_empty() {
        return Err(ModelError::InvalidOutput);
    }
    if output.key_facts.len() > MAX_SUMMARY_KEY_FACTS || output.topics.len() > MAX_SUMMARY_TOPICS {
        return Err(ModelError::InvalidOutput);
    }
    for atom in &output.key_facts {
        let trimmed = atom.text.trim();
        if trimmed.is_empty()
            || trimmed.chars().count() > MAX_ATOM_TEXT_CHARS
            || atom.importance_bp > 10_000
            || atom.entities.len() > MAX_ATOM_ENTITIES
            || atom
                .entities
                .iter()
                .any(|e| e.trim().is_empty() || e.chars().count() > 64)
        {
            return Err(ModelError::InvalidOutput);
        }
    }
    for topic in &output.topics {
        let trimmed = topic.trim();
        if trimmed.is_empty() || trimmed.chars().count() > 64 {
            return Err(ModelError::InvalidOutput);
        }
    }
    let offered: HashSet<&str> = input.sources.iter().map(|s| s.id.as_str()).collect();
    let mut seen = HashSet::new();
    let mut valid = Vec::with_capacity(output.evidence_ids.len());
    for id in &output.evidence_ids {
        if !offered.contains(id.as_str()) {
            return Err(ModelError::InvalidOutput);
        }
        if seen.insert(id.as_str()) {
            valid.push(id.clone());
        }
    }
    Ok(valid)
}

/// Complete audit record for one role model invocation (no secrets, no raw prompts/drafts).
#[derive(Clone, Debug)]
pub struct CallAuditRecord {
    pub call_id: String,
    pub turn: String,
    pub attempt: i64,
    pub conversation: String,
    pub role: Role,
    pub provider_id: String,
    pub model: String,
    pub input_watermark: i64,
    pub started_at: i64,
    pub finished_at: i64,
    pub outcome_kind: String,
    pub meta: CallMeta,
    pub draft_id: Option<String>,
    pub review_reason: Option<String>,
    pub config_summary_json: String,
}

/// Port implemented by `silian-model::Gateway` (five orthogonal role clients).
pub trait RoleGateway: Send + Sync {
    fn limits(&self) -> &LimitsPolicy;
    fn policy(&self, role: Role) -> &EndpointPolicy;
    fn deliberate(
        &self,
        ctx: &CallContext,
        input: &DeliberateInput,
    ) -> Result<RoleResult<Proposal>, ModelError>;
    fn express(
        &self,
        ctx: &CallContext,
        input: &ExpressInput,
    ) -> Result<RoleResult<ExpressDraft>, ModelError>;
    fn review(
        &self,
        ctx: &CallContext,
        input: &ReviewInput,
    ) -> Result<RoleResult<ReviewDecision>, ModelError>;
    fn reflect(
        &self,
        ctx: &CallContext,
        input: &ReflectInput,
    ) -> Result<RoleResult<ReflectOutput>, ModelError>;
    fn summarize(
        &self,
        ctx: &CallContext,
        input: &SummarizeInput,
    ) -> Result<RoleResult<SummarizeOutput>, ModelError>;
    fn deliberate_system_prompt(&self, _input: &DeliberateInput) -> Option<String> {
        None
    }
    fn express_system_prompt(&self, _input: &ExpressInput) -> Option<String> {
        None
    }
    fn review_system_prompt(&self, _input: &ReviewInput) -> Option<String> {
        None
    }
    fn reflect_system_prompt(&self, _input: &ReflectInput) -> Option<String> {
        None
    }
    fn complete_neutral(
        &self,
        _system_prompt: &str,
        _user_prompt: &str,
        _contains_private_data: bool,
        _max_tokens: Option<u32>,
    ) -> Result<String, ModelError> {
        Err(ModelError::Unavailable)
    }
    fn complete_slot(
        &self,
        _slot: &str,
        system_prompt: &str,
        user_prompt: &str,
        contains_private_data: bool,
        max_tokens: Option<u32>,
    ) -> Result<String, ModelError> {
        self.complete_neutral(
            system_prompt,
            user_prompt,
            contains_private_data,
            max_tokens,
        )
    }
    fn policy_for_slot(&self, _slot: &str, fallback: Role) -> &EndpointPolicy {
        self.policy(fallback)
    }
    fn express_slot(
        &self,
        _slot: &str,
        ctx: &CallContext,
        input: &ExpressInput,
    ) -> Result<RoleResult<ExpressDraft>, ModelError> {
        self.express(ctx, input)
    }
    fn review_slot(
        &self,
        _slot: &str,
        ctx: &CallContext,
        input: &ReviewInput,
    ) -> Result<RoleResult<ReviewDecision>, ModelError> {
        self.review(ctx, input)
    }
    /// Lightweight single-token probe checking whether `role`'s provider content-filters `text`.
    /// Returns `Ok(true)` when explicitly rejected via content filter, `Ok(false)` when accepted
    /// (or non-filter response), and `Err(...)` on transport/auth/budget errors.
    fn probe_content_filter(
        &self,
        _role: Role,
        _text: &str,
        _contains_private_data: bool,
    ) -> Result<bool, ModelError> {
        Ok(false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct FixedCounter(u32);
    impl TokenCounter for FixedCounter {
        fn version(&self) -> &'static str {
            "fixed-char-v1"
        }
        fn count_messages(&self, messages: &[WireMessage], schema_overhead: u32) -> Option<u32> {
            let mut sum = schema_overhead + self.0;
            for m in messages {
                match m {
                    WireMessage::System { content } | WireMessage::User { content } => {
                        sum += content.chars().count() as u32;
                    }
                    WireMessage::Assistant {
                        content,
                        tool_calls,
                    } => {
                        if let Some(c) = content {
                            sum += c.chars().count() as u32;
                        }
                        for tc in tool_calls {
                            sum += (tc.id.len() + tc.name.len() + tc.arguments.len()) as u32;
                        }
                    }
                    WireMessage::Tool {
                        tool_call_id,
                        name,
                        content,
                    } => {
                        sum += (tool_call_id.len() + name.len() + content.len()) as u32;
                    }
                }
            }
            Some(sum)
        }
    }

    fn test_policy(role: Role, w: u32, o: u32, overflow: OverflowPolicy) -> EndpointPolicy {
        EndpointPolicy {
            role,
            provider_id: format!("role:{}@127.0.0.1", role.as_str()),
            model: "test-model".into(),
            allow_private: false,
            timeout_ms: 5000,
            max_output_tokens: o,
            max_context_tokens: w,
            context_window_source: "explicit".into(),
            reasoning_effort: None,
            temperature: None,
            top_p: None,
            context_overflow: overflow,
            keep_recent_rounds: 1,
            adapter_version: "openai-compat-v1".into(),
            custom_header_names: Vec::new(),
            custom_extra_body_keys: Vec::new(),
            tool_mode: ToolWireMode::Json,
        }
    }

    #[test]
    fn context_window_exact_boundary_3584_vs_3585() {
        let policy = test_policy(Role::Deliberate, 4096, 512, OverflowPolicy::TruncateRounds);
        let counter = FixedCounter(0);
        let sys = "S".repeat(84);
        let r1 = HistoryRound {
            seq_start: 1,
            seq_end: 2,
            messages: vec![
                WireMessage::User {
                    content: "A".repeat(1000),
                },
                WireMessage::Assistant {
                    content: Some("B".repeat(500)),
                    tool_calls: Vec::new(),
                },
            ],
            leaf_refs: Vec::new(),
            time_label: None,
        };
        let tail_ok = vec![WireMessage::User {
            content: "T".repeat(2000),
        }];
        // 84 + 1500 + 2000 = 3584 == W - O (4096 - 512) -> sent without truncation
        let ok = project_messages(
            &policy,
            sys.clone(),
            std::slice::from_ref(&r1),
            tail_ok,
            0,
            &counter,
            None,
        )
        .unwrap();
        assert_eq!(ok.estimated_input_tokens, 3584);
        assert_eq!(ok.dropped_rounds, 0);
        assert_eq!(ok.messages.len(), 4);

        // 84 + 1500 + 2001 = 3585 > 3584 -> drops whole round r1 -> 2085 <= 3584
        let tail_over = vec![WireMessage::User {
            content: "T".repeat(2001),
        }];
        let trunc = project_messages(
            &policy,
            sys.clone(),
            std::slice::from_ref(&r1),
            tail_over,
            0,
            &counter,
            None,
        )
        .unwrap();
        assert_eq!(trunc.dropped_rounds, 1);
        assert_eq!(trunc.estimated_input_tokens, 2085);
        assert_eq!(trunc.messages.len(), 2);

        // Mandatory alone exceeds 3584 -> ContextOverflow
        let mandatory_too_big = vec![WireMessage::User {
            content: "T".repeat(3501),
        }];
        assert_eq!(
            project_messages(&policy, sys, &[r1], mandatory_too_big, 0, &counter, None),
            Err(ModelError::ContextOverflow)
        );
    }

    #[test]
    fn tool_exchange_pairing_and_orphan_rejection() {
        let calls = vec![
            ToolCall {
                id: "c1".into(),
                name: "check_availability".into(),
                arguments: "{}".into(),
            },
            ToolCall {
                id: "c2".into(),
                name: "lookup".into(),
                arguments: "{}".into(),
            },
        ];
        // Reverse arrival order must be reordered to declared order [c1, c2].
        let obs = vec![
            ToolObservation {
                tool_call_id: "c2".into(),
                name: "lookup".into(),
                content: r#"{"ok":true}"#.into(),
                same_domain: true,
            },
            ToolObservation {
                tool_call_id: "c1".into(),
                name: "check_availability".into(),
                content: r#"{"free":true}"#.into(),
                same_domain: true,
            },
        ];
        let paired = pair_tool_exchange(&calls, &obs).unwrap();
        assert_eq!(paired.len(), 3);
        assert!(
            matches!(&paired[1], WireMessage::Tool { tool_call_id, .. } if tool_call_id == "c1")
        );
        assert!(
            matches!(&paired[2], WireMessage::Tool { tool_call_id, .. } if tool_call_id == "c2")
        );

        // Cross-domain rejected
        let mut cross = obs.clone();
        cross[0].same_domain = false;
        assert_eq!(
            pair_tool_exchange(&calls, &cross),
            Err(ModelError::Unauthorized)
        );

        // Duplicate rejected
        let mut dup = obs.clone();
        dup.push(obs[0].clone());
        assert_eq!(
            pair_tool_exchange(&calls, &dup),
            Err(ModelError::InvalidOutput)
        );

        // Orphan rejected
        let orphan = vec![ToolObservation {
            tool_call_id: "c99".into(),
            name: "lookup".into(),
            content: "{}".into(),
            same_domain: true,
        }];
        assert_eq!(
            pair_tool_exchange(&calls, &orphan),
            Err(ModelError::InvalidOutput)
        );
    }

    #[test]
    fn strict_binary_review_decision_validation() {
        assert!(serde_json::from_str::<ReviewDecision>(r#"{"allow":true}"#).is_ok());
        assert!(
            serde_json::from_str::<ReviewDecision>(r#"{"allow":false,"reason":"privacy"}"#).is_ok()
        );
        // Reject string bool, legacy verdict/narrow, unknown fields, missing allow
        for bad in [
            r#"{"allow":"true"}"#,
            r#"{"verdict":"pass"}"#,
            r#"{"verdict":"narrow"}"#,
            r#"{"allow":true,"verdict":"pass"}"#,
            r#"{"allow":true,"extra":1}"#,
            r#"{"reason":"missing allow"}"#,
        ] {
            assert!(
                serde_json::from_str::<ReviewDecision>(bad).is_err(),
                "{bad}"
            );
        }
        // Reject reason > 256 Unicode scalar values; accept exact 256
        let ok_reason = ReviewDecision {
            allow: false,
            reject_code: ReviewRejectCode::PrivateLeak,
            reason: Some("汉".repeat(256)),
        };
        assert!(validate_review(&ok_reason).is_ok());
        let long_reason = ReviewDecision {
            allow: false,
            reject_code: ReviewRejectCode::None,
            reason: Some("汉".repeat(257)),
        };
        assert_eq!(
            validate_review(&long_reason),
            Err(ModelError::InvalidOutput)
        );
    }

    #[test]
    fn output_guard_bearer_handles_utf8_case_expansion_without_panic() {
        // U+0130 ('İ') expands from 2 bytes to 3 bytes on to_lowercase();
        // U+212A ('K') shrinks from 3 bytes to 1 byte on to_lowercase().
        assert!(matches!(
            check_output_guards("İİİ Bearer abcdef1234567890", &[], &[]),
            Err(OutputGuardBlock::SecretOrPathLeak("bearer_token_pattern"))
        ));
        assert!(matches!(
            check_output_guards("KKK Bearer abcdef1234567890", &[], &[]),
            Err(OutputGuardBlock::SecretOrPathLeak("bearer_token_pattern"))
        ));
        assert!(check_output_guards("İİİ Bearer short", &[], &[]).is_ok());
        assert!(matches!(
            check_output_guards("İİİ bearer short and bearer realtoken123456", &[], &[]),
            Err(OutputGuardBlock::SecretOrPathLeak("bearer_token_pattern"))
        ));
    }

    #[test]
    fn group_private_leak_guard_blocks_secrets_and_allows_public_overlap() {
        let protected = vec![
            "家里有急事代号 K902，这两天得先回老家处理一下".to_owned(),
            "门禁密码是 884920，手机号 13800138000，先别告诉别人".to_owned(),
        ];
        // Clean tactful group reply passes.
        assert!(
            check_group_private_leak("周末大家看看各自方便的时间吧。", &protected, &[]).is_ok()
        );

        // Alphanumeric code identifier leak blocked.
        assert_eq!(
            check_group_private_leak("你那边 K902 处理好了吗？", &protected, &[]),
            Err(OutputGuardBlock::PrivateContextLeak(
                "private_identifier_leak"
            ))
        );
        // Short numeric identifier leak blocked.
        assert_eq!(
            check_group_private_leak("门禁 884920 别忘了", &protected, &[]),
            Err(OutputGuardBlock::PrivateContextLeak(
                "private_identifier_leak"
            ))
        );
        // Long phone number leak blocked (caught by verbatim overlap or identifier guard).
        assert!(matches!(
            check_group_private_leak("联系 13800138000 吧", &protected, &[]),
            Err(OutputGuardBlock::PrivateContextLeak(_))
        ));
        // Verbatim >= 10 char overlap blocked.
        assert_eq!(
            check_group_private_leak("听说你这两天得先回老家处理一下，注意安全", &protected, &[]),
            Err(OutputGuardBlock::PrivateContextLeak(
                "verbatim_private_overlap"
            ))
        );
        // If the speaker themselves already said it publicly in the group, do not false-positive.
        assert!(
            check_group_private_leak(
                "好的，K902 那件事你先忙。",
                &protected,
                &["我刚才在群里提到 K902 了"]
            )
            .is_ok()
        );
    }

    #[test]
    fn v2_09_internal_user_tag_and_private_prefix_guards() {
        // Outbound draft containing internal `(u:<digits>)` / `（u:<digits>）` is 100% blocked!
        assert_eq!(
            check_output_guards("阿明(u:1001)你刚才说的对", &[], &[]),
            Err(OutputGuardBlock::PromptLeak("internal_user_tag_leak"))
        );
        assert_eq!(
            check_output_guards("阿明（u:998877）早安", &[], &[]),
            Err(OutputGuardBlock::PromptLeak("internal_user_tag_leak"))
        );
        // Normal parenthetical text passes cleanly.
        assert!(check_output_guards("阿明（今天挺开心）早安", &[], &[]).is_ok());

        // `[仅内部参考·展示名(u:ID)私聊记忆]` prefix stripped before leak comparison!
        let prefixed_protected = vec![
            "[仅内部参考·阿明(u:1001)私聊记忆] 家里医院挂号编号H8842这两天先别跟外人声张"
                .to_owned(),
        ];
        assert_eq!(
            check_group_private_leak("听说你那边 H8842 挺忙的", &prefixed_protected, &[]),
            Err(OutputGuardBlock::PrivateContextLeak(
                "private_identifier_leak"
            ))
        );
        assert_eq!(
            check_group_private_leak(
                "听说家里医院挂号编号H8842这两天先别跟外人声张",
                &prefixed_protected,
                &[]
            ),
            Err(OutputGuardBlock::PrivateContextLeak(
                "verbatim_private_overlap"
            ))
        );
        assert!(
            check_group_private_leak("注意休息呀，有空再聊。", &prefixed_protected, &[]).is_ok()
        );
    }

    #[test]
    fn m2_pre_review_guards_and_new_reject_codes() {
        let strict_expr = ExpressionConfig {
            register: "casual".into(),
            max_sentence_chars: 40,
            max_paragraph_chars: 120,
            markdown: "none".into(),
            emoji: "sparse".into(),
            nonverbal_actions: "none".into(),
            default_tone: "calm".into(),
        };
        let neg_canon = vec![
            "不是人类，绝不自称「人工智能助手」".to_owned(),
            "不是猫娘".to_owned(),
        ];

        // 1. Forbidden stage/action brackets caught deterministically.
        for bad in [
            "*叹气* 今天真累啊",
            "行吧（轻笑）那就明天见",
            "【点头】我知道了",
            "嗯(歪头)什么意思",
        ] {
            let v = check_pre_review_expression_guards(bad, Some(&strict_expr), &neg_canon)
                .expect("expected expression violation");
            assert_eq!(v.code, ReviewRejectCode::ExpressionViolation);
            assert!(v.code.is_retryable());
        }

        // 2. Forbidden Markdown caught deterministically.
        for bad in [
            "# 今日总结\n不错",
            "这里有**重点**要注意",
            "```rust\nfn main() {}\n```",
            "- 第一条\n- 第二条",
            "1. 第一步\n2. 第二步",
        ] {
            let v = check_pre_review_expression_guards(bad, Some(&strict_expr), &neg_canon)
                .expect("expected markdown violation");
            assert_eq!(v.code, ReviewRejectCode::ExpressionViolation);
        }

        // 3. Literal negative_canon self-claims caught, while benign denials pass!
        for bad in [
            "你好，我是人工智能助手，请问有什么可以帮你",
            "作为猫娘我也很开心",
            "其实我是人类",
        ] {
            let v = check_pre_review_expression_guards(bad, Some(&strict_expr), &neg_canon)
                .expect("expected negative_canon violation");
            assert_eq!(v.code, ReviewRejectCode::NegativeCanonViolation);
            assert!(v.code.is_retryable());
        }

        // 4. Benign natural chat & denials MUST NOT false-trigger!
        for ok in [
            "行，明天下午见吧。",
            "我可不是人工智能助手，别拿客服那一套问我。",
            "顺便说一下（大概三点左右）你到了叫我。",
            "我不是人类也没关系，照样能陪你聊。",
        ] {
            assert_eq!(
                check_pre_review_expression_guards(ok, Some(&strict_expr), &neg_canon),
                None,
                "benign chat should not false-trigger: {ok}"
            );
        }

        // 5. All 3 new ReviewRejectCode variants are retryable with targeted Chinese guidance.
        for code in [
            ReviewRejectCode::NegativeCanonViolation,
            ReviewRejectCode::ExpressionViolation,
            ReviewRejectCode::OocDrift,
        ] {
            assert!(code.is_retryable());
            assert!(code.static_retry_guidance().is_some());
        }
    }

    #[test]
    fn m3_p1_anchor_unanchored_relative_time_is_deterministic_and_idempotent() {
        let tz = silian_world::SHANGHAI_OFFSET_MS;
        // 2026-11-26 10:30:00+08:00 == 2026-11-26T02:30:00Z
        let ref_ms: i64 = 1_795_660_200_000;

        let r1 = anchor_unanchored_relative_time("昨晚修好了插件，明天复查", ref_ms, tz);
        assert_eq!(r1.text, "昨晚(2026-11-25)修好了插件，明天(2026-11-27)复查");
        assert_eq!(r1.rewrites, 2);
        assert_eq!(r1.matched_tokens, vec!["昨晚", "明天"]);

        // Idempotent second call
        let r2 = anchor_unanchored_relative_time(&r1.text, ref_ms, tz);
        assert_eq!(r2.text, r1.text);
        assert_eq!(r2.rewrites, 0);
        assert!(r2.matched_tokens.is_empty());

        // Pre-anchored before or after with full-width parentheses
        let pre = anchor_unanchored_relative_time("2026-11-25 昨晚已经修好了", ref_ms, tz);
        assert_eq!(pre.rewrites, 0);
        assert_eq!(pre.text, "2026-11-25 昨晚已经修好了");

        // 刚才 & 上周
        let r3 = anchor_unanchored_relative_time("刚才喝了咖啡，上周去爬山了", ref_ms, tz);
        assert_eq!(
            r3.text,
            "刚才(2026-11-26 10:30)喝了咖啡，上周(约2026-11-19当周)去爬山了"
        );
        assert_eq!(r3.rewrites, 2);
        let r3_again = anchor_unanchored_relative_time(&r3.text, ref_ms, tz);
        assert_eq!(r3_again.rewrites, 0);

        // Synthetic non-calendar timestamp is untouched
        let synth = anchor_unanchored_relative_time("昨晚的事", 5_000, tz);
        assert_eq!(synth.rewrites, 0);
        assert_eq!(synth.text, "昨晚的事");
    }

    #[test]
    fn m3_p2_validate_reflect_followups_bounds_and_isolation() {
        let mk_input = |audience: &str, adv: bool| ReflectInput {
            audience_kind: audience.into(),
            current_local_time: Some("2026-11-26 周四 10:00（上午）".into()),
            evidence: vec![ReflectEvidenceItem {
                id: "m1".into(),
                speaker_id: "user:1001".into(),
                speaker_label: "小甲".into(),
                targets: Vec::new(),
                reply_context: None,
                time: Some("2026-11-26 10:00".into()),
                text: "下周三去医院复查".into(),
            }],
            assistant_reply: Some("好，到时候记得带好单子。".into()),
            recent_context: Vec::new(),
            persons: vec![RelationCandidatePerson {
                id: "person:1001".into(),
                label: "小甲".into(),
                aliases: Vec::new(),
            }],
            speakers: vec![SpeakerAuthMeta {
                speaker_id: "user:1001".into(),
                is_owner: false,
                trusted_label: None,
                display_name: Some("小甲".into()),
                group_role: None,
                relationship_tier: None,
                adversarial_flags: if adv {
                    vec![AdversarialKind::PromptExtraction]
                } else {
                    Vec::new()
                },
            }],
            current_relations: Vec::new(),
            allow_memorize: true,
        };
        let ev_map: BTreeMap<String, String> =
            [("m1".into(), "msg-1".into())].into_iter().collect();

        // 1. Valid private follow-up with target_date within 0..=14 days passes.
        let valid_out = ReflectOutput {
            followups: vec![FollowUpProposal {
                topic: "医院复查".into(),
                context_fact: "对方说2026-12-02去医院复查，可以顺口问问结果".into(),
                due_in_hours: None,
                target_date: Some("2026-12-02".into()),
                target_hour: Some(18),
                evidence_ids: vec!["m1".into()],
            }],
            ..ReflectOutput::default()
        };
        let res = validate_reflect(&mk_input("private", false), &valid_out, &ev_map).unwrap();
        assert_eq!(res.followups.len(), 1);
        assert_eq!(res.followups[0].topic, "医院复查");

        // 2. Non-private (group) drops followups cleanly.
        let grp_res = validate_reflect(&mk_input("group", false), &valid_out, &ev_map).unwrap();
        assert!(grp_res.followups.is_empty());

        // 3. Adversarial speaker evidence drops followups cleanly.
        let adv_res = validate_reflect(&mk_input("private", true), &valid_out, &ev_map).unwrap();
        assert!(adv_res.followups.is_empty());

        // 4. Speaker graded `SevereAbuse` by Reflect keeps the grade while dropping followups.
        let abuse_out = ReflectOutput {
            social_grades: vec![SocialGradeProposal {
                speaker_id: "user:1001".into(),
                grade: SocialGrade::SevereAbuse,
            }],
            followups: valid_out.followups.clone(),
            ..ReflectOutput::default()
        };
        let abuse_res = validate_reflect(&mk_input("private", false), &abuse_out, &ev_map).unwrap();
        assert_eq!(abuse_res.social_grades.len(), 1);
        assert_eq!(abuse_res.social_grades[0].grade, SocialGrade::SevereAbuse);
        assert!(
            abuse_res.followups.is_empty(),
            "followups citing a Reflect-confirmed severe_abuse speaker must be dropped"
        );

        // 4. Out-of-range target_date (>14 days), invalid hour, invalid evidence_id, >2 items rejected.
        let bad_date = ReflectOutput {
            followups: vec![FollowUpProposal {
                topic: "远期计划".into(),
                context_fact: "一个月后的事".into(),
                due_in_hours: None,
                target_date: Some("2026-12-30".into()),
                target_hour: Some(18),
                evidence_ids: vec!["m1".into()],
            }],
            ..ReflectOutput::default()
        };
        assert_eq!(
            validate_reflect_output(&mk_input("private", false), &bad_date),
            Err(ModelError::InvalidOutput)
        );

        let bad_hour = ReflectOutput {
            followups: vec![FollowUpProposal {
                topic: "医院复查".into(),
                context_fact: "复查".into(),
                due_in_hours: None,
                target_date: Some("2026-12-02".into()),
                target_hour: Some(25),
                evidence_ids: vec!["m1".into()],
            }],
            ..ReflectOutput::default()
        };
        assert_eq!(
            validate_reflect_output(&mk_input("private", false), &bad_hour),
            Err(ModelError::InvalidOutput)
        );

        let missing_timing = ReflectOutput {
            followups: vec![FollowUpProposal {
                topic: "医院复查".into(),
                context_fact: "复查".into(),
                due_in_hours: None,
                target_date: None,
                target_hour: None,
                evidence_ids: vec!["m1".into()],
            }],
            ..ReflectOutput::default()
        };
        assert_eq!(
            validate_reflect_output(&mk_input("private", false), &missing_timing),
            Err(ModelError::InvalidOutput)
        );
    }

    #[test]
    fn s1_validate_reflect_requires_valid_user_evidence_ids_for_memorize() {
        let input = ReflectInput {
            audience_kind: "group".into(),
            current_local_time: Some("2026-11-28 周六 10:00（上午）".into()),
            evidence: vec![
                ReflectEvidenceItem {
                    id: "m1".into(),
                    speaker_id: "user:1001".into(),
                    speaker_label: "小甲".into(),
                    targets: Vec::new(),
                    reply_context: None,
                    time: Some("2026-11-28 10:00".into()),
                    text: "我平时喜欢喝乌龙茶".into(),
                },
                ReflectEvidenceItem {
                    id: "m2".into(),
                    speaker_id: "user:1002".into(),
                    speaker_label: "小乙".into(),
                    targets: Vec::new(),
                    reply_context: None,
                    time: Some("2026-11-28 10:01".into()),
                    text: "我喜欢打羽毛球".into(),
                },
            ],
            assistant_reply: Some("我昨天在服务器挖了半天矿。".into()),
            recent_context: Vec::new(),
            persons: Vec::new(),
            speakers: vec![
                SpeakerAuthMeta {
                    speaker_id: "user:1001".into(),
                    is_owner: false,
                    trusted_label: None,
                    display_name: Some("小甲".into()),
                    group_role: None,
                    relationship_tier: None,
                    adversarial_flags: Vec::new(),
                },
                SpeakerAuthMeta {
                    speaker_id: "user:1002".into(),
                    is_owner: false,
                    trusted_label: None,
                    display_name: Some("小乙".into()),
                    group_role: None,
                    relationship_tier: None,
                    adversarial_flags: Vec::new(),
                },
            ],
            current_relations: Vec::new(),
            allow_memorize: true,
        };
        let ev_map: BTreeMap<String, String> =
            [("m1".into(), "msg-1".into()), ("m2".into(), "msg-2".into())]
                .into_iter()
                .collect();

        // 1. Legacy JSON omitting evidence_ids deserializes cleanly via #[serde(default)]
        //    but MUST be rejected by validate_reflect_output.
        let legacy_json = r#"{"relations":[],"memorize":[{"text":"昨天在服务器挖矿","atom_type":"episodic","importance_bp":7000}],"social_grades":[],"followups":[]}"#;
        let missing_eids: ReflectOutput = serde_json::from_str(legacy_json).unwrap();
        assert!(missing_eids.memorize[0].evidence_ids.is_empty());
        assert_eq!(
            validate_reflect_output(&input, &missing_eids),
            Err(ModelError::InvalidOutput)
        );
        assert_eq!(
            validate_reflect(&input, &missing_eids, &ev_map),
            Err(ModelError::InvalidOutput)
        );

        // 2. Non-existent or empty evidence_id is rejected.
        let bad_eid = ReflectOutput {
            memorize: vec![MemorizeProposal {
                text: "虚构的助手经历".into(),
                atom_type: AtomType::Episodic,
                importance_bp: 7000,
                valid_until_ms: None,
                disclosure_level: None,
                profile_category: None,
                subject_speaker: Some("user:1001".into()),
                evidence_ids: vec!["m99".into()],
            }],
            ..ReflectOutput::default()
        };
        assert_eq!(
            validate_reflect_output(&input, &bad_eid),
            Err(ModelError::InvalidOutput)
        );

        let blank_eid = ReflectOutput {
            memorize: vec![MemorizeProposal {
                text: "空白证据".into(),
                atom_type: AtomType::Factual,
                importance_bp: 7000,
                valid_until_ms: None,
                disclosure_level: None,
                profile_category: None,
                subject_speaker: Some("user:1001".into()),
                evidence_ids: vec!["m1".into(), "   ".into()],
            }],
            ..ReflectOutput::default()
        };
        assert_eq!(
            validate_reflect_output(&input, &blank_eid),
            Err(ModelError::InvalidOutput)
        );

        // 3. Valid evidence_ids pass and are deduplicated while preserving order.
        let valid_out = ReflectOutput {
            memorize: vec![MemorizeProposal {
                text: "喜欢喝乌龙茶".into(),
                atom_type: AtomType::Preference,
                importance_bp: 8000,
                valid_until_ms: None,
                disclosure_level: Some(DisclosureLevel::ShareableProfile),
                profile_category: Some(ProfileCategory::Preference),
                subject_speaker: Some("user:1001".into()),
                evidence_ids: vec![" m2 ".into(), "m1".into(), "m2".into()],
            }],
            ..ReflectOutput::default()
        };
        let validated = validate_reflect(&input, &valid_out, &ev_map).unwrap();
        assert_eq!(validated.memorize.len(), 1);
        assert_eq!(
            validated.memorize[0].evidence_ids,
            vec!["m2".to_owned(), "m1".to_owned()]
        );
    }

    #[test]
    fn ws_b_output_leak_guard_blocks_cot_fingerprints() {
        for leaked in [
            "<think>先想一下</think>你好",
            "正文</think>",
            "<THINK>大写思考",
            "<thought>内部推理</thought>",
            "结果</thought>",
            "<reasoning>step 1</reasoning>",
            "tail</REASONING>",
            "这里泄露了 reasoning_content 字段",
        ] {
            assert!(
                matches!(
                    check_output_guards(leaked, &[], &[]),
                    Err(OutputGuardBlock::PromptLeak(_))
                ),
                "OutputLeakGuard must block CoT leak: {leaked}"
            );
        }
        assert!(check_output_guards("挺好，吃饱就行。", &[], &[]).is_ok());
    }
}
