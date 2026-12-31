//! Change-feed request/response DTOs — the public JSON contract for
//! `GET /v1/subscribe` (SUBSCRIBE, `0x0030`).
//!
//! The wire op is server-push: one request, then `SUBSCRIBE_EVENT` frames
//! until the stream is torn down. That is exactly Server-Sent Events, so the
//! route is SSE rather than a JSON response — see the handler for why this is
//! not a WebSocket and how teardown works.
//!
//! Journal frames carry opaque exact-space cursors as SSE IDs. Reconnect with `Last-Event-ID` or set `from_cursor` for an initial replay.

// Field names are the API; see `dto/space.rs` for the manifest note.
#![allow(missing_docs)]

use brain_db_sdk::wire::types::{
    EdgeEventPayload, EdgeKindWire, EventType, ForgetMode, ForgottenEvent, GraphEventPayload,
    LaggedEvent, LifecycleEvent, LifecycleFailureCause, LifecycleObligation, LifecycleStage,
    LifecycleState, LiveLaggedEvent, Polarity, RestoredEvent, SubscribeRequest, SubscriptionCursor,
    SubscriptionEvent, SubscriptionFilter, SupersededEvent,
};
use std::fmt;

use serde::{Deserialize, Serialize};

use crate::error::ApiError;
use crate::wire_text::{MemoryIdText, UuidText};

use super::DecimalU64;
use super::edge_kind::EdgeKindName;
use super::memory::MemoryKindDto;

/// Default inflight budget when the caller does not say. Bounds how far ahead
/// Brain may run of a slow reader.
const DEFAULT_MAX_INFLIGHT: u32 = 256;

/// `GET /v1/subscribe` query.
///
/// Filters are comma-separated lists rather than repeated params, so a feed
/// subscription is one readable URL that survives being pasted into a shell.
#[derive(Debug, Default, Deserialize)]
pub struct SubscribeQuery {
    /// Only events from these sessions. Comma-separated canonical decimal session IDs.
    #[serde(default)]
    pub sessions: Option<String>,
    /// Only events for these memory kinds. Comma-separated kind names.
    #[serde(default)]
    pub kinds: Option<String>,
    /// Only events for these memory ids. Comma-separated decimal ids.
    #[serde(default)]
    pub memories: Option<String>,
    /// Replay history before following the live feed.
    #[serde(default)]
    pub include_history: bool,
    /// Resume after this journal cursor. `Last-Event-ID` takes precedence.
    #[serde(default)]
    pub from_cursor: Option<String>,
    /// How far ahead of a slow reader Brain may run.
    #[serde(default)]
    pub max_inflight: Option<u32>,
}

use super::{csv, memory_kind};

impl SubscribeQuery {
    /// Build the wire request. `resume_from` is the `Last-Event-ID` value when
    /// the client sent one.
    ///
    /// # Errors
    /// A filter or the selected cursor is invalid.
    pub fn to_request(
        &self,
        space_id: [u8; 16],
        resume_from: Option<&str>,
    ) -> Result<SubscribeRequest, ApiError> {
        let sessions = csv(self.sessions.as_ref(), |s| {
            s.parse::<DecimalU64>()
                .map(DecimalU64::get)
                .map_err(|_| format!("`{s}` is not a session id"))
        })
        .map_err(ApiError::bad_request)?;
        let kinds = csv(self.kinds.as_ref(), memory_kind).map_err(ApiError::bad_request)?;
        let memory_ids = csv(self.memories.as_ref(), |id| {
            MemoryIdText::parse(id)
                .map(MemoryIdText::wire)
                .map_err(String::from)
        })
        .map_err(ApiError::bad_request)?;
        let (cursor_field, cursor) = match resume_from {
            Some(value) => ("Last-Event-ID", Some(value)),
            None => ("from_cursor", self.from_cursor.as_deref()),
        };
        let from_cursor = cursor
            .map(parse_cursor)
            .transpose()
            .map_err(|message| ApiError::invalid_field(cursor_field, &message))?;

        Ok(SubscribeRequest {
            filter: SubscriptionFilter {
                session_filter: sessions,
                kinds,
                similar_to: None,
                // The caller's own space, NAMED — not `None`.
                //
                // `None` or an empty list means "every space on the shard" to
                // Brain, which is a cross-tenant feed; Brain refuses it with
                // `filter.spaces must name only the effective space`. Sending
                // `None` and trusting `act_as` to narrow it, as this did, was
                // backwards: `act_as` says who the caller IS, and this filter
                // says what they may watch. The space is taken from the
                // connection Brain resolved, never from the query.
                spaces: Some(vec![space_id]),
                memory_ids,
            },
            include_history: self.include_history,
            from_cursor,
            max_inflight: self.max_inflight.unwrap_or(DEFAULT_MAX_INFLIGHT),
            act_as: None,
        })
    }
}

fn parse_cursor(value: &str) -> Result<SubscriptionCursor, String> {
    const INVALID: &str = "invalid subscription cursor";
    let (generation, position) = value.split_once(':').ok_or(INVALID)?;
    if generation.len() != 36 || !generation.is_ascii() || position.len() > 20 {
        return Err(INVALID.into());
    }
    let cursor = SubscriptionCursor {
        generation: UuidText::parse(generation).map_err(|_| INVALID)?.bytes(),
        position: position.parse().map_err(|_| INVALID)?,
    };
    if format_cursor(cursor) != value {
        return Err(INVALID.into());
    }
    Ok(cursor)
}

