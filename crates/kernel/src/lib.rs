use serde::{Deserialize, Serialize};
pub use silian_memory::{
    AtomType, DecayType, EmbedError, Embedder, Embeddings, MemoryStatus, RerankError, Reranker,
};
use silian_protocol::*;

pub trait InboxStore: Send + Sync {
    fn issue(&self, actor: ActorId) -> Result<Session, Error>;
    fn conversations(&self, token: &str, now: i64) -> Result<Vec<Conversation>, Error>;
    fn events(
        &self,
        token: &str,
        id: &ConversationId,
        after: i64,
        now: i64,
    ) -> Result<Vec<Event>, Error>;
    fn receive(
        &self,
        token: &str,
        id: ConversationId,
        message: Message,
        now: i64,
    ) -> Result<InputId, Error>;
}
pub fn validate(message: &Message) -> Result<(), Error> {
    if message.client_message_id.trim().is_empty()
        || message.text.trim().is_empty()
        || message
            .reply_to
            .as_deref()
            .is_some_and(|r| r.trim().is_empty())
    {
        Err(Error::Invalid)
    } else {
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WakeKind {
    ActivityBoundary,
    CommitmentDue,
    ResumeOpportunity,
    ProactiveReason,
}

impl WakeKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::ActivityBoundary => "activity_boundary",
            Self::CommitmentDue => "commitment_due",
            Self::ResumeOpportunity => "resume_opportunity",
            Self::ProactiveReason => "proactive_reason",
        }
    }
    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "activity_boundary" => Some(Self::ActivityBoundary),
            "commitment_due" => Some(Self::CommitmentDue),
            "resume_opportunity" => Some(Self::ResumeOpportunity),
            "proactive_reason" => Some(Self::ProactiveReason),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WakeKey {
    pub owner: String,
    pub kind: WakeKind,
    pub rev: u64,
}

impl WakeKey {
    pub fn key_string(&self) -> String {
        format!("{}:{}:{}", self.owner, self.kind.as_str(), self.rev)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Trigger {
    Input(InputId),
    Due(WakeKey),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorldBasis {
    pub term: i64,
    pub world_rev: u64,
    pub memory: silian_memory::Basis,
    pub valid_until: Option<i64>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OutboundNotice {
    pub conversation: ConversationId,
    pub text: String,
    pub reason_key: Option<String>,
    pub source_deps: Vec<silian_memory::SourceRef>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WorldDelta {
    pub activity: Option<silian_world::Activity>,
    pub step_outcomes: Vec<silian_world::ActivityStepOutcome>,
    pub goal: Option<silian_world::Goal>,
    pub next_wake: Option<(WakeKey, i64, Option<i64>)>,
    pub life_event_kind: String,
    pub life_event_detail: String,
    pub activity_summary: Option<String>,
    pub proactive_notice: Option<OutboundNotice>,
    pub shadow_reason_key: Option<String>,
    pub expire_reason: Option<(String, String)>,
    pub defer_reason: Option<(String, i64)>,
}

pub trait WorldStore {
    fn next_due(&self) -> Result<Option<i64>, Error>;
    fn commit_world(
        &self,
        trigger: &Trigger,
        basis: &WorldBasis,
        delta: &WorldDelta,
        now: i64,
    ) -> Result<CommitRef, Error>;
}

mod cognition;
pub mod media;
pub mod migration;
pub mod roles;
pub mod tools;
pub use cognition::*;
pub use media::*;
pub use roles::*;
pub use tools::*;

#[derive(Clone, Debug)]
pub struct DeliveryAttempt {
    pub action: String,
    pub number: i64,
    pub term: i64,
}
pub trait DeliveryStore {
    fn claim(&self, now: i64) -> Result<Option<DeliveryAttempt>, Error>;
    fn claim_for(&self, _route: &Route, now: i64) -> Result<Option<DeliveryAttempt>, Error> {
        self.claim(now)
    }
    fn prepare(&self, a: &DeliveryAttempt, now: i64) -> Result<Option<DeliveryRequest>, Error>;
    fn prepare_with_echo(
        &self,
        a: &DeliveryAttempt,
        _route: &Route,
        _generation: u64,
        _echo: &str,
        now: i64,
    ) -> Result<Option<DeliveryRequest>, Error> {
        self.prepare(a, now)
    }
    fn unresolved(&self, after: Option<&str>, limit: u32) -> Result<Vec<DeliveryAttempt>, Error>;
    fn unresolved_for(
        &self,
        _route: &Route,
        after: Option<&str>,
        limit: u32,
    ) -> Result<Vec<DeliveryAttempt>, Error> {
        self.unresolved(after, limit)
    }
    fn settle(&self, a: &DeliveryAttempt, result: Outcome) -> Result<(), Error>;
    fn reconcile(
        &self,
        a: &DeliveryAttempt,
        result: Reconcile,
        caps: ChannelCapabilities,
    ) -> Result<(), Error>;
}