pub fn format_cursor(cursor: SubscriptionCursor) -> String {
    format!(
        "{}:{}",
        UuidText::render(&cursor.generation),
        cursor.position
    )
}

/// A change event carried a value outside the set the engine's contract
/// defines. The event is an engine fault: it is never rendered, and the value
/// never reaches the subscriber.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UnrecognisedEngineValue {
    field: &'static str,
    raw: u8,
}

impl UnrecognisedEngineValue {
    const fn new(field: &'static str, raw: u8) -> Self {
        Self { field, raw }
    }

    /// The event field that carried the value.
    pub const fn field(&self) -> &'static str {
        self.field
    }

    /// The value the engine sent, for the operator's log only.
    pub const fn raw(&self) -> u8 {
        self.raw
    }
}

impl fmt::Display for UnrecognisedEngineValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "the engine sent an unrecognised `{}`", self.field)
    }
}

impl std::error::Error for UnrecognisedEngineValue {}

/// The snake_case label of a business event type.
fn event_type_str(t: EventType) -> &'static str {
    match t {
        EventType::Lifecycle => "lifecycle",
        EventType::Lagged => "lagged",
        EventType::Encoded => "encoded",
        EventType::Forgotten => "forgotten",
        EventType::Superseded => "superseded",
        EventType::Restored => "restored",
        EventType::Reclaimed => "reclaimed",
        EventType::KindChanged => "kind_changed",
        EventType::EntityCreated => "entity_created",
        EventType::EntityUpdated => "entity_updated",
        EventType::EntityRenamed => "entity_renamed",
        EventType::EntityMerged => "entity_merged",
        EventType::EntityUnmerged => "entity_unmerged",
        EventType::EntityTombstoned => "entity_tombstoned",
        EventType::StatementCreated => "statement_created",
        EventType::StatementSuperseded => "statement_superseded",
        EventType::StatementTombstoned => "statement_tombstoned",
        EventType::RelationCreated => "relation_created",
        EventType::RelationSuperseded => "relation_superseded",
        EventType::RelationTombstoned => "relation_tombstoned",
        EventType::SchemaUpdated => "schema_updated",
        EventType::EdgeAdded => "edge_added",
        EventType::EdgeRemoved => "edge_removed",
        EventType::EdgeSuperseded => "edge_superseded",
    }
}

/// The typed-graph detail on an event, tagged by `type`.
///
/// Mapped variant by variant rather than passed through as an opaque blob:
/// these carry the ids a subscriber acts on, and a change feed whose graph
/// events are untyped JSON is one a client has to guess its way through.
#[derive(Debug, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum GraphEventDto {
    EntityCreated {
        entity_id: String,
        entity_type_id: u32,
        canonical_name: String,
    },
    EntityUpdated {
        entity_id: String,
        entity_type_id: u32,
        /// The entity's canonical name, or `null` when every subject who
        /// named it has been erased. A subscriber keying a display cache on
        /// this must key on `entity_id` and treat `null` as "the name is
        /// gone", not as a rename to the empty string.
        canonical_name: Option<String>,
        embedding_version_changed: bool,
    },
    EntityRenamed {
        entity_id: String,
        /// The name the entity carried before the rename, or `null` when
        /// that spelling is no longer readable.
        old_canonical_name: Option<String>,
        /// The name it carries after, or `null` when no readable spelling is
        /// left. **Do not fall back to the old name on `null`**: the entity
        /// is unnamed, not unchanged.
        new_canonical_name: Option<String>,
        old_moved_to_alias: bool,
    },
    EntityMerged {
        survivor: String,
        merged: String,
        audit_id: String,
        confidence: f32,
        statements_rerouted: u32,
        relations_rerouted: u32,
    },
    EntityUnmerged {
        restored_entity_id: String,
        from_survivor: String,
        audit_id: String,
    },
    EntityTombstoned {
        entity_id: String,
        reason: String,
    },
    StatementCreated {
        statement_id: String,
        /// The statement kind's name, as `kind` on a statement read.
        kind: &'static str,
        subject: String,
        predicate: String,
        confidence: f32,
        /// `negative`: the source denies the statement.
        polarity: Polarity,
    },
    StatementSuperseded {
        old_statement_id: String,
        new_statement_id: String,
        chain_root: String,
    },
    StatementTombstoned {
        statement_id: String,
        reason: String,
    },
    RelationCreated {
        relation_id: String,
        relation_type: String,
        from: String,
        to: String,
    },
    RelationSuperseded {
        old_relation_id: String,
        new_relation_id: String,
    },
    RelationTombstoned {
        relation_id: String,
        reason: String,
    },
    SchemaUpdated {
        namespace: String,
        from_version: u32,
        to_version: u32,
    },
}

impl TryFrom<GraphEventPayload> for GraphEventDto {
    type Error = UnrecognisedEngineValue;

    fn try_from(p: GraphEventPayload) -> Result<Self, Self::Error> {
        Ok(match p {
            GraphEventPayload::EntityCreated(e) => Self::EntityCreated {
                entity_id: UuidText::render(&e.entity_id),
                entity_type_id: e.entity_type_id,
                canonical_name: e.canonical_name,
            },
            GraphEventPayload::EntityUpdated(e) => Self::EntityUpdated {
                entity_id: UuidText::render(&e.entity_id),
                entity_type_id: e.entity_type_id,
                canonical_name: e.canonical_name,
                embedding_version_changed: e.embedding_version_changed,
            },
            GraphEventPayload::EntityRenamed(e) => Self::EntityRenamed {
                entity_id: UuidText::render(&e.entity_id),
                old_canonical_name: e.old_canonical_name,
                new_canonical_name: e.new_canonical_name,
                old_moved_to_alias: e.old_moved_to_alias,
            },
            GraphEventPayload::EntityMerged(e) => Self::EntityMerged {
                survivor: UuidText::render(&e.survivor),
                merged: UuidText::render(&e.merged),
                audit_id: UuidText::render(&e.audit_id),
                confidence: e.confidence,
                statements_rerouted: e.statements_rerouted,
                relations_rerouted: e.relations_rerouted,
            },
            GraphEventPayload::EntityUnmerged(e) => Self::EntityUnmerged {
                restored_entity_id: UuidText::render(&e.restored_entity_id),
                from_survivor: UuidText::render(&e.from_survivor),
                audit_id: UuidText::render(&e.audit_id),
            },
            GraphEventPayload::EntityTombstoned(e) => Self::EntityTombstoned {
                entity_id: UuidText::render(&e.entity_id),
                reason: e.reason,
            },
            GraphEventPayload::StatementCreated(e) => Self::StatementCreated {
                statement_id: UuidText::render(&e.statement_id),
                kind: statement_kind_name(e.kind)?,
                subject: UuidText::render(&e.subject),
                predicate: e.predicate,
                confidence: e.confidence,
                polarity: e.polarity,
            },
            GraphEventPayload::StatementSuperseded(e) => Self::StatementSuperseded {
                old_statement_id: UuidText::render(&e.old_statement_id),
                new_statement_id: UuidText::render(&e.new_statement_id),
                chain_root: UuidText::render(&e.chain_root),
            },
            GraphEventPayload::StatementTombstoned(e) => Self::StatementTombstoned {
                statement_id: UuidText::render(&e.statement_id),
                reason: e.reason,
            },
            GraphEventPayload::RelationCreated(e) => Self::RelationCreated {
                relation_id: UuidText::render(&e.relation_id),
                relation_type: e.relation_type,
                from: UuidText::render(&e.from),
                to: UuidText::render(&e.to),
            },
            GraphEventPayload::RelationSuperseded(e) => Self::RelationSuperseded {
                old_relation_id: UuidText::render(&e.old_relation_id),
                new_relation_id: UuidText::render(&e.new_relation_id),
            },
            GraphEventPayload::RelationTombstoned(e) => Self::RelationTombstoned {
                relation_id: UuidText::render(&e.relation_id),
                reason: e.reason,
            },
            GraphEventPayload::SchemaUpdated(e) => Self::SchemaUpdated {
                namespace: e.namespace,
                from_version: e.from_version,
                to_version: e.to_version,
            },
        })
    }
}

/// The 1-based statement-kind byte a `statement_created` event carries, named
/// as a statement read names it. Bytes above the built-in kinds are custom
/// kinds; `0` names no kind and is an engine fault.
fn statement_kind_name(raw: u8) -> Result<&'static str, UnrecognisedEngineValue> {
    Ok(match raw {
        0 => return Err(UnrecognisedEngineValue::new("statement kind", raw)),
        1 => "fact",
        2 => "preference",
        3 => "event",
        4 => "attribute",
        5 => "relation",
        6 => "directive",
        _ => "custom",
    })
}

/// What an end of a memory-graph edge is.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum EdgeEndKindDto {
    Memory,
    Entity,
}

impl TryFrom<u8> for EdgeEndKindDto {
    type Error = UnrecognisedEngineValue;

    fn try_from(raw: u8) -> Result<Self, Self::Error> {
        match raw {
            0 => Ok(Self::Memory),
            1 => Ok(Self::Entity),
            _ => Err(UnrecognisedEngineValue::new("edge end kind", raw)),
        }
    }
}

impl EdgeEndKindDto {
    /// The id of an end of this kind: a memory id is a decimal string, an
    /// entity id a UUID.
    fn id(self, raw: &[u8; 16]) -> String {
        match self {
            Self::Memory => MemoryIdText::render(raw),
            Self::Entity => UuidText::render(raw),
        }
    }
}

/// Whether a caller asserted an edge or Brain derived it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum EdgeOriginDto {
    Explicit,
    AutoDerived,
}

impl TryFrom<u8> for EdgeOriginDto {
    type Error = UnrecognisedEngineValue;

    fn try_from(raw: u8) -> Result<Self, Self::Error> {
        match raw {
            0 => Ok(Self::Explicit),
            1 => Ok(Self::AutoDerived),
            _ => Err(UnrecognisedEngineValue::new("edge origin", raw)),
        }
    }
}

/// The name of an edge event's kind: a memory↔memory link name
/// (`caused` … `continued_by`), `mentions`, or `relation` for a typed relation,
/// whose type is `relation_type_id`. A tag or link byte outside those is an
/// engine fault.
fn edge_event_kind(tag: u8, byte: u8) -> Result<&'static str, UnrecognisedEngineValue> {
    Ok(match tag {
        0 => match byte {
            0 => EdgeKindName::of(EdgeKindWire::Caused),
            1 => EdgeKindName::of(EdgeKindWire::FollowedBy),
            2 => EdgeKindName::of(EdgeKindWire::DerivedFrom),
            3 => EdgeKindName::of(EdgeKindWire::SimilarTo),
            4 => EdgeKindName::of(EdgeKindWire::Contradicts),
            5 => EdgeKindName::of(EdgeKindWire::Supports),
            6 => EdgeKindName::of(EdgeKindWire::References),
            7 => EdgeKindName::of(EdgeKindWire::PartOf),
            8 => EdgeKindName::of(EdgeKindWire::Supersedes),
            9 => EdgeKindName::of(EdgeKindWire::ContinuedBy),
            _ => return Err(UnrecognisedEngineValue::new("edge kind", byte)),
        },
        1 => "mentions",
        2 => "relation",
        _ => return Err(UnrecognisedEngineValue::new("edge kind tag", tag)),
    })
}

/// A memory-graph edge event.
#[derive(Debug, Serialize)]
pub struct EdgeEventDto {
    pub from_kind: EdgeEndKindDto,
    /// A memory id (decimal) or an entity id (UUID), per `from_kind`.
    pub from_id: String,
    pub to_kind: EdgeEndKindDto,
    /// A memory id (decimal) or an entity id (UUID), per `to_kind`.
    pub to_id: String,
    /// `caused` | `followed_by` | `derived_from` | `similar_to` |
    /// `contradicts` | `supports` | `references` | `part_of` | `supersedes` |
    /// `continued_by` | `mentions` | `relation`.
    pub kind: &'static str,
    pub relation_type_id: Option<u32>,
    pub weight: f32,
    pub relation_id: Option<String>,
    pub superseded_relation_id: Option<String>,
    pub origin: EdgeOriginDto,
}

impl TryFrom<EdgeEventPayload> for EdgeEventDto {
    type Error = UnrecognisedEngineValue;

    fn try_from(e: EdgeEventPayload) -> Result<Self, Self::Error> {
        let from_kind = EdgeEndKindDto::try_from(e.from_kind)?;
        let to_kind = EdgeEndKindDto::try_from(e.to_kind)?;
        Ok(Self {
            from_kind,
            from_id: from_kind.id(&e.from_id),
            to_kind,
            to_id: to_kind.id(&e.to_id),
            kind: edge_event_kind(e.edge_kind_tag, e.edge_kind_byte)?,
            relation_type_id: e.relation_type_id,
            weight: e.weight,
            relation_id: e.relation_id.as_ref().map(UuidText::render),
            superseded_relation_id: e.superseded_relation_id.as_ref().map(UuidText::render),
            origin: EdgeOriginDto::try_from(e.origin)?,
        })
    }
}

/// One change-feed event — the body of an SSE `data:` frame.
#[derive(Debug, Serialize)]
pub struct SubscriptionEventDto {
    pub event_type: &'static str,
    /// Decimal string: a memory id exceeds the JS safe-integer range.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub memory_id: Option<String>,
    /// Session ID as a decimal string; `null` when the event carries no session.
    pub session_id: Option<String>,
    pub text: String,
    pub kind: MemoryKindDto,
    pub salience: f32,
    pub timestamp_unix_nanos: u64,
    /// WAL position of the business event as a decimal string.
    pub lsn: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub graph: Option<GraphEventDto>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub edge: Option<EdgeEventDto>,
}

impl SubscriptionEventDto {
    /// The feed body of a business event.
    ///
    /// # Errors
    /// The event's graph or edge detail carries a value outside the engine's
    /// contract; the event is an engine fault and is not rendered.
    pub fn from_business(e: SubscriptionEvent) -> Result<Self, UnrecognisedEngineValue> {
        Ok(Self {
            event_type: event_type_str(e.event_type),
            memory_id: e.memory_id.map(|id| id.to_string()),
            session_id: crate::dto::session::row_session_id(e.session_id),
            text: e.text,
            kind: MemoryKindDto::from(e.kind),
            salience: e.salience,
            timestamp_unix_nanos: e.timestamp_unix_nanos,
            lsn: e.lsn.to_string(),
            graph: e.graph_payload.map(GraphEventDto::try_from).transpose()?,
            edge: e.edge_payload.map(EdgeEventDto::try_from).transpose()?,
        })
    }
}

#[derive(Debug, Serialize)]
pub struct LifecycleEventDto {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub memory_id: Option<String>,
    pub position: String,
    pub write_lsn: String,
    pub member: u32,
    pub attempt: String,
    pub state: LifecycleStateDto,
}

impl From<LifecycleEvent> for LifecycleEventDto {
    fn from(event: LifecycleEvent) -> Self {
        Self {
            memory_id: event.memory_id.map(|id| id.to_string()),
            position: event.cursor.position.to_string(),
            write_lsn: event.write_lsn.to_string(),
            member: event.member,
            attempt: event.attempt.to_string(),
            state: event.state.into(),
        }
    }
}

#[derive(Debug, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum LifecycleStateDto {
    Accepted,
    RepairStarted,
    Queued {
        obligation: LifecycleObligationDto,
    },
    Started {
        obligation: LifecycleObligationDto,
    },
    Retrying {
        obligation: LifecycleObligationDto,
    },
    Completed {
        obligation: LifecycleObligationDto,
        count: u64,
    },
    Skipped {
        obligation: LifecycleObligationDto,
    },
    Replaced {
        obligation: LifecycleObligationDto,
        replacement: LifecycleObligationDto,
    },
    /// A stage failed; the write will not settle in this attempt.
    /// Independent stages may still drain.
    Failed {
        stage: &'static str,
        cause: &'static str,
    },
    /// The attempt ended with all required work complete.
    Settled,
    /// The attempt ended with nothing outstanding and a stage failure
    /// recorded, the failure named here; only an operator repair continues
    /// the write.
    Halted {
        stage: &'static str,
        cause: &'static str,
    },
    HistoryChanged {
        ordinal: u16,
    },
}

impl From<LifecycleState> for LifecycleStateDto {
    fn from(state: LifecycleState) -> Self {
        match state {
            LifecycleState::Accepted => Self::Accepted,
            LifecycleState::RepairStarted => Self::RepairStarted,
            LifecycleState::Queued { obligation } => Self::Queued {
                obligation: obligation.into(),
            },
            LifecycleState::Started { obligation } => Self::Started {
                obligation: obligation.into(),
            },
            LifecycleState::Retrying { obligation } => Self::Retrying {
                obligation: obligation.into(),
            },
            LifecycleState::Completed {
                obligation, count, ..
            } => Self::Completed {
                obligation: obligation.into(),
                count,
            },
            LifecycleState::Skipped { obligation } => Self::Skipped {
                obligation: obligation.into(),
            },
            LifecycleState::Replaced {
                obligation,
                replacement,
            } => Self::Replaced {
                obligation: obligation.into(),
                replacement: replacement.into(),
            },
            LifecycleState::Failed { stage, cause } => Self::Failed {
                stage: lifecycle_stage_str(stage),
                cause: lifecycle_failure_cause_str(cause),
            },
            LifecycleState::HistoryChanged { ordinal } => Self::HistoryChanged { ordinal },
            LifecycleState::Settled => Self::Settled,
            LifecycleState::Halted { stage, cause } => Self::Halted {
                stage: lifecycle_stage_str(stage),
                cause: lifecycle_failure_cause_str(cause),
            },
        }
    }
}

#[derive(Debug, Serialize)]
pub struct LifecycleObligationDto {
    pub stage: &'static str,
    pub item: String,
    pub token: String,
}

impl From<LifecycleObligation> for LifecycleObligationDto {
    fn from(obligation: LifecycleObligation) -> Self {
        Self {
            stage: lifecycle_stage_str(obligation.stage),
            item: UuidText::render(&obligation.item),
            token: obligation.token.to_string(),
        }
    }
}

fn lifecycle_stage_str(stage: LifecycleStage) -> &'static str {
    match stage {
        LifecycleStage::Extraction => "extraction",
        LifecycleStage::EntityResolution => "entity_resolution",
        LifecycleStage::StatementIndexing => "statement_indexing",
        LifecycleStage::LexicalPublication => "lexical_publication",
        LifecycleStage::StatementVectors => "statement_vectors",
        LifecycleStage::AutoEdges => "auto_edges",
        LifecycleStage::TemporalEdges => "temporal_edges",
        LifecycleStage::Embedding => "embedding",
    }
}

fn lifecycle_failure_cause_str(cause: LifecycleFailureCause) -> &'static str {
    match cause {
        LifecycleFailureCause::PermanentProviderFailure => "permanent_provider_failure",
        LifecycleFailureCause::RetryExhausted => "retry_exhausted",
        LifecycleFailureCause::PublicationFailed => "publication_failed",
        LifecycleFailureCause::InvalidData => "invalid_data",
    }
}

#[derive(Debug, Serialize)]
pub struct SupersededEventDto {
    pub memory_id: String,
    pub superseded_by: String,
}

impl From<SupersededEvent> for SupersededEventDto {
    fn from(event: SupersededEvent) -> Self {
        Self {
            memory_id: event.memory_id.to_string(),
            superseded_by: event.superseded_by.to_string(),
        }
    }
}

#[derive(Debug, Serialize)]
pub struct ForgottenEventDto {
    memory_id: String,
    mode: &'static str,
}

impl From<ForgottenEvent> for ForgottenEventDto {
    fn from(event: ForgottenEvent) -> Self {
        Self {
            memory_id: event.memory_id.to_string(),
            mode: match event.mode {
                ForgetMode::Soft => "soft",
                ForgetMode::Hard => "hard",
            },
        }
    }
}

#[derive(Debug, Serialize)]
pub struct RestoredEventDto {
    pub memory_id: String,
}

impl From<RestoredEvent> for RestoredEventDto {
    fn from(event: RestoredEvent) -> Self {
        Self {
            memory_id: event.memory_id.to_string(),
        }
    }
}

#[derive(Debug, Serialize)]
pub struct LaggedEventDto {
    pub first_missed: String,
    pub last_missed: String,
}

impl From<LaggedEvent> for LaggedEventDto {
    fn from(event: LaggedEvent) -> Self {
        Self {
            first_missed: event.first_missed.to_string(),
            last_missed: event.last_missed.to_string(),
        }
    }
}

/// Live business events the reader lost by falling behind the live feed.
/// The live feed has no replay; the frame's id is the journal cursor already
/// reached.
#[derive(Debug, Serialize)]
pub struct LiveLaggedEventDto {
    pub missed: String,
}

impl From<LiveLaggedEvent> for LiveLaggedEventDto {
    fn from(event: LiveLaggedEvent) -> Self {
        Self {
            missed: event.missed.to_string(),
        }
    }
}

/// The last journal cursor forwarded before the stream closed.
#[derive(Debug, Serialize)]
pub struct SubscriptionClosedDto {
    pub final_cursor: Option<String>,
    /// Why the feed ended: `unsubscribed`, `ended` or `error`.
    pub reason: &'static str,
}

#[cfg(test)]
mod subscribe_tests {
    use super::*;
    use brain_db_sdk::wire::types::{EntityCreatedEvent, MemoryKindWire, StatementCreatedEvent};

    fn query() -> SubscribeQuery {
        SubscribeQuery::default()
    }

    #[test]
    fn the_embedding_stage_is_named_embedding_on_the_lifecycle_feed() {
        assert_eq!(lifecycle_stage_str(LifecycleStage::Embedding), "embedding");
    }

    #[test]
    fn filters_parse_as_comma_separated_lists() {
        let q = SubscribeQuery {
            sessions: Some("1, 2 ,3".into()),
            kinds: Some("semantic,consolidated".into()),
            memories: Some("7".into()),
            ..query()
        };
        let req = q.to_request([7u8; 16], None).unwrap();
        assert_eq!(req.filter.session_filter.unwrap(), vec![1, 2, 3]);
        assert_eq!(
            req.filter.kinds.unwrap(),
            vec![MemoryKindWire::Semantic, MemoryKindWire::Consolidated],
        );
        assert_eq!(req.filter.memory_ids.unwrap().len(), 1);
    }

    #[test]
    fn sessions_require_canonical_decimal_ids() {
        let mut q = SubscribeQuery {
            sessions: Some("7,08".into()),
            ..query()
        };
        assert!(q.to_request([7u8; 16], None).is_err());

        q.sessions = Some("7,8".into());
        let req = q.to_request([7u8; 16], None).unwrap();
        assert_eq!(req.filter.session_filter.as_deref(), Some(&[7, 8][..]));
    }

    #[test]
    fn an_empty_filter_list_is_no_filter_rather_than_an_empty_one() {
        // `?sessions=` must not mean "no sessions match", which would produce
        // a feed that is silently always empty.
        let req = SubscribeQuery {
            sessions: Some(",, ".into()),
            ..query()
        }
        .to_request([7u8; 16], None)
        .unwrap();
        assert!(req.filter.session_filter.is_none());
    }

    #[test]
    fn the_feed_names_the_caller_s_own_space_and_only_that() {
        let req = query().to_request([7u8; 16], None).unwrap();
        // `None` means "every space on the shard" to Brain — a cross-tenant
        // feed, which it refuses with `filter.spaces must name only the
        // effective space`. Caught live; this pins the fix.
        assert_eq!(req.filter.spaces.as_deref(), Some(&[[7u8; 16]][..]));
    }

    #[test]
    fn last_event_id_wins_over_the_from_cursor_still_in_the_url() {
        let initial = SubscriptionCursor {
            generation: [7u8; 16],
            position: 10,
        };
        let resumed = SubscriptionCursor {
            position: 99,
            ..initial
        };
        let q = SubscribeQuery {
            from_cursor: Some(format_cursor(initial)),
            ..query()
        };
        assert_eq!(
            q.to_request([7u8; 16], Some(&format_cursor(resumed)))
                .unwrap()
                .from_cursor,
            Some(resumed)
        );
        assert_eq!(
            q.to_request([7u8; 16], None).unwrap().from_cursor,
            Some(initial)
        );
    }

    #[test]
    fn inflight_defaults_and_forwards() {
        assert_eq!(
            query().to_request([7u8; 16], None).unwrap().max_inflight,
            DEFAULT_MAX_INFLIGHT
        );
        assert_eq!(
            SubscribeQuery {
                max_inflight: Some(1_000_000),
                ..query()
            }
            .to_request([7u8; 16], None)
            .unwrap()
            .max_inflight,
            1_000_000
        );
    }

    #[test]
    fn an_unknown_kind_is_rejected_rather_than_ignored() {
        assert!(
            SubscribeQuery {
                kinds: Some("telepathic".into()),
                ..query()
            }
            .to_request([7u8; 16], None)
            .is_err(),
            "silently dropping it would give a feed that quietly filters \
             nothing the caller asked for"
        );
    }

    fn event(t: EventType) -> SubscriptionEvent {
        SubscriptionEvent {
            event_type: t,
            memory_id: Some(u128::MAX),
            session_id: 1,
            text: "hello".into(),
            kind: MemoryKindWire::Semantic,
            salience: 0.5,
            timestamp_unix_nanos: 7,
            lsn: 42,
            graph_payload: None,
            edge_payload: None,
            journal: None,
        }
    }

    #[test]
    fn feed_ids_and_lsn_are_decimal_strings() {
        let dto = SubscriptionEventDto::from_business(event(EventType::Encoded)).unwrap();
        assert_eq!(dto.memory_id, Some(u128::MAX.to_string()));
        assert_eq!(dto.event_type, "encoded");
        let json = serde_json::to_value(dto).unwrap();
        assert_eq!(json["session_id"], "1");
        assert_eq!(json["lsn"], "42");
        assert_eq!(json["timestamp_unix_nanos"], 7);
    }

    #[test]
    fn forgotten_frame_renders_memory_id_and_mode() {
        let cursor = SubscriptionCursor {
            generation: [7; 16],
            position: 12,
        };
        for (mode, expected_mode) in [(ForgetMode::Soft, "soft"), (ForgetMode::Hard, "hard")] {
            let event = ForgottenEvent {
                cursor,
                memory_id: u128::MAX,
                mode,
            };
            let json = serde_json::to_value(ForgottenEventDto::from(event)).unwrap();
            assert_eq!(
                json,
                serde_json::json!({"memory_id": u128::MAX.to_string(), "mode": expected_mode})
            );
        }
    }

    #[test]
    fn lagged_event_omits_memory_id() {
        let cursor = SubscriptionCursor {
            generation: [7; 16],
            position: 12,
        };
        let lagged = LaggedEvent {
            cursor,
            first_missed: 10,
            last_missed: 12,
        };
        let json = serde_json::to_value(LaggedEventDto::from(lagged)).unwrap();
        assert_eq!(
            json,
            serde_json::json!({"first_missed": "10", "last_missed": "12"})
        );

        let mut event = event(EventType::Lagged);
        event.memory_id = None;
        let json =
            serde_json::to_value(SubscriptionEventDto::from_business(event).unwrap()).unwrap();
        assert!(json.get("memory_id").is_none());
    }

    #[test]
    fn lifecycle_events_use_decimal_ids_named_stages_and_numeric_counts() {
        let mut event = LifecycleEvent {
            cursor: SubscriptionCursor {
                generation: [7; 16],
                position: 12,
            },
            memory_id: Some(u128::MAX),
            write_lsn: 10,
            member: 0,
            attempt: 1,
            state: LifecycleState::Completed {
                obligation: LifecycleObligation {
                    stage: LifecycleStage::StatementVectors,
                    item: [0; 16],
                    token: 1,
                },
                count: 3,
                extracted: None,
            },
        };
        let json = serde_json::to_value(LifecycleEventDto::from(event)).unwrap();
        assert_eq!(json["memory_id"], u128::MAX.to_string());
        assert_eq!(json["state"]["obligation"]["stage"], "statement_vectors");
        assert_eq!(json["state"]["count"], 3);

        event.memory_id = None;
        event.state = LifecycleState::Failed {
            stage: LifecycleStage::EntityResolution,
            cause: LifecycleFailureCause::RetryExhausted,
        };
        let json = serde_json::to_value(LifecycleEventDto::from(event)).unwrap();
        assert!(json.get("memory_id").is_none());
        assert_eq!(json["state"]["state"], "failed");
        assert_eq!(json["state"]["stage"], "entity_resolution");
        assert_eq!(json["state"]["cause"], "retry_exhausted");
    }

    #[test]
    fn a_halted_write_names_its_failure_in_snake_case() {
        let event = LifecycleEvent {
            cursor: SubscriptionCursor {
                generation: [7; 16],
                position: 13,
            },
            memory_id: Some(42),
            write_lsn: 10,
            member: 0,
            attempt: 1,
            state: LifecycleState::Halted {
                stage: LifecycleStage::StatementVectors,
                cause: LifecycleFailureCause::PermanentProviderFailure,
            },
        };
        let json = serde_json::to_value(LifecycleEventDto::from(event)).unwrap();
        assert_eq!(
            json["state"],
            serde_json::json!({
                "state": "halted",
                "stage": "statement_vectors",
                "cause": "permanent_provider_failure",
            })
        );
    }

    #[test]
    fn graph_events_are_typed_not_opaque() {
        let mut e = event(EventType::EntityCreated);
        e.graph_payload = Some(GraphEventPayload::EntityCreated(EntityCreatedEvent {
            entity_id: [3u8; 16],
            entity_type_id: 1,
            canonical_name: "Ada".into(),
        }));
        let json = serde_json::to_value(SubscriptionEventDto::from_business(e).unwrap()).unwrap();
        // Tagged by `type`, with the variant's own fields beside it — a
        // subscriber acts on these ids, so they are mapped rather than
        // handed over as an untyped blob.
        assert_eq!(json["graph"]["type"], "entity_created");
        assert_eq!(json["graph"]["canonical_name"], "Ada");
        assert!(json["graph"]["entity_id"].as_str().unwrap().contains('-'));
        assert_eq!(json["kind"], "semantic");
    }

    #[test]
    fn a_statement_created_event_names_its_kind() {
        let mut e = event(EventType::StatementCreated);
        e.graph_payload = Some(GraphEventPayload::StatementCreated(StatementCreatedEvent {
            statement_id: [3u8; 16],
            kind: 2,
            subject: [4u8; 16],
            predicate: "brain:prefers".into(),
            confidence: 0.9,
            polarity: Polarity::Negative,
        }));
        let json = serde_json::to_value(SubscriptionEventDto::from_business(e).unwrap()).unwrap();
        assert_eq!(json["graph"]["kind"], "preference");
        assert_eq!(json["graph"]["polarity"], "negative");
    }

    #[test]
    fn every_statement_kind_byte_is_named_and_zero_is_an_engine_fault() {
        for (raw, name) in [
            (1, "fact"),
            (2, "preference"),
            (3, "event"),
            (4, "attribute"),
            (5, "relation"),
            (6, "directive"),
            (7, "custom"),
            (u8::MAX, "custom"),
        ] {
            assert_eq!(statement_kind_name(raw), Ok(name), "statement kind {raw}");
        }
        assert_eq!(
            statement_kind_name(0),
            Err(UnrecognisedEngineValue::new("statement kind", 0))
        );
    }

    #[test]
    fn a_statement_created_event_without_a_kind_is_refused_not_rendered() {
        let mut e = event(EventType::StatementCreated);
        e.graph_payload = Some(GraphEventPayload::StatementCreated(StatementCreatedEvent {
            statement_id: [3u8; 16],
            kind: 0,
            subject: [4u8; 16],
            predicate: "brain:prefers".into(),
            confidence: 0.9,
            polarity: Polarity::Positive,
        }));
        let fault = SubscriptionEventDto::from_business(e).unwrap_err();
        assert_eq!(fault.field(), "statement kind");
        assert!(
            !fault.to_string().contains('0'),
            "the subscriber-facing text never carries the engine's value"
        );
    }

    #[test]
    fn an_edge_event_names_its_ends_kind_and_origin() {
        let mut memory = [0u8; 16];
        memory[15] = 42;
        let mut e = event(EventType::EdgeAdded);
        e.edge_payload = Some(EdgeEventPayload {
            from_kind: 0,
            from_id: memory,
            to_kind: 1,
            to_id: [5u8; 16],
            edge_kind_tag: 1,
            edge_kind_byte: 0,
            relation_type_id: None,
            weight: 1.0,
            relation_id: None,
            superseded_relation_id: None,
            origin: 1,
        });
        let json = serde_json::to_value(SubscriptionEventDto::from_business(e).unwrap()).unwrap();
        let edge = &json["edge"];
        assert_eq!(edge["from_kind"], "memory");
        assert_eq!(edge["from_id"], "42", "a memory end is a decimal memory id");
        assert_eq!(edge["to_kind"], "entity");
        assert_eq!(edge["to_id"], "05050505-0505-0505-0505-050505050505");
        assert_eq!(edge["kind"], "mentions");
        assert_eq!(edge["origin"], "auto_derived");
        assert!(edge.get("edge_kind_tag").is_none() && edge.get("edge_kind_byte").is_none());

        assert_eq!(EdgeOriginDto::try_from(0), Ok(EdgeOriginDto::Explicit));
        assert_eq!(EdgeOriginDto::try_from(1), Ok(EdgeOriginDto::AutoDerived));
        assert_eq!(EdgeEndKindDto::try_from(0), Ok(EdgeEndKindDto::Memory));
        assert_eq!(EdgeEndKindDto::try_from(1), Ok(EdgeEndKindDto::Entity));
    }

    #[test]
    fn every_edge_kind_tag_and_link_byte_is_named() {
        for (byte, name) in [
            (0, "caused"),
            (1, "followed_by"),
            (2, "derived_from"),
            (3, "similar_to"),
            (4, "contradicts"),
            (5, "supports"),
            (6, "references"),
            (7, "part_of"),
            (8, "supersedes"),
            (9, "continued_by"),
        ] {
            assert_eq!(edge_event_kind(0, byte), Ok(name), "link byte {byte}");
        }
        assert_eq!(edge_event_kind(1, 0), Ok("mentions"));
        assert_eq!(edge_event_kind(2, 9), Ok("relation"));
    }

    #[test]
    fn an_edge_kind_outside_the_contract_is_an_engine_fault() {
        for byte in [10, 99, u8::MAX] {
            assert_eq!(
                edge_event_kind(0, byte),
                Err(UnrecognisedEngineValue::new("edge kind", byte)),
                "link byte {byte}"
            );
        }
        for tag in [3, 7, u8::MAX] {
            assert_eq!(
                edge_event_kind(tag, 0),
                Err(UnrecognisedEngineValue::new("edge kind tag", tag)),
                "tag {tag}"
            );
        }
        for raw in [2, 4, u8::MAX] {
            assert_eq!(
                EdgeEndKindDto::try_from(raw),
                Err(UnrecognisedEngineValue::new("edge end kind", raw))
            );
            assert_eq!(
                EdgeOriginDto::try_from(raw),
                Err(UnrecognisedEngineValue::new("edge origin", raw))
            );
        }
    }

    #[test]
    fn an_edge_event_with_an_unrecognised_value_is_refused_not_rendered() {
        let edge = EdgeEventPayload {
            from_kind: 0,
            from_id: [0u8; 16],
            to_kind: 1,
            to_id: [5u8; 16],
            edge_kind_tag: 0,
            edge_kind_byte: 0,
            relation_type_id: None,
            weight: 1.0,
            relation_id: None,
            superseded_relation_id: None,
            origin: 0,
        };
        let cases = [
            (
                EdgeEventPayload {
                    edge_kind_tag: 9,
                    ..edge
                },
                "edge kind tag",
            ),
            (
                EdgeEventPayload {
                    edge_kind_byte: 10,
                    ..edge
                },
                "edge kind",
            ),
            (
                EdgeEventPayload {
                    from_kind: 2,
                    ..edge
                },
                "edge end kind",
            ),
            (EdgeEventPayload { to_kind: 2, ..edge }, "edge end kind"),
            (EdgeEventPayload { origin: 2, ..edge }, "edge origin"),
        ];
        for (payload, field) in cases {
            let mut e = event(EventType::EdgeAdded);
            e.edge_payload = Some(payload);
            let fault = SubscriptionEventDto::from_business(e).unwrap_err();
            assert_eq!(fault.field(), field);
        }
        let mut e = event(EventType::EdgeAdded);
        e.edge_payload = Some(edge);
        assert!(SubscriptionEventDto::from_business(e).is_ok());
    }

    #[test]
    fn absent_payloads_are_omitted_not_nulled() {
        let json = serde_json::to_value(
            SubscriptionEventDto::from_business(event(EventType::Encoded)).unwrap(),
        )
        .unwrap();
        for key in ["graph", "edge"] {
            assert!(
                json.get(key).is_none(),
                "`{key}` should be absent on an event that has none"
            );
        }
    }

    #[test]
    fn the_terminal_event_hands_back_where_the_feed_stopped() {
        let json = serde_json::to_value(SubscriptionClosedDto {
            final_cursor: Some("07070707-0707-0707-0707-070707070707:99".into()),
            reason: "unsubscribed",
        })
        .unwrap();
        // This is what makes the next connection resume exactly rather than
        // guess, since unsubscribe is a client disconnect.
        assert_eq!(
            json["final_cursor"],
            "07070707-0707-0707-0707-070707070707:99"
        );
        assert_eq!(json["reason"], "unsubscribed");
    }
}
