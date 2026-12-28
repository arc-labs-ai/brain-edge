//! Memory verbs: encode / recall / forget.

// The DTOs below mirror the HTTP contract one-for-one: the JSON field names are
// the API, and `tools/http_manifest.py` emits every one of them — with its type
// and serde attributes — into `contract/http-routes.json`, which the three SDK
// clients are checked against. A doc comment on each of ~312 fields would
// restate the field name; the ones that carry meaning beyond their name have
// one written below.
#![allow(missing_docs)]

use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use brain_db_sdk::wire::types::{
    AgentKindWire, PremiseBasisWire, PremiseClaimWire, PremiseContradictionWire,
    PremiseExtractionWire, PremiseMemoryWire, PremiseStateWire, PremiseUnknownWire, PremiseWire,
};
use brain_db_sdk::wire::types::{
    AnchorOffsetView, AnchorRelation, AssertionFallbackView, AssertionFillerView,
    AssertionInspectRow, AssertionInspectView, AssertionKind, AssertionLinkView,
    AssertionPredicateView, AssertionProperty, AssertionTimeAnchorView, AssertionTimeBound,
    AssertionTimeView, AssertionValueView, Attachment, AttributionAgent, AttributionBasis,
    AttributionView, Audience, Citation, CivilDateTime, CreatedAt, LinkKind, Modality, Polarity,
    PromotedAssertion, PromotedTime, QuantityBoundView, QuantityOfView, QuantityRefView,
    QuantitySpans, QuantityUnit, QuantityValue, QuantityView, QuestionView, Recurrence,
    ReferenceBasis, RoleReferenceView, SegmentSource, Source, SourceContext, SourceKindWire, Span,
    StructuralSlot, TimePoint, TimePrecision, Zone,
};
use brain_db_sdk::wire::types::{
    AnswerShapeWire, ClaimStateWire, ClaimView, EdgeDirectionWire, EdgeView, EmptyReasonWire,
    EncodeGraphEdge, EncodeGraphNode, EncodeResponse, EncodeStageArtifact, EncodeStageGraph,
    EncodeStageKeywordField, EncodeStageRecord, EncodeTrace, EncodeTraceArtifacts,
    EncodeTraceStage, EncodeTraceStageStatus, EncodeVectorDirectRequest, ExchangeMember,
    ForgetResponse, Known, MatchedQuestion, MaterializeProceduralRequest,
    MaterializeProceduralResponse, MemoryEdgeWire, MemoryGetResponse, MemoryHistoryEntry,
    MemoryHistoryKind, MemoryHistoryRequest, MemoryHistoryResponse, MemoryInspectResponse,
    MemoryKindWire, MemoryLifecycleWire, MemoryListDirWire, MemoryListItem, MemoryListPipelineWire,
    MemoryListRequest, MemoryListResponseFrame, MemoryListSortWire, MemoryListStateWire,
    MemoryListTotalWire, MemoryPipelineDetailWire, MemoryPipelineWire, MemoryRelatedGroupKind,
    MemoryRelatedRequest, MemoryRelatedResponse, MemoryResult, MemoryRowCounts,
    MemorySimilarRequest, MemorySimilarResponse, MemorySourceWire, MemorySupersedeResponse,
    RankedItemKindWire, RecallCandidateKind, RecallDegradedWire, RecallRelevanceWire,
    RecallResponseFrame as RecallResponseFrameWire, RecallTimeWindowWire, RecallTrace,
    RecallTraceAssembly, RecallTraceCoverage, RecallTraceDiagnostics, RecallTraceDiskIvf,
    RecallTraceDropReason, RecallTraceDroppedId, RecallTraceFilterChain,
    RecallTraceIvfCacheTemperature, RecallTraceProjectorDropCause, RecallTraceReadStrategy,
    RecallTraceResolutionOutcome, RecallTraceRetrieverStatus, RecallTraceVectorPath,
    RecallTraceVectorPlan, RecallTraceVectorRegime, ReextractOutcome, ReextractResponse,
    ResolvedCell, RestoreOutcome, RestoreResponse, RetrieverNameWire, ShapeDispositionWire,
    StageKind, TraceModality, WaitMode, WantWire, WireMemoryId,
};
use brain_db_sdk::wire::types::{
    AssertionPathEdgeWire, AssertionTimeAnchor, AssertionTimeAxis, CitedAssertionTime,
    ClaimCurrencyWire, ClaimKindWire, ClaimRelationWire, ClaimSources, ClaimValueWire,
    EntityRefWire, HitClaim, MemberEvidenceWire, MemberRoleWire, PathCompletionWire,
    PathDirectionWire, PathEdgeEvidenceWire, PathEdgeWire, PathStopWire, PathView,
    ProjectedAssertionTime, PropertyCardinalityWire, RecallTraceEvidencePart, RecallTraceWalk,
    RelationClassWire, RelationRole, SetMemberWire, SetOccurrencesWire, SetReadingKindWire,
    SetReadingWire, SetSpanWire, SetTruncationWire, SetView,
};
use brain_db_sdk::wire::types::{
    CheckedAnswerWire, CheckedRowWire, CheckedSourcesWire, CheckedStopWire, CheckedValueWire,
};
use brain_db_sdk::wire::types::{
    EnrichedEntity as WireEnrichedEntity, EnrichedRelation as WireEnrichedRelation,
    EnrichedStatement as WireEnrichedStatement, GraphEnrichment as WireGraphEnrichment,
};
use brain_db_sdk::wire::types::{InspectCollectionKey, InspectCursor, MemoryInspectRequest};
use brain_db_sdk::wire::types::{
    MultihopRecallTrace, RecallTraceAdmission, RecallTraceClause, RecallTraceCosineScale,
    RecallTraceCoverageDecision, RecallTraceCoverageRow, RecallTraceDisposition,
    RecallTraceHitEvidence, RecallTraceHydration, RecallTraceHydrationOutcome, RecallTraceIdentity,
    RecallTraceLane, RecallTraceLaneBudget, RecallTraceOverlay, RecallTraceRanks,
    RecallTraceRelevance, RecallTraceSlot, RecallTraceSlotResolution, TraceCitation,
    TraceDocumentKind, TraceEvidenceId, TraceReadBackend, TraceSection, TraceSpan, TraceTimeBounds,
};
use serde::{Deserialize, Deserializer, Serialize, Serializer, de};

use crate::error::ApiError;
use crate::port::space_names::SpaceNames;

use super::receipt::{AssertionIdDto, DerivationReceiptDto, InspectPageDto, InspectReceiptDto};
use super::statement::StatementObjectDto;
use super::{DecimalU64, hex_decode, hex_encode, parse_memory_id, uuid_string};
use brain_db_sdk::wire::types::{
    InspectEntityWire, InspectIndexHoldsWire, InspectIndexNameWire, InspectIndexWire,
    InspectKeywordWire, InspectQuestionWire, InspectRelationStateWire, InspectRelationWire,
    InspectStatementWire, MemoryHistoryActorKind, MemoryInspectInclude, MemoryInspectSection,
    MemoryInspectSectionName, StatementKindWire,
};

// ---- names ----------------------------------------------------------------
//
// Every enumerated value on these routes is a lowercase snake_case name. A
// response value this build does not recognise is `unknown`; a request accepts
// exactly the names listed, and `unknown` is never a request value.

/// A memory's kind.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MemoryKindDto {
    Episodic,
    Semantic,
    Consolidated,
    Unknown,
}

impl From<MemoryKindWire> for MemoryKindDto {
    fn from(kind: MemoryKindWire) -> Self {
        match kind {
            MemoryKindWire::Episodic => Self::Episodic,
            MemoryKindWire::Semantic => Self::Semantic,
            MemoryKindWire::Consolidated => Self::Consolidated,
        }
    }
}

impl MemoryKindDto {
    /// The kind behind a stored kind byte.
    #[must_use]
    pub fn from_byte(byte: u8) -> Self {
        match byte {
            0 => Self::Episodic,
            1 => Self::Semantic,
            2 => Self::Consolidated,
            _ => Self::Unknown,
        }
    }
}

impl TryFrom<MemoryKindDto> for MemoryKindWire {
    type Error = String;

    fn try_from(kind: MemoryKindDto) -> Result<Self, Self::Error> {
        match kind {
            MemoryKindDto::Episodic => Ok(Self::Episodic),
            MemoryKindDto::Semantic => Ok(Self::Semantic),
            MemoryKindDto::Consolidated => Ok(Self::Consolidated),
            MemoryKindDto::Unknown => Err("`unknown` is not a memory kind".into()),
        }
    }
}

/// A memory's lifecycle state.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum MemoryStateDto {
    Active,
    Tombstoned,
    Unknown,
}

impl MemoryStateDto {
    /// The state behind a stored state byte.
    #[must_use]
    pub fn from_byte(byte: u8) -> Self {
        match byte {
            0 => Self::Active,
            1 => Self::Tombstoned,
            _ => Self::Unknown,
        }
    }
}

/// How long `POST /v1/memories` waits: `ack` returns once the memory is
/// durable, `derived` also waits for its derivation stages and returns their
/// trace.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WaitModeDto {
    #[default]
    Ack,
    Derived,
}

impl From<WaitModeDto> for WaitMode {
    fn from(wait: WaitModeDto) -> Self {
        match wait {
            WaitModeDto::Ack => Self::Ack,
            WaitModeDto::Derived => Self::Derived,
        }
    }
}

/// A derivation stage still to run after the write was acknowledged.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum StageKindDto {
    AutoEdge,
    TemporalEdge,
    Extractor,
    /// The memory's embedding. Meaning (vector) reads and similarity edges
    /// see the memory once it completes.
    Embedding,
}

impl From<StageKind> for StageKindDto {
    fn from(stage: StageKind) -> Self {
        match stage {
            StageKind::AutoEdge => Self::AutoEdge,
            StageKind::TemporalEdge => Self::TemporalEdge,
            StageKind::Extractor => Self::Extractor,
            StageKind::Embedding => Self::Embedding,
        }
    }
}

/// The answer shape a recall asks for.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WantDto {
    Singular,
    Set,
    Scalar,
    Passages,
}

impl From<WantDto> for WantWire {
    fn from(want: WantDto) -> Self {
        match want {
            WantDto::Singular => Self::Singular,
            WantDto::Set => Self::Set,
            WantDto::Scalar => Self::Scalar,
            WantDto::Passages => Self::Passages,
        }
    }
}

/// A retriever lane.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RetrieverNameDto {
    Semantic,
    Lexical,
    Graph,
    Statement,
}

impl From<RetrieverNameWire> for RetrieverNameDto {
    fn from(lane: RetrieverNameWire) -> Self {
        match lane {
            RetrieverNameWire::Semantic => Self::Semantic,
            RetrieverNameWire::Lexical => Self::Lexical,
            RetrieverNameWire::Graph => Self::Graph,
            RetrieverNameWire::Statement => Self::Statement,
        }
    }
}

/// A claim's stored state.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ClaimStateDto {
    Current,
    Superseded,
    Contested,
    Stale,
    Unsupported,
    Retracted,
    Voided,
    Unspecified,
}

impl From<ClaimStateWire> for ClaimStateDto {
    fn from(state: ClaimStateWire) -> Self {
        match state {
            ClaimStateWire::Current => Self::Current,
            ClaimStateWire::Superseded => Self::Superseded,
            ClaimStateWire::Contested => Self::Contested,
            ClaimStateWire::Stale => Self::Stale,
            ClaimStateWire::Unsupported => Self::Unsupported,
            ClaimStateWire::Retracted => Self::Retracted,
            ClaimStateWire::Voided => Self::Voided,
            ClaimStateWire::Unspecified => Self::Unspecified,
        }
    }
}

/// A claim's trust tier, lowest first. Moving a claim's currency requires the
/// highest tier present in its cell.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TrustTierDto {
    Reported,
    Observed,
    Asserted,
    Curated,
    Unknown,
}

impl TrustTierDto {
    /// The tier behind a stored tier byte.
    #[must_use]
    pub fn from_byte(byte: u8) -> Self {
        match byte {
            0 => Self::Reported,
            1 => Self::Observed,
            2 => Self::Asserted,
            3 => Self::Curated,
            _ => Self::Unknown,
        }
    }
}

/// Whether a declared `want` shaped the answer.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ShapeDispositionDto {
    NotDeclared,
    Honoured,
    Displaced,
}

impl From<ShapeDispositionWire> for ShapeDispositionDto {
    fn from(d: ShapeDispositionWire) -> Self {
        match d {
            ShapeDispositionWire::NotDeclared => Self::NotDeclared,
            ShapeDispositionWire::Honoured => Self::Honoured,
            ShapeDispositionWire::Displaced => Self::Displaced,
        }
    }
}

/// Whether a `passages` answer found anything that answers the query.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RecallRelevanceDto {
    /// Not judged: a cell, event or scalar answer, or a space that measured
    /// no relevance populations. The memories are returned as ranked.
    Unjudged,
    /// At least one returned memory's `confidence` reaches 0.5.
    Matched,
    /// Nothing in the space answers the query; `memories` is empty. Distinct
    /// from an empty space or an over-narrow filter, which are `unjudged`.
    NoMatch,
}

impl From<RecallRelevanceWire> for RecallRelevanceDto {
    fn from(r: RecallRelevanceWire) -> Self {
        match r {
            RecallRelevanceWire::Unjudged => Self::Unjudged,
            RecallRelevanceWire::Matched => Self::Matched,
            RecallRelevanceWire::NoMatch => Self::NoMatch,
        }
    }
}

/// The part of the read pipeline a recall answered without.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RecallDegradedDto {
    /// The embedding endpoint has not verified the deployment's vector space
    /// or is unreachable, so the query was not embedded and the answer was
    /// read without the semantic lane: term, entity and structured matches
    /// only. A later recall reads the full pipeline once the endpoint answers.
    SemanticUnavailable,
    /// The graph walk of a chain of relations stopped at the deadline before
    /// its last relation: `paths` includes partial ones stopped at
    /// `deadline`. A recall that also lost semantic information reports that
    /// value instead.
    GraphWalk,
    /// The semantic lane stopped at the end of its share of the deadline
    /// after scoring part of the space: a memory it did not reach can be
    /// missing from the answer. Every returned memory's rank and score are
    /// exact. Reported over `slots_partial`, `semantic_approximate` and
    /// `graph_walk`.
    SemanticPartial,
    /// The semantic lane's candidates came from the space's approximate
    /// index: a memory the index did not offer can be missing from the
    /// answer. Every returned memory was re-read and re-scored exactly.
    /// Reported over `graph_walk`.
    SemanticApproximate,
    /// Binding the query's subject slots against the space's inventory stopped
    /// at its share of the deadline or its work allowance before every slot was
    /// bound: a memory reached only through an unbound slot can be missing from
    /// the answer. Every returned memory's rank and score are exact. Reported
    /// over `semantic_approximate` and `graph_walk`.
    SlotsPartial,
}

impl From<RecallDegradedWire> for RecallDegradedDto {
    fn from(d: RecallDegradedWire) -> Self {
        match d {
            RecallDegradedWire::SemanticUnavailable => Self::SemanticUnavailable,
            RecallDegradedWire::GraphWalk => Self::GraphWalk,
            RecallDegradedWire::SemanticPartial => Self::SemanticPartial,
            RecallDegradedWire::SemanticApproximate => Self::SemanticApproximate,
            RecallDegradedWire::SlotsPartial => Self::SlotsPartial,
        }
    }
}

/// Whether the entities a recall query names hold the facts that answer it,
/// judged by entity id against the subjects of the matching facts, with the
/// claims and memories the judgement rests on.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct RecallPremiseDto {
    pub state: PremiseStateDto,
    /// The entity ids the query names, as the recall resolved them.
    pub asked: Vec<String>,
    /// For `supported`, the named entities that hold a matching fact; for
    /// `contradicted` by another subject, the other subjects whose claim
    /// excludes the named one; for `contested`, the entities whose facts
    /// disagree; for `unknown` with `other_holder`, the other subjects that
    /// hold the fact the query asks about; empty otherwise.
    pub found: Vec<String>,
    /// What contradicts the premise; present exactly when `state` is
    /// `contradicted`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub contradiction: Option<PremiseContradictionDto>,
    /// Why the premise could not be judged; present exactly when `state` is
    /// `unknown`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unknown: Option<PremiseUnknownDto>,
    /// The claims the judgement rests on, each with how its subject was
    /// decided. Empty for `no_evidence` and `unknown`, except the other
    /// subjects' claims for `unknown` with `other_holder`.
    pub claims: Vec<RecallPremiseClaimDto>,
    /// Each memory the judgement read, strongest first.
    pub memories: Vec<RecallPremiseMemoryDto>,
}

impl From<PremiseWire> for RecallPremiseDto {
    fn from(premise: PremiseWire) -> Self {
        Self {
            state: premise.state.into(),
            asked: premise.asked.iter().map(uuid_string).collect(),
            found: premise.found.iter().map(uuid_string).collect(),
            contradiction: premise.contradiction.map(Into::into),
            unknown: premise.unknown.map(Into::into),
            claims: premise.claims.into_iter().map(Into::into).collect(),
            memories: premise.memories.into_iter().map(Into::into).collect(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PremiseStateDto {
    /// A matching fact has a named entity as its subject, bound by a declared
    /// or model-derived resolution.
    Supported,
    /// A stored claim excludes the premise; `contradiction` says how. The
    /// absence of the named subject's claims never contradicts it.
    Contradicted,
    /// The memories read are settled and no fact matched the query. An
    /// intent or an arrangement never supports a premise: a premise held only
    /// as an intent has no evidence.
    NoEvidence,
    /// The answering memories hold facts that affirm the premise and facts
    /// that deny it, and nothing orders them in time. Every hit holding one of
    /// them carries the `contested` hit flag (`0x10`).
    Contested,
    /// Nothing bound supports or contradicts the premise, and the memories
    /// read cannot show that nothing matches; `unknown` says why. Unknown is
    /// neither "no" nor "no evidence".
    Unknown,
}

impl From<PremiseStateWire> for PremiseStateDto {
    fn from(state: PremiseStateWire) -> Self {
        match state {
            PremiseStateWire::Supported => Self::Supported,
            PremiseStateWire::Contradicted => Self::Contradicted,
            PremiseStateWire::NoEvidence => Self::NoEvidence,
            PremiseStateWire::Contested => Self::Contested,
            PremiseStateWire::Unknown => Self::Unknown,
        }
    }
}

/// What contradicts a premise.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PremiseContradictionDto {
    /// Another subject, and no named one, holds the thing the query asks
    /// about under a relation the schema declares to hold for one subject per
    /// object (a relation type of cardinality one-to-one or one-to-many);
    /// `found` names it.
    OtherSubject,
    /// The named subject holds the asked relation with another value, and
    /// the relation holds one value at a time.
    Value,
    /// The named subjects' own claims deny the premise in more memories than
    /// affirm it.
    Denied,
}

impl From<PremiseContradictionWire> for PremiseContradictionDto {
    fn from(contradiction: PremiseContradictionWire) -> Self {
        match contradiction {
            PremiseContradictionWire::OtherSubject => Self::OtherSubject,
            PremiseContradictionWire::Value => Self::Value,
            PremiseContradictionWire::Denied => Self::Denied,
        }
    }
}

/// Why a premise could not be judged.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PremiseUnknownDto {
    /// A memory read states a matching fact whose subject no reference
    /// resolved.
    Unresolved,
    /// A memory read ranking above every settled one has not finished
    /// extraction.
    ExtractionPending,
    /// A memory read ranking above every settled one failed extraction.
    ExtractionFailed,
    /// A memory read ranking above every settled one could not be read.
    ReadFault,
    /// No named subject holds a matching fact and other subjects do, under
    /// no relation that excludes the named one; `found` names them and
    /// `claims` lists their claims.
    OtherHolder,
}

impl From<PremiseUnknownWire> for PremiseUnknownDto {
    fn from(unknown: PremiseUnknownWire) -> Self {
        match unknown {
            PremiseUnknownWire::Unresolved => Self::Unresolved,
            PremiseUnknownWire::ExtractionPending => Self::ExtractionPending,
            PremiseUnknownWire::ExtractionFailed => Self::ExtractionFailed,
            PremiseUnknownWire::ReadFault => Self::ReadFault,
            PremiseUnknownWire::OtherHolder => Self::OtherHolder,
        }
    }
}

/// One claim a premise judgement rests on.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct RecallPremiseClaimDto {
    /// The statement id.
    pub statement: String,
    /// Decimal id of the memory evidencing the claim.
    pub memory: String,
    /// The entity id the claim binds as its subject.
    pub subject: String,
    /// How the subject was decided: `declared` with the source-context
    /// `agent`, `composer` (model-derived) with the reference `label` or
    /// `null`, or `unrecorded`.
    pub basis: PremiseBasisWire,
}

impl From<PremiseClaimWire> for RecallPremiseClaimDto {
    fn from(claim: PremiseClaimWire) -> Self {
        Self {
            statement: uuid_string(&claim.statement),
            memory: claim.memory.to_string(),
            subject: uuid_string(&claim.subject),
            basis: claim.basis,
        }
    }
}

/// One memory a premise judgement read.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct RecallPremiseMemoryDto {
    /// Decimal memory id.
    pub memory: String,
    pub extraction: PremiseExtractionDto,
    /// The memory's facts bearing on the premise whose subject no reference
    /// resolved; never evidence.
    pub unresolved: u32,
}

impl From<PremiseMemoryWire> for RecallPremiseMemoryDto {
    fn from(memory: PremiseMemoryWire) -> Self {
        Self {
            memory: memory.memory.to_string(),
            extraction: memory.extraction.into(),
            unresolved: memory.unresolved,
        }
    }
}

/// Whether a memory's claims could be read as complete.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PremiseExtractionDto {
    /// Extraction ended: every claim of the memory is stored.
    Settled,
    /// Extraction has not ended, or no pipeline is recorded.
    Pending,
    /// Extraction failed: claims may be missing.
    Failed,
    /// The memory's claims or assertions could not be read.
    ReadFault,
}

impl From<PremiseExtractionWire> for PremiseExtractionDto {
    fn from(extraction: PremiseExtractionWire) -> Self {
        match extraction {
            PremiseExtractionWire::Settled => Self::Settled,
            PremiseExtractionWire::Pending => Self::Pending,
            PremiseExtractionWire::Failed => Self::Failed,
            PremiseExtractionWire::ReadFault => Self::ReadFault,
        }
    }
}

/// Why an `empty` answer is empty.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum EmptyReasonDto {
    NoCell,
    NoCurrentClaim,
    NotInForce,
}

impl From<EmptyReasonWire> for EmptyReasonDto {
    fn from(r: EmptyReasonWire) -> Self {
        match r {
            EmptyReasonWire::NoCell => Self::NoCell,
            EmptyReasonWire::NoCurrentClaim => Self::NoCurrentClaim,
            EmptyReasonWire::NotInForce => Self::NotInForce,
        }
    }
}

/// Provenance supplied separately from the memory text.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SourceContextDto {
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_created_at"
    )]
    pub created_at: Option<CreatedAtDto>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub creator: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub submitter: Option<String>,
    #[serde(
        default,
        skip_serializing_if = "Vec::is_empty",
        deserialize_with = "deserialize_source_rows::<_, _, 4096>"
    )]
    pub audience: Vec<Audience>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<Source>,
    #[serde(
        default,
        skip_serializing_if = "Vec::is_empty",
        deserialize_with = "deserialize_source_rows::<_, _, 16>"
    )]
    pub attachments: Vec<Attachment>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_lang"
    )]
    pub lang: Option<Box<str>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub region: Option<Box<str>>,
    #[serde(default, deserialize_with = "deserialize_source_rows::<_, _, 4096>")]
    pub segments: Vec<SegmentSourceDto>,
    /// What kind of content the memory is. Omitted when undeclared.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_kind: Option<SourceKindDto>,
    /// What kind of agent `creator` is. Omitted when undeclared.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub creator_kind: Option<AgentKindDto>,
    /// Everyone taking part in the content, at most 64. With no primary
    /// `audience` member, the single participant other than the creator is
    /// the addressee.
    #[serde(
        default,
        skip_serializing_if = "Vec::is_empty",
        deserialize_with = "deserialize_source_rows::<_, _, 64>"
    )]
    pub participants: Vec<String>,
    /// A group the content addresses as its reader.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audience_group: Option<String>,
    /// The principal an agent creator acts for.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub on_behalf_of: Option<String>,
    /// The organization the creator speaks for.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub organization: Option<String>,
}

impl From<SourceContextDto> for SourceContext {
    fn from(source: SourceContextDto) -> Self {
        Self {
            created_at: source.created_at.map(Into::into),
            creator: source.creator,
            submitter: source.submitter,
            audience: source.audience,
            source: source.source,
            attachments: source.attachments,
            lang: source.lang,
            region: source.region,
            segments: source.segments.into_iter().map(Into::into).collect(),
            source_kind: source.source_kind.map(Into::into),
            creator_kind: source.creator_kind.map(Into::into),
            participants: source.participants,
            audience_group: source.audience_group,
            on_behalf_of: source.on_behalf_of,
            organization: source.organization,
        }
    }
}

impl From<SourceContext> for SourceContextDto {
    fn from(source: SourceContext) -> Self {
        Self {
            created_at: source.created_at.map(Into::into),
            creator: source.creator,
            submitter: source.submitter,
            audience: source.audience,
            source: source.source,
            attachments: source.attachments,
            lang: source.lang,
            region: source.region,
            segments: source.segments.into_iter().map(Into::into).collect(),
            source_kind: source.source_kind.map(Into::into),
            creator_kind: source.creator_kind.map(Into::into),
            participants: source.participants,
            audience_group: source.audience_group,
            on_behalf_of: source.on_behalf_of,
            organization: source.organization,
        }
    }
}

/// What kind of content a memory is.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SourceKindDto {
    ConversationTurn,
    Document,
    Email,
    Note,
    Log,
    ToolOutput,
    Instructions,
    Narrative,
    Form,
}

impl From<SourceKindDto> for SourceKindWire {
    fn from(kind: SourceKindDto) -> Self {
        match kind {
            SourceKindDto::ConversationTurn => Self::ConversationTurn,
            SourceKindDto::Document => Self::Document,
            SourceKindDto::Email => Self::Email,
            SourceKindDto::Note => Self::Note,
            SourceKindDto::Log => Self::Log,
            SourceKindDto::ToolOutput => Self::ToolOutput,
            SourceKindDto::Instructions => Self::Instructions,
            SourceKindDto::Narrative => Self::Narrative,
            SourceKindDto::Form => Self::Form,
        }
    }
}

impl From<SourceKindWire> for SourceKindDto {
    fn from(kind: SourceKindWire) -> Self {
        match kind {
            SourceKindWire::ConversationTurn => Self::ConversationTurn,
            SourceKindWire::Document => Self::Document,
            SourceKindWire::Email => Self::Email,
            SourceKindWire::Note => Self::Note,
            SourceKindWire::Log => Self::Log,
            SourceKindWire::ToolOutput => Self::ToolOutput,
            SourceKindWire::Instructions => Self::Instructions,
            SourceKindWire::Narrative => Self::Narrative,
            SourceKindWire::Form => Self::Form,
        }
    }
}

/// What kind of agent created a memory.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentKindDto {
    Person,
    Agent,
    Service,
    Tool,
    Device,
}

impl From<AgentKindDto> for AgentKindWire {
    fn from(kind: AgentKindDto) -> Self {
        match kind {
            AgentKindDto::Person => Self::Person,
            AgentKindDto::Agent => Self::Agent,
            AgentKindDto::Service => Self::Service,
            AgentKindDto::Tool => Self::Tool,
            AgentKindDto::Device => Self::Device,
        }
    }
}

impl From<AgentKindWire> for AgentKindDto {
    fn from(kind: AgentKindWire) -> Self {
        match kind {
            AgentKindWire::Person => Self::Person,
            AgentKindWire::Agent => Self::Agent,
            AgentKindWire::Service => Self::Service,
            AgentKindWire::Tool => Self::Tool,
            AgentKindWire::Device => Self::Device,
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SegmentSourceDto {
    span: Span,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_created_at"
    )]
    created_at: Option<CreatedAtDto>,
    #[serde(skip_serializing_if = "Option::is_none")]
    creator: Option<String>,
}

impl From<SegmentSourceDto> for SegmentSource {
    fn from(segment: SegmentSourceDto) -> Self {
        Self {
            span: segment.span,
            created_at: segment.created_at.map(Into::into),
            creator: segment.creator,
        }
    }
}

impl From<SegmentSource> for SegmentSourceDto {
    fn from(segment: SegmentSource) -> Self {
        Self {
            span: segment.span,
            created_at: segment.created_at.map(Into::into),
            creator: segment.creator,
        }
    }
}

/// The source's clock reading and supplied precision.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreatedAtDto {
    #[serde(with = "TimePointDto")]
    value: TimePoint,
    #[serde(with = "TimePrecisionDto")]
    precision: TimePrecision,
    #[serde(skip_serializing_if = "Option::is_none")]
    zone: Option<Zone>,
}

impl From<CreatedAtDto> for CreatedAt {
    fn from(time: CreatedAtDto) -> Self {
        Self {
            value: time.value,
            precision: time.precision,
            zone: time.zone,
        }
    }
}

impl From<CreatedAt> for CreatedAtDto {
    fn from(time: CreatedAt) -> Self {
        Self {
            value: time.value,
            precision: time.precision,
            zone: time.zone,
        }
    }
}

#[derive(Serialize, Deserialize)]
#[serde(remote = "TimePoint", rename_all = "snake_case")]
enum TimePointDto {
    Instant(
        #[serde(
            serialize_with = "serialize_nanos",
            deserialize_with = "deserialize_nanos"
        )]
        i128,
    ),
    Civil(#[serde(deserialize_with = "deserialize_civil")] CivilDateTime),
}

fn deserialize_created_at<'de, D: Deserializer<'de>>(
    decoder: D,
) -> Result<Option<CreatedAtDto>, D::Error> {
    let time = Option::<CreatedAtDto>::deserialize(decoder)?;
    if let Some(CreatedAtDto {
        value,
        zone,
        precision,
    }) = &time
    {
        if !precision.is_creation_precision() {
            return Err(de::Error::custom(
                "created_at requires a definite precision",
            ));
        }
        match (value, zone) {
            (TimePoint::Instant(_), Some(Zone::Floating)) => {
                return Err(de::Error::custom("an instant cannot have a floating zone"));
            }
            (_, Some(Zone::Iana(name))) if !is_zone_name(name) => {
                return Err(de::Error::custom("invalid IANA zone identifier"));
            }
            _ => {}
        }
    }
    Ok(time)
}

fn is_zone_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 255
        && name.split('/').all(|part| {
            let mut bytes = part.bytes();
            !matches!(part, "." | "..")
                && bytes
                    .next()
                    .is_some_and(|byte| byte.is_ascii_alphabetic() || matches!(byte, b'.' | b'_'))
                && bytes.all(|byte| {
                    byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-' | b'+')
                })
        })
}

fn deserialize_source_rows<'de, D: Deserializer<'de>, T: Deserialize<'de>, const LIMIT: usize>(
    decoder: D,
) -> Result<Vec<T>, D::Error> {
    struct Rows<T, const LIMIT: usize>(std::marker::PhantomData<T>);

    impl<'de, T: Deserialize<'de>, const LIMIT: usize> de::Visitor<'de> for Rows<T, LIMIT> {
        type Value = Vec<T>;

        fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            write!(formatter, "a list of at most {LIMIT} source entries")
        }

        fn visit_seq<A: de::SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
            let mut rows = Vec::with_capacity(seq.size_hint().unwrap_or_default().min(LIMIT));
            while rows.len() < LIMIT {
                match seq.next_element()? {
                    Some(row) => rows.push(row),
                    None => return Ok(rows),
                }
            }
            if seq.next_element::<de::IgnoredAny>()?.is_some() {
                return Err(de::Error::invalid_length(LIMIT + 1, &self));
            }
            Ok(rows)
        }
    }

    decoder.deserialize_seq(Rows::<T, LIMIT>(std::marker::PhantomData))
}

#[derive(Serialize, Deserialize)]
#[serde(remote = "TimePrecision", rename_all = "snake_case")]
enum TimePrecisionDto {
    Year,
    Season,
    Month,
    Week,
    Day,
    PartOfDay,
    Hour,
    Minute,
    Second,
    Nanos,
    Unknown,
    UnknownWithinRange,
}

#[derive(Serialize, Deserialize)]
#[serde(remote = "CivilDateTime", deny_unknown_fields)]
struct CivilDateTimeDto {
    year: i32,
    month: u8,
    day: u8,
    hour: u8,
    minute: u8,
    second: u8,
    nanosecond: u32,
}

fn deserialize_civil<'de, D: Deserializer<'de>>(decoder: D) -> Result<CivilDateTime, D::Error> {
    let dt = CivilDateTimeDto::deserialize(decoder)?;
    let days = match dt.month {
        2 if dt.year % 4 == 0 && (dt.year % 100 != 0 || dt.year % 400 == 0) => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        _ => 0,
    };
    if !(1..=days).contains(&dt.day)
        || dt.hour >= 24
        || dt.minute >= 60
        || dt.second >= 60
        || dt.nanosecond >= 1_000_000_000
    {
        return Err(de::Error::custom("invalid civil date or clock reading"));
    }
    Ok(dt)
}

fn serialize_nanos<S: Serializer>(nanos: &i128, serializer: S) -> Result<S::Ok, S::Error> {
    serializer.collect_str(nanos)
}

fn deserialize_nanos<'de, D: Deserializer<'de>>(decoder: D) -> Result<i128, D::Error> {
    let value = String::deserialize(decoder)?;
    let digits = value.strip_prefix('-').unwrap_or(&value);
    if digits.is_empty() || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(de::Error::custom("expected signed decimal nanoseconds"));
    }
    value.parse().map_err(de::Error::custom)
}

fn deserialize_lang<'de, D: Deserializer<'de>>(decoder: D) -> Result<Option<Box<str>>, D::Error> {
    let lang = Option::<Box<str>>::deserialize(decoder)?;
    if lang.as_deref().is_some_and(|tag| !is_language_tag(tag)) {
        return Err(de::Error::custom(
            "lang must be a well-formed BCP-47 tag of at most 256 bytes",
        ));
    }
    Ok(lang)
}

fn is_language_tag(tag: &str) -> bool {
    fn alpha(part: &str, min: usize, max: usize) -> bool {
        (min..=max).contains(&part.len()) && part.bytes().all(|byte| byte.is_ascii_alphabetic())
    }

    fn alnum(part: &str, min: usize, max: usize) -> bool {
        (min..=max).contains(&part.len()) && part.bytes().all(|byte| byte.is_ascii_alphanumeric())
    }

    fn private_use<'a>(mut parts: impl Iterator<Item = &'a str>) -> bool {
        parts.next().is_some_and(|part| alnum(part, 1, 8)) && parts.all(|part| alnum(part, 1, 8))
    }

    // BCP-47 grandfathered tags whose subtags do not follow the regular grammar.
    const IRREGULAR: &[&str] = &[
        "en-GB-oed",
        "i-ami",
        "i-bnn",
        "i-default",
        "i-enochian",
        "i-hak",
        "i-klingon",
        "i-lux",
        "i-mingo",
        "i-navajo",
        "i-pwn",
        "i-tao",
        "i-tay",
        "i-tsu",
        "sgn-BE-FR",
        "sgn-BE-NL",
        "sgn-CH-DE",
    ];
    if tag.len() > 256 {
        return false;
    }
    if IRREGULAR.iter().any(|part| tag.eq_ignore_ascii_case(part)) {
        return true;
    }
    let mut parts = tag.split('-').peekable();
    let language = parts.next().unwrap_or_default();
    if language.eq_ignore_ascii_case("x") {
        return private_use(parts);
    }
    if !alpha(language, 2, 8) {
        return false;
    }
    if language.len() <= 3 {
        for _ in 0..3 {
            if parts.next_if(|part| alpha(part, 3, 3)).is_none() {
                break;
            }
        }
    }
    parts.next_if(|part| alpha(part, 4, 4));
    parts.next_if(|part| {
        alpha(part, 2, 2) || (part.len() == 3 && part.bytes().all(|byte| byte.is_ascii_digit()))
    });

    let mut variants: Vec<&str> = Vec::new();
    while let Some(variant) = parts.next_if(|part| {
        alnum(part, 5, 8) || (alnum(part, 4, 4) && part.as_bytes()[0].is_ascii_digit())
    }) {
        if variants
            .iter()
            .any(|prev| variant.eq_ignore_ascii_case(prev))
        {
            return false;
        }
        variants.push(variant);
    }

    let mut extensions = 0_u64;
    while let Some(singleton) = parts.next() {
        if singleton.eq_ignore_ascii_case("x") {
            return private_use(parts);
        }
        if !alnum(singleton, 1, 1) {
            return false;
        }
        let byte = singleton.as_bytes()[0].to_ascii_lowercase();
        let index = if byte.is_ascii_digit() {
            byte - b'0'
        } else {
            byte - b'a' + 10
        };
        let bit = 1 << index;
        if extensions & bit != 0 || parts.next_if(|part| alnum(part, 2, 8)).is_none() {
            return false;
        }
        extensions |= bit;
        while parts.next_if(|part| alnum(part, 2, 8)).is_some() {}
    }
    true
}

#[derive(Debug)]
struct RemainingWriteFields;

fn reject_retired_source_fields<'de, D: Deserializer<'de>>(
    decoder: D,
) -> Result<RemainingWriteFields, D::Error> {
    struct WriteFields;

    impl<'de> de::Visitor<'de> for WriteFields {
        type Value = RemainingWriteFields;

        fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            formatter.write_str("memory write fields")
        }

        fn visit_map<M: de::MapAccess<'de>>(self, mut map: M) -> Result<Self::Value, M::Error> {
            if let Some(field) = map.next_key::<String>()? {
                match field.as_str() {
                    "ingested_at" | "created_at_unix_nanos" => {
                        return Err(de::Error::custom(format!(
                            "unsupported memory write field `{field}`; Brain assigns ingested_at"
                        )));
                    }
                    "said_at"
                    | "speaker"
                    | "listener"
                    | "document"
                    | "locale"
                    | "occurred_at"
                    | "occurred_at_unix_nanos"
                    | "occurredAtUnixNanos" => {
                        return Err(de::Error::custom(format!(
                            "unsupported memory write field `{field}`; send source_context"
                        )));
                    }
                    _ => {
                        return Err(de::Error::custom(format!(
                            "unknown memory write field `{field}`"
                        )));
                    }
                }
            }
            Ok(RemainingWriteFields)
        }
    }

    decoder.deserialize_map(WriteFields)
}

/// `POST /v1/memories` body.
#[derive(Debug, Deserialize)]
pub struct EncodeBody {
    /// Opaque caller request ID (1–128 UTF-8 bytes), stored as the memory's source.
    pub client_request_id: Option<String>,
    /// The text to remember.
    pub text: String,
    /// Optional session ID as a canonical decimal string.
    #[serde(default)]
    pub session: Option<DecimalU64>,
    pub source_context: Option<SourceContextDto>,
    /// Wait for async derivation and return its trace.
    #[serde(default)]
    pub wait: WaitModeDto,
    #[serde(default)]
    pub allow_duplicates: bool,
    #[serde(flatten, deserialize_with = "reject_retired_source_fields")]
    _other: RemainingWriteFields,
}

/// `POST /v1/memories/{id}/supersede` body.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MemorySupersedeBody {
    pub text: String,
    /// Optional session ID as a canonical decimal string.
    pub session: Option<DecimalU64>,
    /// Source metadata for the replacement, supplied separately from its text.
    pub source_context: Option<SourceContextDto>,
    pub client_request_id: Option<String>,
}

/// Receipt for one atomic replacement.
#[derive(Debug, Serialize)]
pub struct MemorySupersedeResponseDto {
    pub memory_id: String,
    pub superseded_id: String,
    pub lsn: String,
    pub pending_stages: Vec<StageKindDto>,
}

impl From<MemorySupersedeResponse> for MemorySupersedeResponseDto {
    fn from(response: MemorySupersedeResponse) -> Self {
        Self {
            memory_id: response.memory_id.to_string(),
            superseded_id: response.superseded_id.to_string(),
            lsn: response.lsn.to_string(),
            pending_stages: response
                .pending_stages
                .into_iter()
                .map(Into::into)
                .collect(),
        }
    }
}

/// `POST /v1/memories` response.
///
/// An `ack` response means the memory is durable and readable by text at
/// once; `pending_stages` lists the work that follows (embedding, links,
/// facts). The write is fully settled once the space status's
/// `settled_through_lsn` reaches `lsn`.
#[derive(Debug, Serialize)]
pub struct EncodeResponseDto {
    pub memory_id: String,
    pub was_deduplicated: bool,
    pub salience: f32,
    pub kind: MemoryKindDto,
    pub ingested_at: String,
    pub auto_edges_added: u32,
    /// WAL position as a decimal string.
    pub lsn: String,
    /// The space the memory was written to, as the deployment names it.
    pub space_id: String,
    /// Session ID as a decimal string; `null` for a sessionless write.
    pub session_id: Option<String>,
    pub edges_out_count: u32,
    pub embedding_model_fp: String,
    pub pending_stages: Vec<StageKindDto>,
    pub has_active_schema: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trace: Option<EncodeTraceDto>,
    /// Memories of the space still queued for embedding and extraction when
    /// the write was acknowledged.
    pub processing_lag: u64,
}

impl EncodeResponseDto {
    /// Brain's acknowledgement, written to the space the deployment names
    /// `space_id`.
    #[must_use]
    pub fn new(r: EncodeResponse, space_id: String) -> Self {
        Self {
            lsn: r.lsn.to_string(),
            space_id,
            session_id: super::session::row_session_id(r.session_id),
            edges_out_count: r.edges_out_count,
            embedding_model_fp: hex_encode(&r.embedding_model_fp),
            pending_stages: r.pending_stages.into_iter().map(Into::into).collect(),
            has_active_schema: r.has_active_schema,
            trace: r.trace.map(EncodeTraceDto::from),
            processing_lag: r.processing_lag,
            memory_id: r.memory_id.to_string(),
            was_deduplicated: r.was_deduplicated,
            salience: r.salience,
            kind: r.kind.into(),
            ingested_at: r.ingested_at.to_string(),
            auto_edges_added: r.auto_edges_added,
        }
    }
}

/// `POST /v1/recall` body.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RecallBody {
    /// The cue to recall against.
    pub query: String,
    #[serde(default)]
    pub max_results: Option<u32>,
    #[serde(default)]
    pub subject: Option<String>,
    /// Include the read-pipeline trace and matched questions by memory ID.
    #[serde(default)]
    pub include_trace: Option<bool>,
    /// Enable one-hop graph scoring. Defaults to true.
    #[serde(default)]
    pub include_graph: Option<bool>,
    #[serde(default)]
    pub include_edges: bool,
    #[serde(default)]
    pub include_text: Option<bool>,
    #[serde(default)]
    pub want: Option<WantDto>,
    #[serde(default)]
    pub resolved_cell: Option<RecallCellDto>,
    /// The previous page's `claims_next_cursor` (lowercase hex), to read the
    /// next page of a cell's claims.
    #[serde(default)]
    pub claims_cursor: Option<String>,
    #[serde(default)]
    pub confidence_threshold: Option<f32>,
    /// Session IDs as canonical decimal strings.
    #[serde(default)]
    pub session_filter: Option<Vec<DecimalU64>>,
    #[serde(default)]
    pub age_bound_unix_nanos: Option<u64>,
    #[serde(default)]
    pub as_of_record_time_unix_nanos: Option<u64>,
    #[serde(default)]
    pub kinds: Vec<MemoryKindDto>,
    #[serde(default)]
    pub speaker: Option<String>,
    #[serde(default)]
    pub entity: Option<String>,
    #[serde(default)]
    pub state: Option<String>,
    #[serde(default)]
    pub salience_floor: Option<f32>,
    /// When the asked-about memories were said: memories said inside rank
    /// higher, and none is removed.
    #[serde(default)]
    pub time_window: Option<RecallTimeWindowDto>,
}

/// A recall's said-at window: a range (`from_unix_nanos` inclusive and/or
/// `until_unix_nanos` exclusive) or only `reference_unix_nanos`, the instant
/// the question is asked at, against which the cue's own dates are read.
/// Brain refuses a window naming neither form, both, or an empty range.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RecallTimeWindowDto {
    #[serde(default)]
    pub from_unix_nanos: Option<i64>,
    #[serde(default)]
    pub until_unix_nanos: Option<i64>,
    #[serde(default)]
    pub reference_unix_nanos: Option<i64>,
}

impl From<RecallTimeWindowDto> for RecallTimeWindowWire {
    fn from(window: RecallTimeWindowDto) -> Self {
        Self {
            from_unix_nanos: window.from_unix_nanos,
            until_unix_nanos: window.until_unix_nanos,
            reference_unix_nanos: window.reference_unix_nanos,
        }
    }
}

impl RecallBody {
    /// The claims cursor as Brain takes it; empty when the body names none.
    ///
    /// # Errors
    /// A cursor that is not lowercase hex.
    pub fn claims_cursor(&self) -> Result<Vec<u8>, String> {
        match self.claims_cursor.as_deref() {
            None | Some("") => Ok(Vec::new()),
            Some(hex) => hex_decode(hex),
        }
    }

    pub fn kinds(&self) -> Result<Vec<MemoryKindWire>, InvalidListField> {
        self.kinds
            .iter()
            .map(|kind| {
                MemoryKindWire::try_from(*kind)
                    .map_err(|_| ("kinds", "contains an unsupported memory kind"))
            })
            .collect()
    }

    pub fn entity(&self) -> Result<Option<[u8; 16]>, InvalidListField> {
        self.entity.as_deref().map(list_entity).transpose()
    }

    pub fn state(&self) -> Result<MemoryListStateWire, InvalidListField> {
        Ok(list_enum(self.state.as_deref(), "state")?.unwrap_or_default())
    }
}

/// One recalled memory in Brain’s ranked order.
#[derive(Debug, Serialize)]
pub struct MemoryHit {
    pub creator: Option<String>,
    pub memory_id: String,
    pub text: String,
    /// What the memory's attachments are described as, in the order they were
    /// supplied; recall searches them with the text. Omitted when it has none.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub attachments: Vec<Attachment>,
    /// Cosine similarity between the query and this memory from the semantic
    /// retriever lane only, or `0` when the hit came from other lanes.
    /// Hit order is independent of this score.
    pub similarity_score: f32,
    /// The ranking score, using the rerank score when present.
    pub score: f32,
    /// Reciprocal-rank fusion score from the retriever lanes that found this hit.
    pub fused_score: f32,
    /// The cross-encoder reranker's raw score for this hit. `null` when the
    /// reranker did not score it: the reranker did not run for this recall,
    /// the hit was outside its window, or it is a write not yet committed.
    pub rerank_score: Option<f32>,
    /// How strongly this hit answers the query, in `[0, 1]`, judged against
    /// the space's own statistics; 0.5 is the decision point the response's
    /// `relevance` applies, and `0` means nothing was judged. Not a cosine:
    /// that is `similarity_score`.
    pub confidence: f32,
    pub salience_now: f32,
    pub kind: MemoryKindDto,
    pub ingested_at: String,
    /// Graph enrichment when enabled by `include_graph` and available.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub graph: Option<RecallGraphDto>,
    /// The deployment's name for the memory's space, or `null` if the edge
    /// cannot determine the name.
    pub space_id: Option<String>,
    /// `null` for a sessionless memory.
    pub session_id: Option<String>,
    pub session_ordinal: Option<u64>,
    pub lifecycle: MemoryLifecycleDto,
    pub counts: Known<MemoryRowCounts>,
    pub pipeline: MemoryPipelineWire,
    pub edges: Option<Vec<RecallEdgeDto>>,
    pub contributing_retrievers: Vec<RetrieverNameDto>,
    /// The claims this memory evidences that helped retrieve it, each
    /// attributed to its holder; at most six, empty when none did.
    pub claims: Vec<RecallHitClaimDto>,
    pub matched_question: Option<MatchedQuestion>,
    /// Source turns in session order, with the recalled memory marked.
    pub exchange: Vec<ExchangeMemberDto>,
    pub salience_initial: f32,
    /// WAL position as a decimal string.
    pub lsn: String,
    /// `active` 0x1, `hard_forgotten` 0x2 and `pinned` 0x4 from the memory
    /// row; `stale` 0x8 when every claim it evidences was withdrawn, and
    /// `contested` 0x10 when it evidences a contested claim or a fact in an
    /// unordered conflict over the query's premise, decided per recall.
    pub flags: u32,
    pub consolidated_at_unix_nanos: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub created_at: Option<CreatedAtDto>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub assertion: Option<PromotedAssertionDto>,
    pub edges_out_count: u32,
    pub edges_in_count: u32,
}

/// One source turn in a recalled exchange.
#[derive(Debug, Serialize)]
pub struct ExchangeMemberDto {
    pub memory_id: String,
    pub text: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub created_at: Option<CreatedAtDto>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub assertion: Option<PromotedAssertionDto>,
    pub ingested_at: String,
    /// The creator the turn's source context names; `null` when its write
    /// declared none.
    pub creator: Option<String>,
    /// What the turn's attachments are described as, in the order they were
    /// supplied. Omitted when it has none or when its text is withheld.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub attachments: Vec<Attachment>,
    pub matched: bool,
}

impl ExchangeMemberDto {
    /// One source turn; its text, attachment descriptions and assertion text
    /// only when `include_text`.
    #[must_use]
    pub fn new(member: ExchangeMember, include_text: bool) -> Self {
        Self {
            memory_id: member.memory_id.to_string(),
            text: include_text.then_some(member.text),
            created_at: member.created_at.map(Into::into),
            assertion: member
                .promoted_assertion
                .map(|assertion| PromotedAssertionDto::new(assertion, include_text)),
            ingested_at: member.ingested_at.to_string(),
            creator: member.speaker,
            attachments: if include_text {
                member.attachments
            } else {
                Vec::new()
            },
            matched: member.matched,
        }
    }
}

/// An entity a recall claim or set names.
#[derive(Debug, Serialize)]
pub struct RecallEntityRefDto {
    pub id: String,
    /// The entity's canonical name, or `null` when it is unnamed.
    pub name: Option<String>,
    /// The entity's open, coarse kind (`person`, `place`, `thing` or a user
    /// label), or `null` when no labelled evidence created it.
    pub kind: Option<String>,
}

impl From<EntityRefWire> for RecallEntityRefDto {
    fn from(entity: EntityRefWire) -> Self {
        Self {
            id: uuid_string(&entity.id),
            name: entity.name,
            kind: entity.kind,
        }
    }
}

/// One claim a recalled memory evidences, attributed to its holder.
#[derive(Debug, Serialize)]
pub struct RecallHitClaimDto {
    /// The entity the claim is about or that holds the value, or `null` when
    /// the subject is not a resolved entity.
    pub holder: Option<RecallEntityRefDto>,
    /// The subject as the citing memory spells it.
    pub subject_text: String,
    pub relation: RecallClaimRelationDto,
    pub value: RecallClaimValueDto,
    /// Whether the source affirms the claim or denies it.
    pub polarity: Polarity,
    /// Whether the claim is actual or qualified (intended, possible, ...).
    pub modality: Modality,
    pub kind: RecallClaimKindDto,
    /// The claim's absolute event time, or `null` when it states none.
    pub event_at_unix_nanos: Option<u64>,
    /// The time each supporting assertion states and where its memory cites
    /// it, for at most three supporting assertions; empty when none was
    /// projected.
    pub assertion_times: Vec<RecallCitedAssertionTimeDto>,
    pub currency: RecallClaimCurrencyDto,
    pub sources: RecallClaimSourcesDto,
}

impl From<HitClaim> for RecallHitClaimDto {
    fn from(claim: HitClaim) -> Self {
        Self {
            holder: claim.holder.map(Into::into),
            subject_text: claim.subject_text,
            relation: claim.relation.into(),
            value: claim.value.into(),
            polarity: claim.polarity,
            modality: claim.modality,
            kind: claim.kind.into(),
            event_at_unix_nanos: claim.event_at_unix_nanos,
            assertion_times: claim
                .assertion_times
                .map(|times| times.iter().copied().map(Into::into).collect())
                .unwrap_or_default(),
            currency: claim.currency.into(),
            sources: claim.sources.into(),
        }
    }
}

/// The time one supporting assertion states, and where its memory cites it.
#[derive(Debug, Serialize)]
pub struct RecallCitedAssertionTimeDto {
    pub assertion_id: AssertionIdDto,
    /// The half-open byte range of the assertion in its memory's text.
    pub citation: Span,
    pub time: ProjectedAssertionTimeDto,
    /// When Brain recorded the assertion, in Unix nanoseconds.
    pub recorded_at_unix_nanos: u64,
}

impl From<CitedAssertionTime> for RecallCitedAssertionTimeDto {
    fn from(time: CitedAssertionTime) -> Self {
        Self {
            assertion_id: time.assertion_id.into(),
            citation: time.citation,
            time: time.time.into(),
            recorded_at_unix_nanos: time.recorded_at_unix_nanos,
        }
    }
}

/// An assertion's time on one clock, by `state`: `unknown` when the
/// assertion states none on that clock, or `stated` with the interval
/// `[start, end)`, its precision, whether it is approximate, and what
/// positions it.
#[derive(Debug, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum ProjectedAssertionTimeDto {
    Unknown {
        #[serde(with = "AssertionTimeAxisDto")]
        axis: AssertionTimeAxis,
    },
    Stated {
        #[serde(with = "AssertionTimeAxisDto")]
        axis: AssertionTimeAxis,
        #[serde(with = "AssertionTimeBoundDto")]
        start: AssertionTimeBound,
        #[serde(with = "AssertionTimeBoundDto")]
        end: AssertionTimeBound,
        #[serde(with = "TimePrecisionDto")]
        precision: TimePrecision,
        approximate: bool,
        anchor: ProjectedAssertionTimeAnchorDto,
    },
}

impl From<ProjectedAssertionTime> for ProjectedAssertionTimeDto {
    fn from(time: ProjectedAssertionTime) -> Self {
        match time {
            ProjectedAssertionTime::Unknown { axis } => Self::Unknown { axis },
            ProjectedAssertionTime::Stated {
                axis,
                bounds,
                precision,
                approximate,
                anchor,
            } => Self::Stated {
                axis,
                start: bounds.start,
                end: bounds.end,
                precision,
                approximate,
                anchor: anchor.into(),
            },
        }
    }
}

/// The clock a projected interval applies to: when the event occurred, when
/// the stated fact holds, or when it was recorded.
#[derive(Serialize)]
#[serde(remote = "AssertionTimeAxis", rename_all = "snake_case")]
enum AssertionTimeAxisDto {
    Occurred,
    Valid,
    Recorded,
}

/// What positions a projected interval, by `type`: an `absolute` statement;
/// the source's creation or recording time (`at`, `null` when the source
/// gives none); or another assertion of the same derivation, by `ordinal`,
/// in the stated `relation`.
#[derive(Debug, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ProjectedAssertionTimeAnchorDto {
    Absolute,
    SourceCreated {
        at: Option<AnchorTimePointDto>,
    },
    SourceRecorded {
        at: Option<AnchorTimePointDto>,
    },
    Assertion {
        ordinal: u32,
        relation: AnchorRelation,
    },
}

impl From<AssertionTimeAnchor> for ProjectedAssertionTimeAnchorDto {
    fn from(anchor: AssertionTimeAnchor) -> Self {
        match anchor {
            AssertionTimeAnchor::Absolute => Self::Absolute,
            AssertionTimeAnchor::SourceCreated(at) => Self::SourceCreated {
                at: at.map(Into::into),
            },
            AssertionTimeAnchor::SourceRecorded(at) => Self::SourceRecorded {
                at: at.map(Into::into),
            },
            AssertionTimeAnchor::Assertion { ordinal, relation } => {
                Self::Assertion { ordinal, relation }
            }
        }
    }
}

/// A point in time: an `instant` in signed decimal Unix nanoseconds, or a
/// `civil` date-time with no zone.
#[derive(Debug, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AnchorTimePointDto {
    Instant(#[serde(serialize_with = "serialize_nanos")] i128),
    Civil(#[serde(with = "CivilDateTimeDto")] CivilDateTime),
}

impl From<TimePoint> for AnchorTimePointDto {
    fn from(point: TimePoint) -> Self {
        match point {
            TimePoint::Instant(nanos) => Self::Instant(nanos),
            TimePoint::Civil(civil) => Self::Civil(civil),
        }
    }
}

/// The relation a claim states, by `class`: what the holder has, a property
/// with one value at a time or many, a coined predicate sense, or a
/// predicate the space's schema declares.
#[derive(Debug, Serialize)]
#[serde(tag = "class", rename_all = "snake_case")]
pub enum RecallClaimRelationDto {
    Holding {
        label: String,
    },
    Property {
        label: String,
        cardinality: RecallPropertyCardinalityDto,
    },
    Sense {
        label: String,
    },
    Declared {
        label: String,
    },
}

impl From<ClaimRelationWire> for RecallClaimRelationDto {
    fn from(relation: ClaimRelationWire) -> Self {
        let label = relation.label;
        match relation.class {
            RelationClassWire::Holding => Self::Holding { label },
            RelationClassWire::Property(cardinality) => Self::Property {
                label,
                cardinality: cardinality.into(),
            },
            RelationClassWire::Sense => Self::Sense { label },
            RelationClassWire::Declared => Self::Declared { label },
        }
    }
}

/// How many current values a property holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RecallPropertyCardinalityDto {
    One,
    Many,
}

impl From<PropertyCardinalityWire> for RecallPropertyCardinalityDto {
    fn from(cardinality: PropertyCardinalityWire) -> Self {
        match cardinality {
            PropertyCardinalityWire::One => Self::One,
            PropertyCardinalityWire::Many => Self::Many,
        }
    }
}

/// The value a claim states, by `type`.
#[derive(Debug, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum RecallClaimValueDto {
    /// A resolved entity and at most two of its classes (e.g. `warfarin` as an `anticoagulant`).
    Entity {
        entity: RecallEntityRefDto,
        classes: Vec<String>,
    },
    /// Text the claim states as written.
    Literal { text: String },
    /// An exact decimal amount, or the range `value..=high`, in `unit`.
    Quantity {
        value: String,
        high: Option<String>,
        unit: Option<String>,
    },
    /// A stated time in its ISO 8601 / EDTF form.
    Time { stated: String },
}

impl From<ClaimValueWire> for RecallClaimValueDto {
    fn from(value: ClaimValueWire) -> Self {
        match value {
            ClaimValueWire::Entity { entity, classes } => Self::Entity {
                entity: entity.into(),
                classes: classes.into_vec(),
            },
            ClaimValueWire::Literal { text } => Self::Literal { text },
            ClaimValueWire::Quantity { value, high, unit } => Self::Quantity { value, high, unit },
            ClaimValueWire::Time { stated } => Self::Time { stated },
        }
    }
}

/// Whether a claim reports an event or a state.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RecallClaimKindDto {
    Event,
    State,
}

impl From<ClaimKindWire> for RecallClaimKindDto {
    fn from(kind: ClaimKindWire) -> Self {
        match kind {
            ClaimKindWire::Event => Self::Event,
            ClaimKindWire::State => Self::State,
        }
    }
}

/// Whether a claim is in force when the recall runs: `ended` when its
/// validity window closed, `superseded` when a later claim in its cell
/// displaced it, `contested` when its cell is disputed and no claim in it is
/// current.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RecallClaimCurrencyDto {
    Current,
    Ended,
    Superseded,
    Contested,
}

impl From<ClaimCurrencyWire> for RecallClaimCurrencyDto {
    fn from(currency: ClaimCurrencyWire) -> Self {
        match currency {
            ClaimCurrencyWire::Current => Self::Current,
            ClaimCurrencyWire::Ended => Self::Ended,
            ClaimCurrencyWire::Superseded => Self::Superseded,
            ClaimCurrencyWire::Contested => Self::Contested,
        }
    }
}

/// How many memories cite a claim; `first` lists exactly
/// `min(count, 3)` of them.
#[derive(Debug, Serialize)]
pub struct RecallClaimSourcesDto {
    pub count: u32,
    pub first: Vec<RecallClaimSourceDto>,
}

impl From<ClaimSources> for RecallClaimSourcesDto {
    fn from(sources: ClaimSources) -> Self {
        Self {
            count: sources.count(),
            first: sources
                .first()
                .iter()
                .map(|source| RecallClaimSourceDto {
                    memory_id: source.memory_id.to_string(),
                    session_ordinal: source.session_ordinal,
                })
                .collect(),
        }
    }
}

/// One memory that cites a claim.
#[derive(Debug, Serialize)]
pub struct RecallClaimSourceDto {
    /// Decimal memory id.
    pub memory_id: String,
    pub session_ordinal: Option<u64>,
}

/// A set: the members one holder has under the spans its cue bound.
/// Members satisfy every span not marked `relaxed`. `total` counts every
/// member found; an untruncated set lists all of them, a truncated one lists
/// fewer and `truncation` says why.
#[derive(Debug, Serialize)]
pub struct RecallSetDto {
    pub holder: RecallEntityRefDto,
    /// Every span the cue bound for the holder, in cue order.
    pub spans: Vec<RecallSetSpanDto>,
    pub members: Vec<RecallSetMemberDto>,
    pub total: u32,
    /// Why the set lists fewer members than `total`, or a member fewer
    /// occurrences than its `occurrence_total`; `null` when nothing was cut.
    pub truncation: Option<RecallSetTruncationDto>,
}

impl RecallSetDto {
    /// One set; its member quotes carry text only when `include_text`.
    #[must_use]
    pub fn new(set: &SetView, include_text: bool) -> Self {
        Self {
            holder: set.holder().clone().into(),
            spans: set.spans().iter().cloned().map(Into::into).collect(),
            members: set
                .members()
                .iter()
                .map(|member| RecallSetMemberDto::new(member, include_text))
                .collect(),
            total: set.total(),
            truncation: set.truncation().map(Into::into),
        }
    }
}

/// Why a set lists fewer members, or a member fewer occurrences, than it
/// has: `budget` when the response's byte budget was spent (`total` is
/// exact), `deadline` when the request deadline stopped the read (`total` is
/// a lower bound). A deadline outranks the budget.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RecallSetTruncationDto {
    Budget,
    Deadline,
}

impl From<SetTruncationWire> for RecallSetTruncationDto {
    fn from(truncation: SetTruncationWire) -> Self {
        match truncation {
            SetTruncationWire::Budget => Self::Budget,
            SetTruncationWire::Deadline => Self::Deadline,
        }
    }
}

/// One cue span of a set: the ways its words bound, and whether the read
/// dropped it because no set satisfies it beside the others.
#[derive(Debug, Serialize)]
pub struct RecallSetSpanDto {
    pub readings: Vec<RecallSetReadingDto>,
    pub relaxed: bool,
    /// The holder's occurrences under the span's readings; absent for
    /// holdings and facts.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub occurrences: Option<RecallSetOccurrencesDto>,
}

impl From<SetSpanWire> for RecallSetSpanDto {
    fn from(span: SetSpanWire) -> Self {
        Self {
            readings: span.readings.into_iter().map(Into::into).collect(),
            relaxed: span.relaxed,
            occurrences: span.occurrences.map(Into::into),
        }
    }
}

/// What the holder's occurrences under a span count.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct RecallSetOccurrencesDto {
    /// Distinct occurrences, each counted once however often it was told.
    pub occurrences: u32,
    /// Repeating happenings told under the span ("every morning"): when any
    /// is listed, the number of occurrences is open-ended.
    pub open_ended: u32,
    /// Occurrences only their telling keeps apart from an earlier one: told
    /// in another conversation window with no overlapping stated day, so
    /// each is possibly a restatement.
    pub possibly_restated: u32,
}

impl From<SetOccurrencesWire> for RecallSetOccurrencesDto {
    fn from(occurrences: SetOccurrencesWire) -> Self {
        Self {
            occurrences: occurrences.occurrences,
            open_ended: occurrences.open_ended,
            possibly_restated: occurrences.possibly_restated,
        }
    }
}

/// One way a span's words bound.
#[derive(Debug, Serialize)]
pub struct RecallSetReadingDto {
    /// The relation, class or holds label read.
    pub label: String,
    pub kind: RecallSetReadingKindDto,
}

impl From<SetReadingWire> for RecallSetReadingDto {
    fn from(reading: SetReadingWire) -> Self {
        Self {
            label: reading.label,
            kind: reading.kind.into(),
        }
    }
}

/// How a reading binds: `relation` reads the holder's claims under a
/// relation with the holder as subject, `relation_of` the claims under a
/// relation whose object is the holder (the members are their subjects),
/// `class` the holder's values of one entity class, `holds` everything the
/// holder holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RecallSetReadingKindDto {
    Relation,
    RelationOf,
    Class,
    Holds,
}

impl From<SetReadingKindWire> for RecallSetReadingKindDto {
    fn from(kind: SetReadingKindWire) -> Self {
        match kind {
            SetReadingKindWire::Relation => Self::Relation,
            SetReadingKindWire::RelationOf => Self::RelationOf,
            SetReadingKindWire::Class => Self::Class,
            SetReadingKindWire::Holds => Self::Holds,
        }
    }
}

/// One member of a set and where it occurred. `occurrence_total` counts
/// every occurrence the reader may see; `occurrences` lists the earliest of
/// them, as many as fit the budget.
#[derive(Debug, Serialize)]
pub struct RecallSetMemberDto {
    pub claim: RecallHitClaimDto,
    pub role: RecallMemberRoleDto,
    pub occurrences: Vec<RecallSetOccurrenceDto>,
    pub occurrence_total: u32,
    pub evidence: RecallMemberEvidenceDto,
}

impl RecallSetMemberDto {
    fn new(member: &SetMemberWire, include_text: bool) -> Self {
        Self {
            claim: member.claim().clone().into(),
            role: member.role().into(),
            occurrences: member
                .occurrences()
                .iter()
                .map(|occurrence| RecallSetOccurrenceDto {
                    memory_id: occurrence.memory_id.to_string(),
                    session_ordinal: occurrence.session_ordinal,
                    at_unix_nanos: occurrence.at_unix_nanos,
                })
                .collect(),
            occurrence_total: member.occurrence_total(),
            evidence: RecallMemberEvidenceDto::new(member.evidence(), include_text),
        }
    }
}

/// Which end of its claim a member holds: `object` when the member is what
/// the holder has, `subject` when the holder is the claim's object.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RecallMemberRoleDto {
    Object,
    Subject,
}

impl From<MemberRoleWire> for RecallMemberRoleDto {
    fn from(role: MemberRoleWire) -> Self {
        match role {
            MemberRoleWire::Object => Self::Object,
            MemberRoleWire::Subject => Self::Subject,
        }
    }
}

/// Where a member's words can be read, by `type`: `hit` names the
/// zero-based `rank` of the page hit whose memory tells the member; `quote`
/// quotes a memory telling it, one of the member's listed occurrences.
#[derive(Debug, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum RecallMemberEvidenceDto {
    Hit {
        rank: u32,
    },
    Quote {
        /// Decimal memory id.
        memory_id: String,
        /// The cited text, at most 160 UTF-8 bytes; `null` when the request
        /// set `include_text` to false.
        text: Option<String>,
    },
}

impl RecallMemberEvidenceDto {
    fn new(evidence: &MemberEvidenceWire, include_text: bool) -> Self {
        match evidence {
            MemberEvidenceWire::Hit { rank } => Self::Hit { rank: *rank },
            MemberEvidenceWire::Quote { memory_id, text } => Self::Quote {
                memory_id: memory_id.to_string(),
                text: include_text.then(|| text.as_str().to_owned()),
            },
        }
    }
}

/// One occurrence of a set member: a citing memory on one day, or one
/// undated citing memory.
#[derive(Debug, Serialize)]
pub struct RecallSetOccurrenceDto {
    /// Decimal memory id.
    pub memory_id: String,
    pub session_ordinal: Option<u64>,
    /// The claim's event time, else when the citing memory happened as its
    /// source says (a zone-less calendar time read as UTC); `null` when
    /// neither is known.
    pub at_unix_nanos: Option<u64>,
}

/// One graph path a query's chain of relations walked from a subject it
/// binds. A complete path answers with the far end of its last edge; a
/// partial path answers nothing, lists exactly the `reached` edges it
/// crossed and says why the walk stopped.
#[derive(Debug, Serialize)]
pub struct RecallPathDto {
    pub anchor: RecallPathAnchorDto,
    /// The claims the path crossed, in order; at most eight.
    pub edges: Vec<RecallPathEdgeDto>,
    /// The far end of the last edge of a complete path; `null` for a
    /// partial one.
    pub answer: Option<RecallClaimValueDto>,
    pub completion: RecallPathCompletionDto,
    /// The product of the path's edge weights: how well stored evidence
    /// supports it, never how similar it is to the query.
    pub score: f32,
    /// Edges read from a relation range with more rows than the walk's
    /// share; never more than the edge count.
    pub truncated_steps: u8,
}

impl RecallPathDto {
    /// One path; its edge quotes only when `include_text`.
    #[must_use]
    pub fn new(path: &PathView, include_text: bool) -> Self {
        let anchor = path.anchor();
        Self {
            anchor: RecallPathAnchorDto {
                entity: anchor.entity.clone().into(),
                operand: anchor.operand,
                ambiguous: anchor.ambiguous,
            },
            edges: path
                .edges()
                .iter()
                .map(|edge| RecallPathEdgeDto::new(edge.clone(), include_text))
                .collect(),
            answer: path.answer().cloned().map(Into::into),
            completion: path.completion().into(),
            score: path.score(),
            truncated_steps: path.truncated_steps(),
        }
    }
}

/// The subject a path starts from.
#[derive(Debug, Serialize)]
pub struct RecallPathAnchorDto {
    pub entity: RecallEntityRefDto,
    /// The position of the query's subject operand the anchor binds.
    pub operand: u8,
    /// The query's subject named several entities and this is one of them;
    /// an answer reached from it is not certain.
    pub ambiguous: bool,
}

/// One claim a path crossed: `from` is the end the path entered at, `to` the
/// end it left by.
#[derive(Debug, Serialize)]
pub struct RecallPathEdgeDto {
    /// The stored row the edge crossed.
    pub evidence: RecallPathEdgeEvidenceDto,
    pub relation: RecallClaimRelationDto,
    pub direction: RecallPathDirectionDto,
    pub from: RecallEntityRefDto,
    pub to: RecallClaimValueDto,
    /// The first admitted memories citing the claim, in source order, at
    /// most two; empty for a claim stated directly.
    pub memories: Vec<RecallPathMemoryDto>,
}

impl RecallPathEdgeDto {
    fn new(edge: PathEdgeWire, include_text: bool) -> Self {
        Self {
            evidence: edge.evidence.into(),
            relation: edge.relation.into(),
            direction: edge.direction.into(),
            from: edge.from.into(),
            to: edge.to.into(),
            memories: edge
                .memories
                .into_iter()
                .map(|memory| RecallPathMemoryDto {
                    memory_id: memory.memory_id.to_string(),
                    quote: memory.quote.filter(|_| include_text).map(Into::into),
                })
                .collect(),
        }
    }
}

/// The stored row a path edge crossed, by `type`: a `claim` by its
/// statement id (UUID), or an `assertion_relation` an assertion projects.
#[derive(Debug, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum RecallPathEdgeEvidenceDto {
    Claim { statement_id: String },
    AssertionRelation(Box<RecallAssertionPathEdgeDto>),
}

impl From<PathEdgeEvidenceWire> for RecallPathEdgeEvidenceDto {
    fn from(evidence: PathEdgeEvidenceWire) -> Self {
        match evidence {
            PathEdgeEvidenceWire::Claim { statement_id } => Self::Claim {
                statement_id: uuid_string(&statement_id),
            },
            PathEdgeEvidenceWire::AssertionRelation(edge) => {
                Self::AssertionRelation(Box::new((*edge).into()))
            }
        }
    }
}

/// A relation an assertion projects, by its relation id (UUID), with the
/// roles the edge's `from` and `to` ends fill in that assertion and the
/// assertion's time.
#[derive(Debug, Serialize)]
pub struct RecallAssertionPathEdgeDto {
    pub relation_id: String,
    pub from_role: RelationRole,
    pub to_role: RelationRole,
    pub time: ProjectedAssertionTimeDto,
}

impl From<AssertionPathEdgeWire> for RecallAssertionPathEdgeDto {
    fn from(edge: AssertionPathEdgeWire) -> Self {
        Self {
            relation_id: uuid_string(&edge.relation_id),
            from_role: edge.from_role,
            to_role: edge.to_role,
            time: edge.time.into(),
        }
    }
}

/// Which end of an edge's claim the path entered from: `forward` when
/// `from` is the claim's subject, `backward` when it is the claim's object.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RecallPathDirectionDto {
    Forward,
    Backward,
}

impl From<PathDirectionWire> for RecallPathDirectionDto {
    fn from(direction: PathDirectionWire) -> Self {
        match direction {
            PathDirectionWire::Forward => Self::Forward,
            PathDirectionWire::Backward => Self::Backward,
        }
    }
}

/// A memory that evidences a path edge.
#[derive(Debug, Serialize)]
pub struct RecallPathMemoryDto {
    /// Decimal memory id.
    pub memory_id: String,
    /// The cited text, at most 160 UTF-8 bytes; `null` when the memory's
    /// text could not be read or the request set `include_text` to false.
    pub quote: Option<String>,
}

/// Whether a path took every relation of the chain, by `state`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum RecallPathCompletionDto {
    Complete,
    /// `reached` of the chain's `of` relations, then `stop`. Only a path
    /// stopped by `kind_mismatch` reaches every relation.
    Partial {
        reached: u8,
        of: u8,
        stop: RecallPathStopDto,
    },
}

impl From<PathCompletionWire> for RecallPathCompletionDto {
    fn from(completion: PathCompletionWire) -> Self {
        match completion {
            PathCompletionWire::Complete => Self::Complete,
            PathCompletionWire::Partial { reached, of, stop } => Self::Partial {
                reached,
                of,
                stop: stop.into(),
            },
        }
    }
}

/// Why a walk stopped before a path took every relation of the chain:
/// `deadline` when the request's deadline came before the next read, `rows`
/// when the recall's graph row allowance was spent, `no_edge` when no live
/// claim continues the path, `kind_mismatch` when the path's last entity is
/// not of the class the query asks for.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RecallPathStopDto {
    Deadline,
    Rows,
    NoEdge,
    KindMismatch,
}

impl From<PathStopWire> for RecallPathStopDto {
    fn from(stop: PathStopWire) -> Self {
        match stop {
            PathStopWire::Deadline => Self::Deadline,
            PathStopWire::Rows => Self::Rows,
            PathStopWire::NoEdge => Self::NoEdge,
            PathStopWire::KindMismatch => Self::KindMismatch,
        }
    }
}

impl MemoryHit {
    /// One recalled memory, its space named by `spaces`.
    #[must_use]
    pub fn new(m: MemoryResult, spaces: &SpaceNames, include_text: bool) -> Self {
        Self {
            creator: m.speaker,
            space_id: spaces.name(&m.space_id),
            session_id: super::session::row_session_id(m.session_id),
            session_ordinal: m.session_ordinal,
            lifecycle: m.lifecycle.into(),
            counts: m.counts,
            pipeline: m.pipeline,
            edges: m
                .edges
                .map(|edges| edges.into_iter().map(RecallEdgeDto::from).collect()),
            contributing_retrievers: m
                .contributing_retrievers
                .into_iter()
                .map(Into::into)
                .collect(),
            matched_question: m.matched_question,
            claims: m.claims.into_iter().map(RecallHitClaimDto::from).collect(),
            exchange: m
                .exchange
                .into_iter()
                .map(|member| ExchangeMemberDto::new(member, include_text))
                .collect(),
            salience_initial: m.salience_initial,
            lsn: m.lsn.to_string(),
            flags: m.flags,
            consolidated_at_unix_nanos: m.consolidated_at_unix_nanos,
            created_at: m.created_at.map(Into::into),
            assertion: m
                .promoted_assertion
                .map(|assertion| PromotedAssertionDto::new(assertion, include_text)),
            edges_out_count: m.edges_out_count,
            edges_in_count: m.edges_in_count,
            memory_id: m.memory_id.to_string(),
            text: m.text,
            attachments: m.attachments,
            similarity_score: m.similarity_score,
            score: m.rerank_score.unwrap_or(m.fused_score),
            fused_score: m.fused_score,
            rerank_score: m.rerank_score,
            confidence: m.confidence,
            salience_now: m.salience_now,
            kind: m.kind.into(),
            ingested_at: m.ingested_at.to_string(),
            graph: m.graph.map(RecallGraphDto::from),
        }
    }
}

/// An outgoing memory edge on a recall hit.
#[derive(Debug, Serialize)]
pub struct RecallEdgeDto {
    pub target: String,
    /// Snake-case kind name — the same vocabulary `POST /v1/links` accepts.
    pub kind: &'static str,
    pub weight: f32,
}

impl From<EdgeView> for RecallEdgeDto {
    fn from(edge: EdgeView) -> Self {
        Self {
            target: edge.target.to_string(),
            kind: super::graph::edge_kind_str(edge.kind),
            weight: edge.weight,
        }
    }
}

/// The subject and predicate of a shaped recall answer.
#[derive(Debug, Deserialize, Serialize)]
pub struct RecallCellDto {
    pub subject: String,
    pub predicate: String,
}

impl TryFrom<RecallCellDto> for ResolvedCell {
    type Error = String;

    fn try_from(cell: RecallCellDto) -> Result<Self, Self::Error> {
        Ok(Self {
            subject: super::parse_uuid(&cell.subject)?,
            predicate: cell.predicate,
        })
    }
}

impl From<ResolvedCell> for RecallCellDto {
    fn from(cell: ResolvedCell) -> Self {
        Self {
            subject: uuid_string(&cell.subject),
            predicate: cell.predicate,
        }
    }
}

/// A claim from a shaped recall answer, with HTTP identifiers.
#[derive(Debug, Serialize)]
pub struct RecallClaimDto {
    pub statement_id: String,
    pub object_label: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub object_entity_id: Option<String>,
    /// The typed literal the claim states (`{"type": "time", "value":
    /// "T09:30"}`), so a caller compares values by type; absent for an
    /// entity object.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub object_value: Option<crate::dto::statement::StatementValueDto>,
    pub state: ClaimStateDto,
    /// `negative`: the subject does not hold the value. A denied claim is
    /// never a member of a `singular`, `set` or `contested` answer.
    pub polarity: Polarity,
    pub tier: TrustTierDto,
    pub confidence: f32,
    pub valid_from_unix_nanos: u64,
    pub valid_to_unix_nanos: u64,
    pub evidence: Vec<String>,
}

impl From<ClaimView> for RecallClaimDto {
    fn from(claim: ClaimView) -> Self {
        Self {
            statement_id: uuid_string(&claim.statement_id),
            object_label: claim.object_label,
            object_entity_id: claim.object_entity_id.as_ref().map(uuid_string),
            object_value: claim.object_value.map(Into::into),
            state: claim.state.into(),
            polarity: claim.polarity,
            tier: TrustTierDto::from_byte(claim.tier),
            confidence: claim.confidence,
            valid_from_unix_nanos: claim.valid_from_unix_nanos,
            valid_to_unix_nanos: claim.valid_to_unix_nanos,
            evidence: claim
                .evidence
                .into_iter()
                .map(|id| id.to_string())
                .collect(),
        }
    }
}

/// One hit's typed-graph enrichment.
///
/// Flat lists rather than the node/edge shape `artifact.graph` uses on
/// `/v1/memories/{id}/inspect`. The two are different objects: that one is
/// what the extractor built at write time, this is what the recalled memory
/// is connected to now — a wider set, including typed relations incident to
/// entities the memory merely mentions.
#[derive(Debug, Serialize)]
pub struct RecallGraphDto {
    pub entities: Vec<RecallEntityDto>,
    pub statements: Vec<RecallStatementDto>,
    pub relations: Vec<RecallRelationDto>,
}

impl From<WireGraphEnrichment> for RecallGraphDto {
    fn from(g: WireGraphEnrichment) -> Self {
        Self {
            entities: g.entities.into_iter().map(RecallEntityDto::from).collect(),
            statements: g
                .statements
                .into_iter()
                .map(RecallStatementDto::from)
                .collect(),
            relations: g
                .relations
                .into_iter()
                .map(RecallRelationDto::from)
                .collect(),
        }
    }
}

/// A resolved entity the memory mentions.
#[derive(Debug, Serialize)]
pub struct RecallEntityDto {
    /// The entity id, a UUID as `/v1/entities/{id}` takes it.
    pub id: String,
    /// The entity's display name, or `null` when no readable spelling is
    /// left — every subject who named it has been erased. The hit is still a
    /// hit and the entity is still identified, by `id` and `type_qname`.
    /// Always present as a key; never `""`.
    pub name: Option<String>,
    /// `"<namespace>:<Name>"` — `brain:Person` for a built-in, the tenant's
    /// own namespace for a type it declared.
    pub type_qname: String,
}

impl From<WireEnrichedEntity> for RecallEntityDto {
    fn from(e: WireEnrichedEntity) -> Self {
        Self {
            id: uuid_string(&e.id),
            name: e.name,
            type_qname: e.type_qname,
        }
    }
}

/// A typed claim this memory is evidence for.
#[derive(Debug, Serialize)]
pub struct RecallStatementDto {
    pub id: String,
    /// The subject's display name, or `null` when every subject who named
    /// that entity has been erased. The claim still holds; only the label is
    /// gone.
    pub subject_name: Option<String>,
    pub predicate: String,
    /// The object rendered for display, or `null`. A literal always carries
    /// its text, so `null` here means the object IS an entity whose every
    /// naming subject has been erased — pair it with `object_entity_id` to
    /// tell that case from a literal.
    pub object_label: Option<String>,
    /// The object's entity id when the object is an entity; absent for a
    /// literal. `object_label` stringifies both, so a consumer guessing by
    /// name is wrong whenever a literal's text equals an entity's name.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub object_entity_id: Option<String>,
    pub confidence: f32,
    /// `negative`: the subject does not hold the object.
    pub polarity: Polarity,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub event_at_unix_nanos: Option<u64>,
}

impl From<WireEnrichedStatement> for RecallStatementDto {
    fn from(s: WireEnrichedStatement) -> Self {
        Self {
            id: uuid_string(&s.id),
            subject_name: s.subject_name,
            predicate: s.predicate,
            object_label: s.object_label,
            object_entity_id: s.object_entity_id.as_ref().map(uuid_string),
            confidence: s.confidence,
            polarity: s.polarity,
            event_at_unix_nanos: s.event_at_unix_nanos,
        }
    }
}

/// A typed edge between two entities around this memory.
#[derive(Debug, Serialize)]
pub struct RecallRelationDto {
    /// The source endpoint's display name, or `null` when every subject who
    /// named that entity has been erased. The edge is still real.
    pub from_name: Option<String>,
    pub predicate: String,
    /// The target endpoint's display name, or `null`, for the same reason.
    pub to_name: Option<String>,
    pub polarity: Polarity,
    pub modality: Modality,
    pub recurrence: Recurrence,
}

impl From<WireEnrichedRelation> for RecallRelationDto {
    fn from(r: WireEnrichedRelation) -> Self {
        let (modality, recurrence) = r.modality.qualification();
        Self {
            from_name: r.from_name,
            predicate: r.predicate,
            to_name: r.to_name,
            polarity: r.polarity.into(),
            modality,
            recurrence,
        }
    }
}

/// The result of a checked relationship read, by `state`.
#[derive(Debug, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum RecallCheckedAnswerDto {
    /// A single checked value and its evidence.
    Value { row: RecallCheckedRowDto },
    /// The checked values in result order, with evidence for each row.
    List { rows: Vec<RecallCheckedRowDto> },
    /// An exact unsigned count as a decimal string and its evidence.
    Count { count: String, sources: Vec<String> },
    /// The read established that the requested result is absent.
    Absent,
    /// The read could not resolve a unique result.
    Ambiguous,
    /// The read stopped before establishing or delivering an answer.
    Incomplete { reason: RecallCheckedStopDto },
}

impl From<CheckedAnswerWire> for RecallCheckedAnswerDto {
    fn from(answer: CheckedAnswerWire) -> Self {
        match answer {
            CheckedAnswerWire::Value { row } => Self::Value { row: row.into() },
            CheckedAnswerWire::List { rows } => Self::List {
                rows: rows.into_iter().map(Into::into).collect(),
            },
            CheckedAnswerWire::Count { count, sources } => Self::Count {
                count: count.to_string(),
                sources: checked_source_ids(sources),
            },
            CheckedAnswerWire::Absent => Self::Absent,
            CheckedAnswerWire::Ambiguous => Self::Ambiguous,
            CheckedAnswerWire::Incomplete { reason } => Self::Incomplete {
                reason: reason.into(),
            },
        }
    }
}

/// A checked value and the admitted source memories that cite it.
#[derive(Debug, Serialize)]
pub struct RecallCheckedRowDto {
    pub value: RecallCheckedValueDto,
    /// Decimal memory IDs in citation order.
    pub sources: Vec<String>,
}

impl From<CheckedRowWire> for RecallCheckedRowDto {
    fn from(row: CheckedRowWire) -> Self {
        Self {
            value: row.value.into(),
            sources: checked_source_ids(row.sources),
        }
    }
}

fn checked_source_ids(sources: CheckedSourcesWire) -> Vec<String> {
    sources.into_iter().map(|id| id.to_string()).collect()
}

/// A checked value in its declared representation, by `type`.
#[derive(Debug, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum RecallCheckedValueDto {
    /// A typed claim value.
    Claim { value: RecallClaimValueDto },
    /// A Boolean result.
    Boolean { value: bool },
    /// A typed statement object.
    Statement { value: StatementObjectDto },
}

impl From<CheckedValueWire> for RecallCheckedValueDto {
    fn from(value: CheckedValueWire) -> Self {
        match value {
            CheckedValueWire::Claim { value } => Self::Claim {
                value: value.into(),
            },
            CheckedValueWire::Boolean { value } => Self::Boolean { value },
            CheckedValueWire::Statement { value } => Self::Statement {
                value: value.into(),
            },
        }
    }
}

/// Why the checked read could not establish or deliver an answer.
#[derive(Debug, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RecallCheckedStopDto {
    Unbound,
    BindingBudget,
    Unavailable,
    Deadline,
    RowBudget,
    WorkBudget,
    FrontierBudget,
    PageBudget,
    SourceUnavailable,
    UnsupportedProjection,
    PremiseUnproven,
    Execution,
}

impl From<CheckedStopWire> for RecallCheckedStopDto {
    fn from(stop: CheckedStopWire) -> Self {
        match stop {
            CheckedStopWire::Unbound => Self::Unbound,
            CheckedStopWire::BindingBudget => Self::BindingBudget,
            CheckedStopWire::Unavailable => Self::Unavailable,
            CheckedStopWire::Deadline => Self::Deadline,
            CheckedStopWire::RowBudget => Self::RowBudget,
            CheckedStopWire::WorkBudget => Self::WorkBudget,
            CheckedStopWire::FrontierBudget => Self::FrontierBudget,
            CheckedStopWire::PageBudget => Self::PageBudget,
            CheckedStopWire::SourceUnavailable => Self::SourceUnavailable,
            CheckedStopWire::UnsupportedProjection => Self::UnsupportedProjection,
            CheckedStopWire::PremiseUnproven => Self::PremiseUnproven,
            CheckedStopWire::Execution => Self::Execution,
        }
    }
}

/// `POST /v1/recall` response.
#[derive(Debug, Serialize)]
pub struct RecallResponseDto {
    pub shape: &'static str,
    /// Whether every memory the answer rests on is in `memories`.
    ///
    /// False means *this is the answer and I could not show you all of it*:
    /// a filter, the result bound, the token budget or a declining retriever
    /// lane removed evidence. For a `passages` answer the returned set IS
    /// the evidence, so any drop makes it false — most often because
    /// `max_results` cut a longer list. It never changes the shape.
    pub evidence_complete: bool,
    /// Whether a `passages` answer found anything that answers the query.
    /// `no_match` returns no memories and tells that apart from an empty
    /// space; every other shape is `unjudged`.
    pub relevance: RecallRelevanceDto,
    /// Whether the entities the query names hold the facts that answer it.
    /// Absent when the recall did not check: a cell, event or scalar answer,
    /// or a query that names no known entity.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub premise: Option<RecallPremiseDto>,
    pub memories: Vec<MemoryHit>,
    pub shape_disposition: ShapeDispositionDto,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub empty_reason: Option<EmptyReasonDto>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub emptied_by_state: Option<ClaimStateDto>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cell: Option<RecallCellDto>,
    pub claims: Vec<RecallClaimDto>,
    /// What each holder the query binds has under the spans its cue binds,
    /// past the hit limit, in plan order; bounded by the response's encoded
    /// size. Empty when the recall bound none.
    pub sets: Vec<RecallSetDto>,
    /// The graph paths the query's chain of relations walked from the
    /// subjects it binds: at most six, complete paths before partial ones,
    /// each group by descending score. Empty when the recall walked no
    /// chain.
    pub paths: Vec<RecallPathDto>,
    /// The checked relationship result, or `null` when none was returned.
    pub checked_answer: Option<RecallCheckedAnswerDto>,
    /// Lowercase hex cursor for the next page of `claims`, sent back as
    /// `claims_cursor`. Absent when there is no further page.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub claims_next_cursor: Option<String>,
    pub is_final: bool,
    pub cumulative_count: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub estimated_remaining: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trace: Option<Box<RecallTraceDto>>,
    /// The space's settled watermark when the read started, as a decimal
    /// string: every write at or below it is fully visible to this read
    /// (meaning, links, facts). A memory matched by text can be newer.
    pub settled_through_lsn: String,
    /// The space's newest accepted write when the read started, as a decimal
    /// string.
    pub accepted_write_lsn: String,
    /// The part of the read pipeline this answer was read without. Absent
    /// when the recall ran whole.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub degraded: Option<RecallDegradedDto>,
}

impl RecallResponseDto {
    /// Flatten the streamed results and carry the final frame's metadata,
    /// naming each space by `spaces`.
    #[must_use]
    pub fn from_frames(
        mut frames: Vec<RecallResponseFrameWire>,
        spaces: &SpaceNames,
        include_text: bool,
    ) -> Self {
        let trace = frames
            .iter_mut()
            .rev()
            .find_map(|frame| frame.trace.take())
            .map(|trace| Box::new(RecallTraceDto::new(*trace, spaces)));
        let final_frame = frames.pop();
        let mut response = Self {
            shape: answer_shape_str(AnswerShapeWire::Passages),
            shape_disposition: ShapeDispositionWire::default().into(),
            empty_reason: None,
            emptied_by_state: None,
            cell: None,
            claims: Vec::new(),
            sets: Vec::new(),
            paths: Vec::new(),
            checked_answer: None,
            claims_next_cursor: None,
            evidence_complete: false,
            relevance: RecallRelevanceDto::Unjudged,
            premise: None,
            memories: Vec::new(),
            is_final: false,
            cumulative_count: 0,
            estimated_remaining: None,
            trace,
            settled_through_lsn: "0".to_owned(),
            accepted_write_lsn: "0".to_owned(),
            degraded: None,
        };
        for frame in frames {
            response.memories.extend(
                frame
                    .memories
                    .into_iter()
                    .map(|m| MemoryHit::new(m, spaces, include_text)),
            );
            response
                .claims
                .extend(frame.claims.into_iter().map(RecallClaimDto::from));
        }
        if let Some(frame) = final_frame {
            response.shape = answer_shape_str(frame.shape);
            response.shape_disposition = frame.shape_disposition.into();
            response.empty_reason = frame.empty_reason.map(Into::into);
            response.emptied_by_state = frame.emptied_by_state.map(Into::into);
            response.cell = frame.cell.map(RecallCellDto::from);
            response.evidence_complete = frame.evidence_complete;
            response.relevance = frame.relevance.into();
            response.premise = frame.premise.map(Into::into);
            response.checked_answer = frame.checked_answer.map(|answer| (*answer).into());
            response.sets = frame
                .sets
                .iter()
                .map(|set| RecallSetDto::new(set, include_text))
                .collect();
            response.paths = frame
                .paths
                .iter()
                .map(|path| RecallPathDto::new(path, include_text))
                .collect();
            response.memories.extend(
                frame
                    .memories
                    .into_iter()
                    .map(|m| MemoryHit::new(m, spaces, include_text)),
            );
            response
                .claims
                .extend(frame.claims.into_iter().map(RecallClaimDto::from));
            response.claims_next_cursor = (!frame.claims_next_cursor.is_empty())
                .then(|| hex_encode(&frame.claims_next_cursor));
            response.is_final = frame.is_final;
            response.cumulative_count = frame.cumulative_count;
            response.estimated_remaining = frame.estimated_remaining;
            response.settled_through_lsn = frame.settled_through_lsn.to_string();
            response.accepted_write_lsn = frame.accepted_write_lsn.to_string();
            response.degraded = frame.degraded.map(Into::into);
        }
        if let Some(trace) = &mut response.trace {
            trace.matched_questions = response
                .memories
                .iter()
                .filter_map(|hit| {
                    hit.matched_question
                        .as_ref()
                        .map(|question| RecallTraceMatchedQuestionDto {
                            memory_id: hit.memory_id.clone(),
                            question: question.clone(),
                        })
                })
                .collect();
        }
        response
    }
}

/// The JSON spelling of an answer shape.
fn answer_shape_str(shape: AnswerShapeWire) -> &'static str {
    match shape {
        AnswerShapeWire::Singular => "singular",
        AnswerShapeWire::Set => "set",
        AnswerShapeWire::Contested => "contested",
        AnswerShapeWire::Scalar => "scalar",
        AnswerShapeWire::Empty => "empty",
        AnswerShapeWire::Passages => "passages",
    }
}

/// `DELETE /v1/memories` body.
#[derive(Debug, Deserialize)]
pub struct ForgetBody {
    /// Decimal string of the 128-bit memory id.
    pub memory_id: String,
    #[serde(default)]
    pub hard: bool,
}

impl ForgetBody {
    /// Parse the decimal id string to a wire id.
    pub fn parse_id(&self) -> Result<WireMemoryId, String> {
        parse_memory_id(&self.memory_id)
    }
}

/// `DELETE /v1/memories` response.
#[derive(Debug, Serialize)]
pub struct ForgetResponseDto {
    pub memory_id: String,
    pub was_already_forgotten: bool,
    pub edges_removed: u32,
    /// Restore deadline in Unix nanoseconds, or null when no deadline exists.
    pub restore_until: Option<u64>,
}

/// `POST /v1/memories/{id}/restore` response.
#[derive(Debug, Serialize)]
pub struct MemoryRestoreResponseDto {
    pub memory_id: String,
    pub outcome: MemoryRestoreOutcomeDto,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum MemoryRestoreOutcomeDto {
    Restored,
    AlreadyActive,
}

impl From<RestoreResponse> for MemoryRestoreResponseDto {
    fn from(response: RestoreResponse) -> Self {
        Self {
            memory_id: response.memory_id.to_string(),
            outcome: match response.outcome {
                RestoreOutcome::Restored => MemoryRestoreOutcomeDto::Restored,
                RestoreOutcome::AlreadyActive => MemoryRestoreOutcomeDto::AlreadyActive,
            },
        }
    }
}

/// `POST /v1/memories/{id}/reextract` response.
#[derive(Debug, Serialize)]
pub struct MemoryReextractResponseDto {
    pub memory_id: String,
    pub outcome: MemoryReextractOutcomeDto,
    pub write_lsn: String,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum MemoryReextractOutcomeDto {
    Queued,
    AlreadyExtracted,
}

impl From<ReextractResponse> for MemoryReextractResponseDto {
    fn from(response: ReextractResponse) -> Self {
        Self {
            memory_id: response.memory_id.to_string(),
            outcome: match response.outcome {
                ReextractOutcome::Queued => MemoryReextractOutcomeDto::Queued,
                ReextractOutcome::AlreadyExtracted => MemoryReextractOutcomeDto::AlreadyExtracted,
            },
            write_lsn: response.write_lsn.to_string(),
        }
    }
}

impl From<ForgetResponse> for ForgetResponseDto {
    fn from(r: ForgetResponse) -> Self {
        Self {
            memory_id: r.memory_id.to_string(),
            was_already_forgotten: r.was_already_forgotten,
            edges_removed: r.edges_removed,
            restore_until: r.restore_until,
        }
    }
}

// ---- memory list (GET /v1/memories) --------------------------------------

/// `GET /v1/memories` query parameters.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MemoryListQuery {
    limit: Option<String>,
    cursor: Option<String>,
    dir: Option<String>,
    sort: Option<String>,
    q: Option<String>,
    kinds: Option<String>,
    state: Option<String>,
    pipeline: Option<String>,
    speaker: Option<String>,
    entity: Option<String>,
    session: Option<String>,
    ids: Option<String>,
    ingested_from: Option<String>,
    ingested_to: Option<String>,
}

type InvalidListField = (&'static str, &'static str);

impl MemoryListQuery {
    pub fn into_request(self) -> Result<MemoryListRequest, InvalidListField> {
        let limit = super::bounded(
            "limit",
            list_number(self.limit.as_deref(), "limit")?,
            50,
            100,
        )
        .map_err(|_| ("limit", "must be in 1..=100"))?;
        let dir = match self.dir.as_deref() {
            None | Some("desc") => MemoryListDirWire::Desc,
            Some("asc") => MemoryListDirWire::Asc,
            Some(_) => return Err(("dir", "must be asc or desc")),
        };
        if !matches!(self.sort.as_deref(), None | Some("created")) {
            return Err(("sort", "must be created"));
        }
        let ingested_from = list_number(self.ingested_from.as_deref(), "ingested_from")?;
        let ingested_to = list_number(self.ingested_to.as_deref(), "ingested_to")?;
        if let (Some(from), Some(to)) = (ingested_from, ingested_to) {
            if from > to {
                return Err(("ingested_to", "must be at or after ingested_from"));
            }
        }
        let ids = match self.ids.as_deref() {
            Some(raw) => list_ids(raw)?,
            None => Vec::new(),
        };
        let cursor = self.cursor.as_deref().map(list_cursor).transpose()?;
        let entity = self.entity.as_deref().map(list_entity).transpose()?;
        Ok(MemoryListRequest {
            sort: MemoryListSortWire::Created,
            dir,
            limit,
            cursor: cursor.unwrap_or_default(),
            kinds: super::csv(self.kinds.as_ref(), super::memory_kind)
                .map_err(|_| ("kinds", "must contain comma-separated memory kinds"))?
                .unwrap_or_default(),
            q: self.q,
            state: list_enum::<MemoryListStateWire>(self.state.as_deref(), "state")?
                .unwrap_or_default(),
            pipeline: list_enum::<MemoryListPipelineWire>(self.pipeline.as_deref(), "pipeline")?,
            speaker: self.speaker,
            entity,
            session: self
                .session
                .as_deref()
                .map(str::parse::<DecimalU64>)
                .transpose()
                .map_err(|_| ("session", "must be an unsigned integer"))?
                .map(DecimalU64::get),
            ids,
            ingested_from,
            ingested_to,
            act_as: None,
        })
    }
}

fn list_cursor(raw: &str) -> Result<Vec<u8>, InvalidListField> {
    let invalid = ("cursor", "must be a hex continuation token");
    if raw.is_empty() || !raw.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(invalid);
    }
    hex_decode(raw).map_err(|_| invalid)
}

fn list_entity(raw: &str) -> Result<[u8; 16], InvalidListField> {
    let invalid = ("entity", "must be a UUID");
    let canonical = raw.len() == 36
        && raw.bytes().enumerate().all(|(index, byte)| {
            if matches!(index, 8 | 13 | 18 | 23) {
                byte == b'-'
            } else {
                byte.is_ascii_hexdigit()
            }
        });
    let compact = raw.len() == 32 && raw.bytes().all(|byte| byte.is_ascii_hexdigit());
    if !(canonical || compact) {
        return Err(invalid);
    }
    super::parse_uuid(raw).map_err(|_| invalid)
}

fn list_number<T: std::str::FromStr>(
    raw: Option<&str>,
    field: &'static str,
) -> Result<Option<T>, InvalidListField> {
    raw.map(|value| {
        value
            .parse()
            .map_err(|_| (field, "must be an unsigned integer"))
    })
    .transpose()
}

fn list_enum<T: serde::de::DeserializeOwned>(
    raw: Option<&str>,
    field: &'static str,
) -> Result<Option<T>, InvalidListField> {
    raw.map(|value| {
        T::deserialize(serde::de::value::StrDeserializer::<serde::de::value::Error>::new(value))
            .map_err(|_| (field, "contains an unsupported value"))
    })
    .transpose()
}

fn list_ids(raw: &str) -> Result<Vec<WireMemoryId>, InvalidListField> {
    const MAX_IDS: usize = 100;
    let mut ids = Vec::new();
    for id in raw.split(',') {
        if ids.len() == MAX_IDS {
            return Err(("ids", "must contain at most 100 memory IDs"));
        }
        if id.is_empty() || !id.bytes().all(|byte| byte.is_ascii_digit()) {
            return Err(("ids", "must contain comma-separated decimal memory IDs"));
        }
        ids.push(
            super::parse_memory_id(id)
                .map_err(|_| ("ids", "contains an out-of-range memory ID"))?,
        );
    }
    Ok(ids)
}

#[derive(Debug, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum MemoryLifecycleDto {
    Current,
    Superseded {
        superseded_by: String,
    },
    Forgotten {
        forgotten_at: u64,
        #[serde(skip_serializing_if = "Option::is_none")]
        restore_until: Option<u64>,
    },
}

impl From<MemoryLifecycleWire> for MemoryLifecycleDto {
    fn from(lifecycle: MemoryLifecycleWire) -> Self {
        match lifecycle {
            MemoryLifecycleWire::Current => Self::Current,
            MemoryLifecycleWire::Superseded { superseded_by } => Self::Superseded {
                superseded_by: superseded_by.to_string(),
            },
            MemoryLifecycleWire::Forgotten {
                forgotten_at,
                restore_until,
            } => Self::Forgotten {
                forgotten_at,
                restore_until,
            },
        }
    }
}

/// Write provenance. Absent fields are omitted, and an absent source omits `source`.
#[derive(Serialize)]
pub struct MemorySourceDto {
    /// The caller's opaque request ID.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub client_request_id: Option<String>,
    /// The authenticated principal's key ID as a hyphenated UUID.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub key_id: Option<String>,
}

impl From<MemorySourceWire> for MemorySourceDto {
    fn from(source: MemorySourceWire) -> Self {
        Self {
            client_request_id: source.client_request_id.map(|id| id.as_str().to_owned()),
            key_id: source.key_id.as_ref().map(uuid_string),
        }
    }
}

impl std::fmt::Debug for MemorySourceDto {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MemorySourceDto").finish_non_exhaustive()
    }
}

/// One memory in a scoped page.
#[derive(Debug, Serialize)]
pub struct MemoryListItemDto {
    pub memory_id: String,
    pub text: String,
    pub kind: MemoryKindDto,
    pub speaker: Option<String>,
    pub space_id: String,
    /// `null` for a sessionless memory.
    pub session_id: Option<String>,
    pub session_ordinal: Option<u64>,
    pub lifecycle: MemoryLifecycleDto,
    /// Brain ingestion time in Unix nanoseconds, as a decimal string.
    pub ingested_at: String,
    /// Source creation time at its stated precision.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub created_at: Option<CreatedAtDto>,
    pub salience_now: f32,
    pub salience_initial: f32,
    pub counts: Known<MemoryRowCounts>,
    pub pipeline: MemoryPipelineWire,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<MemorySourceDto>,
}

impl MemoryListItemDto {
    #[must_use]
    pub fn new(m: MemoryListItem, space_id: String) -> Self {
        Self {
            memory_id: m.memory_id.to_string(),
            text: m.text,
            kind: MemoryKindDto::from_byte(m.kind),
            speaker: m.speaker,
            space_id,
            session_id: super::session::row_session_id(m.session_id),
            session_ordinal: m.session_ordinal,
            lifecycle: m.lifecycle.into(),
            ingested_at: m.ingested_at.to_string(),
            created_at: m.created_at.map(Into::into),
            salience_now: m.salience_now,
            salience_initial: m.salience_initial,
            counts: m.counts,
            pipeline: m.pipeline,
            source: m.source.map(MemorySourceDto::from),
        }
    }
}

#[derive(Debug, Serialize)]
pub struct MemoryListMetaDto {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
    pub total: MemoryListTotalWire,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scanned_through: Option<u64>,
}

#[derive(Debug, Serialize)]
pub struct MemoryListPageDto {
    pub data: Vec<MemoryListItemDto>,
    pub meta: MemoryListMetaDto,
}

impl MemoryListPageDto {
    #[must_use]
    pub fn new(page: MemoryListResponseFrame, space_id: &str) -> Self {
        Self {
            data: page
                .items
                .into_iter()
                .map(|item| MemoryListItemDto::new(item, space_id.to_owned()))
                .collect(),
            meta: MemoryListMetaDto {
                next_cursor: (!page.next_cursor.is_empty()).then(|| hex_encode(&page.next_cursor)),
                total: page.total,
                scanned_through: page.scanned_through,
            },
        }
    }
}

/// `GET /v1/memories/{id}/history` query parameters.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MemoryHistoryQuery {
    limit: Option<String>,
    cursor: Option<String>,
}

impl MemoryHistoryQuery {
    pub fn into_request(self, id: &str) -> Result<MemoryHistoryRequest, ApiError> {
        if !id.bytes().all(|byte| byte.is_ascii_digit()) {
            return Err(ApiError::invalid_field("id", "must be a decimal memory id"));
        }
        let memory_id = super::parse_memory_id(id)
            .map_err(|_| ApiError::invalid_field("id", "memory id is out of range"))?;
        let supplied = list_number(self.limit.as_deref(), "limit")
            .map_err(|(field, message)| ApiError::invalid_field(field, message))?;
        let limit = super::bounded("limit", supplied, 50, 100)
            .map_err(|_| ApiError::invalid_field("limit", "must be in 1..=100"))?;
        let cursor = self
            .cursor
            .as_deref()
            .map(list_cursor)
            .transpose()
            .map_err(|(field, message)| ApiError::invalid_field(field, message))?;
        Ok(MemoryHistoryRequest {
            memory_id,
            limit,
            cursor: cursor.unwrap_or_default(),
            act_as: None,
        })
    }
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum MemoryHistoryChangeDto {
    Stored,
    FactAdded,
    FactSuperseded,
    FactRetracted,
    RelationAdded,
    RelationSuperseded,
    Linked,
    Unlinked,
    Superseded,
    Forgotten,
    Restored,
    Reextracted,
}

impl From<MemoryHistoryKind> for MemoryHistoryChangeDto {
    fn from(change: MemoryHistoryKind) -> Self {
        match change {
            MemoryHistoryKind::Stored => Self::Stored,
            MemoryHistoryKind::FactAdded => Self::FactAdded,
            MemoryHistoryKind::FactSuperseded => Self::FactSuperseded,
            MemoryHistoryKind::FactRetracted => Self::FactRetracted,
            MemoryHistoryKind::RelationAdded => Self::RelationAdded,
            MemoryHistoryKind::RelationSuperseded => Self::RelationSuperseded,
            MemoryHistoryKind::Linked => Self::Linked,
            MemoryHistoryKind::Unlinked => Self::Unlinked,
            MemoryHistoryKind::Superseded => Self::Superseded,
            MemoryHistoryKind::Forgotten => Self::Forgotten,
            MemoryHistoryKind::Restored => Self::Restored,
            MemoryHistoryKind::Reextracted => Self::Reextracted,
        }
    }
}

#[derive(Debug, Serialize)]
pub struct MemoryHistoryEntryDto {
    pub at: u64,
    pub change: MemoryHistoryChangeDto,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub object_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub by_memory: Option<String>,
    /// The subject id a `subject` change acted as; absent for any other actor.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub actor: Option<String>,
    /// `extraction` or `subject`; absent when the change recorded no actor.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub actor_kind: Option<MemoryHistoryActorKindDto>,
}

/// Who made a history change.
#[derive(Debug, Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum MemoryHistoryActorKindDto {
    /// Brain's extraction derived the change from the memory's text.
    Extraction,
    /// A caller's write; `actor` names the subject it acted as.
    Subject,
}

impl From<MemoryHistoryActorKind> for MemoryHistoryActorKindDto {
    fn from(kind: MemoryHistoryActorKind) -> Self {
        match kind {
            MemoryHistoryActorKind::Extraction => Self::Extraction,
            MemoryHistoryActorKind::Subject => Self::Subject,
        }
    }
}

impl From<MemoryHistoryEntry> for MemoryHistoryEntryDto {
    fn from(entry: MemoryHistoryEntry) -> Self {
        Self {
            at: entry.at,
            change: entry.change.into(),
            object_id: entry.object_id.as_ref().map(uuid_string),
            by_memory: entry.by_memory.map(|id| id.to_string()),
            actor: entry.actor.as_ref().map(uuid_string),
            actor_kind: entry.actor_kind.map(Into::into),
        }
    }
}

#[derive(Debug, Serialize)]
pub struct MemoryHistoryMetaDto {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub truncated_before: Option<u64>,
}

/// Chronological memory changes with pagination and truncation metadata.
#[derive(Debug, Serialize)]
pub struct MemoryHistoryPageDto {
    pub data: Vec<MemoryHistoryEntryDto>,
    pub meta: MemoryHistoryMetaDto,
}

impl From<MemoryHistoryResponse> for MemoryHistoryPageDto {
    fn from(page: MemoryHistoryResponse) -> Self {
        Self {
            data: page.items.into_iter().map(Into::into).collect(),
            meta: MemoryHistoryMetaDto {
                next_cursor: (!page.next_cursor.is_empty()).then(|| hex_encode(&page.next_cursor)),
                truncated_before: page.truncated_before,
            },
        }
    }
}

/// `GET /v1/memories/{id}/similar` query parameters.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MemorySimilarQuery {
    limit: Option<String>,
    min_score: Option<f64>,
    #[serde(default)]
    same_speaker: bool,
}

impl MemorySimilarQuery {
    pub fn into_request(self, id: &str) -> Result<MemorySimilarRequest, ApiError> {
        if !id.bytes().all(|byte| byte.is_ascii_digit()) {
            return Err(ApiError::invalid_field("id", "must be a decimal memory id"));
        }
        let memory_id = super::parse_memory_id(id)
            .map_err(|_| ApiError::invalid_field("id", "memory id is out of range"))?;
        let supplied = list_number(self.limit.as_deref(), "limit")
            .map_err(|(field, message)| ApiError::invalid_field(field, message))?;
        let limit = super::bounded("limit", supplied, 10, 100)
            .map_err(|_| ApiError::invalid_field("limit", "must be in 1..=100"))?;
        if self
            .min_score
            .is_some_and(|score| !(0.0..=1.0).contains(&score))
        {
            return Err(ApiError::invalid_field(
                "min_score",
                "must be finite and in 0..=1",
            ));
        }
        #[allow(clippy::cast_possible_truncation)]
        let min_score = self.min_score.map(|score| score as f32);
        Ok(MemorySimilarRequest {
            memory_id,
            limit: Some(limit),
            min_score,
            same_speaker: self.same_speaker,
            act_as: None,
        })
    }
}

#[derive(Debug, Serialize)]
pub struct MemorySimilarItemDto {
    #[serde(flatten)]
    pub memory: MemoryListItemDto,
    pub score: f32,
}

#[derive(Debug, Serialize)]
pub struct MemorySimilarMetaDto {
    pub incomplete: bool,
}

#[derive(Debug, Serialize)]
pub struct MemorySimilarPageDto {
    pub data: Vec<MemorySimilarItemDto>,
    pub meta: MemorySimilarMetaDto,
}

impl MemorySimilarPageDto {
    #[must_use]
    pub fn new(page: MemorySimilarResponse, space_id: &str) -> Self {
        Self {
            data: page
                .items
                .into_iter()
                .map(|item| MemorySimilarItemDto {
                    memory: MemoryListItemDto::new(item.memory, space_id.to_owned()),
                    score: item.score,
                })
                .collect(),
            meta: MemorySimilarMetaDto {
                incomplete: page.incomplete,
            },
        }
    }
}

/// `GET /v1/memories/{id}/related` query parameters.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MemoryRelatedQuery {
    group: Option<String>,
    limit: Option<String>,
    cursor: Option<String>,
}

impl MemoryRelatedQuery {
    pub fn into_request(self, id: &str) -> Result<MemoryRelatedRequest, ApiError> {
        if !id.bytes().all(|byte| byte.is_ascii_digit()) {
            return Err(ApiError::invalid_field("id", "must be a decimal memory id"));
        }
        let memory_id = super::parse_memory_id(id)
            .map_err(|_| ApiError::invalid_field("id", "memory id is out of range"))?;
        let supplied = list_number(self.limit.as_deref(), "limit")
            .map_err(|(field, message)| ApiError::invalid_field(field, message))?;
        let limit = super::bounded("limit", supplied, 5, 100)
            .map_err(|_| ApiError::invalid_field("limit", "must be in 1..=100"))?;
        if self.cursor.is_some() && self.group.is_none() {
            return Err(ApiError::invalid_field("cursor", "requires group"));
        }
        let group = self
            .group
            .as_deref()
            .map(|group| {
                MemoryRelatedGroupKind::deserialize(serde::de::value::StrDeserializer::<
                    serde::de::value::Error,
                >::new(group))
                .map_err(|_| ApiError::invalid_field("group", "unknown related group"))
            })
            .transpose()?;
        let cursor = self
            .cursor
            .as_deref()
            .map(list_cursor)
            .transpose()
            .map_err(|(field, message)| ApiError::invalid_field(field, message))?;
        Ok(MemoryRelatedRequest {
            memory_id,
            limit,
            group,
            cursor: cursor.unwrap_or_default(),
            act_as: None,
        })
    }
}

/// One related memory, listed once per group.
#[derive(Debug, Serialize)]
pub struct MemoryRelatedItemDto {
    #[serde(flatten)]
    pub memory: MemoryListItemDto,
    /// Every entity or relation-pair id (UUID) the memory shares with the
    /// anchor memory in a shared group; empty in the other groups.
    pub via: Vec<String>,
}

#[derive(Debug, Serialize)]
pub struct MemoryRelatedGroupDto {
    pub group: MemoryRelatedGroupKind,
    /// Distinct related memories when `count_exact`; otherwise the group's
    /// evidence pair count, an upper bound on them.
    pub count: u64,
    pub count_exact: bool,
    pub items: Vec<MemoryRelatedItemDto>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct MemoryRelatedMetaDto {}

#[derive(Debug, Serialize)]
pub struct MemoryRelatedPageDto {
    pub data: Vec<MemoryRelatedGroupDto>,
    pub meta: MemoryRelatedMetaDto,
}

impl MemoryRelatedPageDto {
    #[must_use]
    pub fn new(page: MemoryRelatedResponse, space_id: &str) -> Self {
        Self {
            data: page
                .groups
                .into_iter()
                .map(|group| MemoryRelatedGroupDto {
                    group: group.group,
                    count: group.count,
                    count_exact: group.count_exact,
                    items: group
                        .items
                        .into_iter()
                        .map(|item| MemoryRelatedItemDto {
                            memory: MemoryListItemDto::new(item.memory, space_id.to_owned()),
                            via: item.via.iter().map(uuid_string).collect(),
                        })
                        .collect(),
                    next_cursor: (!group.next_cursor.is_empty())
                        .then(|| hex_encode(&group.next_cursor)),
                })
                .collect(),
            meta: MemoryRelatedMetaDto {},
        }
    }
}

/// Canonical memory detail from a single scoped snapshot.
#[derive(Debug, Serialize)]
pub struct MemoryDetailDto {
    pub memory_id: String,
    pub text: String,
    pub kind: MemoryKindDto,
    pub speaker: Option<String>,
    pub space_id: String,
    /// `null` for a sessionless memory.
    pub session_id: Option<String>,
    pub session_ordinal: Option<u64>,
    pub lifecycle: MemoryLifecycleDto,
    /// Brain ingestion time in Unix nanoseconds, as a decimal string.
    pub ingested_at: String,
    /// Source creation time at its stated precision.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub created_at: Option<CreatedAtDto>,
    pub salience_now: f32,
    pub salience_initial: f32,
    pub counts: Known<MemoryRowCounts>,
    pub text_len: u32,
    pub lsn: String,
    pub stored_at: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub supersedes: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub superseded_by: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub restore_until: Option<u64>,
    pub pipeline: Option<MemoryPipelineDetailWire>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<MemorySourceDto>,
}

impl MemoryDetailDto {
    #[must_use]
    pub fn new(detail: MemoryGetResponse, space_id: String) -> Self {
        let row = MemoryListItemDto::new(detail.memory, space_id);
        let restore_until = match &row.lifecycle {
            MemoryLifecycleDto::Forgotten { restore_until, .. } => *restore_until,
            MemoryLifecycleDto::Current | MemoryLifecycleDto::Superseded { .. } => None,
        };

        Self {
            memory_id: row.memory_id,
            text: row.text,
            kind: row.kind,
            speaker: row.speaker,
            space_id: row.space_id,
            session_id: row.session_id,
            session_ordinal: row.session_ordinal,
            lifecycle: row.lifecycle,
            ingested_at: row.ingested_at,
            created_at: row.created_at,
            salience_now: row.salience_now,
            salience_initial: row.salience_initial,
            counts: row.counts,
            source: row.source,
            text_len: detail.text_len,
            lsn: detail.lsn.to_string(),
            stored_at: detail.stored_at,
            supersedes: detail.supersedes.map(|id| id.to_string()),
            superseded_by: detail.superseded_by.map(|id| id.to_string()),
            restore_until,
            pipeline: match detail.pipeline {
                Known::Exact { value } => Some(value),
                Known::Unknown { .. } => None,
            },
        }
    }
}

// ---- memory inspect (GET /v1/memories/{id}/inspect) ----------------------

/// Bounds the anatomy sections, selects the traced view and resumes traced
/// pages by collection.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MemoryInspectQuery {
    pub section_limit: Option<String>,
    pub as_of: Option<u64>,
    pub include: Option<String>,
    #[serde(default)]
    pub trace: bool,
    pub limit: Option<u32>,
    pub assertions: Option<String>,
    pub detect_findings: Option<String>,
    pub compose_used: Option<String>,
    pub compose_unused: Option<String>,
    pub compose_outcomes: Option<String>,
    pub admit_outcomes: Option<String>,
    pub admit_downgrades: Option<String>,
    pub admit_diagnostics: Option<String>,
}

impl MemoryInspectQuery {
    pub fn into_request(self, memory_id: WireMemoryId) -> Result<MemoryInspectRequest, ApiError> {
        let cursors = [
            (
                "assertions",
                InspectCollectionKey::Assertions,
                self.assertions,
            ),
            (
                "detect_findings",
                InspectCollectionKey::DetectFindings,
                self.detect_findings,
            ),
            (
                "compose_used",
                InspectCollectionKey::ComposeUsed,
                self.compose_used,
            ),
            (
                "compose_unused",
                InspectCollectionKey::ComposeUnused,
                self.compose_unused,
            ),
            (
                "compose_outcomes",
                InspectCollectionKey::ComposeOutcomes,
                self.compose_outcomes,
            ),
            (
                "admit_outcomes",
                InspectCollectionKey::AdmitOutcomes,
                self.admit_outcomes,
            ),
            (
                "admit_downgrades",
                InspectCollectionKey::AdmitDowngrades,
                self.admit_downgrades,
            ),
            (
                "admit_diagnostics",
                InspectCollectionKey::AdmitDiagnostics,
                self.admit_diagnostics,
            ),
        ];
        if !self.trace
            && (self.limit.is_some() || cursors.iter().any(|(_, _, cursor)| cursor.is_some()))
        {
            return Err(ApiError::bad_request("inspect paging requires trace=true"));
        }
        if self.limit == Some(0) {
            return Err(ApiError::bad_request("inspect limit must be positive"));
        }
        let cursors = cursors
            .into_iter()
            .filter_map(|(field, key, token)| token.map(|token| (field, key, token)))
            .map(|(field, key, token)| {
                let invalid = || ApiError::invalid_inspect_cursor(field);
                let mut bytes = [0; 54];
                let len = URL_SAFE_NO_PAD
                    .decode_slice(token, &mut bytes)
                    .map_err(|_| invalid())?;
                let cursor = bytes[..len].try_into().map_err(|_| invalid())?;
                Ok((key, InspectCursor::new(cursor)))
            })
            .collect::<Result<_, ApiError>>()?;
        let cursors: brain_db_sdk::wire::types::InspectCursors = cursors;
        let section_limit = match self.section_limit {
            None => 50,
            Some(raw) => {
                let invalid_limit =
                    || ApiError::invalid_field("section_limit", "must be between 1 and 200");
                let limit = raw.parse::<u32>().map_err(|_| invalid_limit())?;
                if !(1..=200).contains(&limit) {
                    return Err(invalid_limit());
                }
                limit
            }
        };
        let include = match self.include.as_deref() {
            None => Vec::new(),
            Some("vector") => vec![MemoryInspectInclude::Vector],
            Some(_) => return Err(ApiError::invalid_field("include", "expected vector")),
        };
        Ok(MemoryInspectRequest {
            memory_id,
            section_limit: Some(section_limit),
            as_of: self.as_of,
            include,
            act_as: None,
            trace: self.trace,
            limit: self.limit,
            cursors: (!cursors.is_empty()).then_some(cursors),
        })
    }
}

/// `GET /v1/memories/{id}/inspect` response — one memory's available anatomy:
/// bounded sections, the sections still pending, and on traced reads its source
/// context and one page per assertion and receipt collection.
///
/// An absent memory is a `404`, the same as every other single-resource read
/// on this edge: Brain answers `MemoryNotFound` in the `NotFound` category and
/// [`crate::error::ApiError::from_brain`] maps the category.
#[derive(Debug, Serialize)]
pub struct MemoryInspectDto {
    pub memory_id: String,
    pub text: String,
    pub sections: MemoryInspectSectionsDto,
    pub pending: Vec<MemoryInspectSectionName>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub vector: Option<Vec<f32>>,
    /// Source metadata, on traced reads.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_context: Option<SourceContextDto>,
    /// The current assertion and receipt pages of the memory's published
    /// derivation, on traced reads.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub assertion_inspect: Option<AssertionInspectDto>,
}

#[derive(Debug, Serialize)]
pub struct MemoryInspectSectionsDto {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub statements: Option<InspectSectionDto<InspectStatementDto>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub entities: Option<InspectSectionDto<InspectEntityDto>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub relations: Option<InspectSectionDto<InspectRelationDto>>,
    pub links: InspectSectionDto<MemoryEdgeDto>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub questions: Option<InspectSectionDto<InspectQuestionWire>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub keywords: Option<InspectSectionDto<InspectKeywordWire>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub indexing: Option<InspectSectionDto<InspectIndexDto>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exchange: Option<InspectSectionDto<ExchangeMemberDto>>,
}

#[derive(Debug, Serialize)]
pub struct InspectSectionDto<T> {
    pub items: Vec<T>,
    /// Exact count when available.
    pub total: Option<u64>,
    pub truncated: bool,
}

impl<T> InspectSectionDto<T> {
    fn project<W>(section: MemoryInspectSection<W>, project: impl FnMut(W) -> T) -> Self {
        Self {
            truncated: section.truncated
                || section
                    .total
                    .is_some_and(|total| total > section.rows.len() as u64),
            total: section.total,
            items: section.rows.into_iter().map(project).collect(),
        }
    }
}

#[derive(Debug, Serialize)]
pub struct InspectStatementDto {
    pub id: String,
    pub subject: String,
    pub predicate: String,
    pub object: StatementObjectDto,
    /// `negative` for a value the memory denies or replaces: the subject does
    /// not hold it.
    pub polarity: Polarity,
    pub kind: &'static str,
    pub confidence: f32,
    pub state: ClaimStateDto,
    pub valid_from: u64,
    pub valid_to: Option<u64>,
    pub superseded_by: Option<String>,
    pub templated_questions: Vec<String>,
}

impl From<InspectStatementWire> for InspectStatementDto {
    fn from(row: InspectStatementWire) -> Self {
        let kind = match row.kind {
            StatementKindWire::Fact => "fact",
            StatementKindWire::Preference => "preference",
            StatementKindWire::Event => "event",
            StatementKindWire::Attribute => "attribute",
            StatementKindWire::Relation => "relation",
            StatementKindWire::Directive => "directive",
            StatementKindWire::Custom(_) => "custom",
        };
        Self {
            id: uuid_string(&row.id),
            subject: uuid_string(&row.subject),
            predicate: row.predicate,
            object: row.object.into(),
            polarity: row.polarity,
            kind,
            confidence: row.confidence,
            state: row.state.into(),
            valid_from: row.valid_from,
            valid_to: row.valid_to,
            superseded_by: row.superseded_by.as_ref().map(uuid_string),
            templated_questions: row.templated_questions,
        }
    }
}

#[derive(Debug, Serialize)]
pub struct InspectEntityDto {
    pub id: String,
    pub name: Option<String>,
    pub type_qname: String,
    /// The entity's open kind (`person`, `organization`, `place`, `thing` or
    /// a user detection label); `null` when no labelled evidence named it.
    pub kind: Option<String>,
    pub aliases: Vec<String>,
}

impl From<InspectEntityWire> for InspectEntityDto {
    fn from(row: InspectEntityWire) -> Self {
        Self {
            id: uuid_string(&row.id),
            name: row.name,
            type_qname: row.type_qname,
            kind: row.kind,
            aliases: row.aliases,
        }
    }
}

#[derive(Debug, Serialize)]
pub struct InspectRelationDto {
    pub id: String,
    pub subject: String,
    pub predicate: String,
    pub object: String,
    pub valid_from: u64,
    pub valid_to: Option<u64>,
    pub state: InspectRelationStateWire,
    /// `negative`: the source denies the relation.
    pub polarity: Polarity,
}

impl From<InspectRelationWire> for InspectRelationDto {
    fn from(row: InspectRelationWire) -> Self {
        Self {
            id: uuid_string(&row.id),
            subject: uuid_string(&row.subject),
            predicate: row.predicate,
            object: uuid_string(&row.object),
            valid_from: row.valid_from,
            valid_to: row.valid_to,
            state: row.state,
            polarity: row.polarity,
        }
    }
}

#[derive(Debug, Serialize)]
pub struct InspectIndexDto {
    pub index: InspectIndexNameWire,
    pub state: &'static str,
    pub at: Option<u64>,
    /// What the index holds for this memory; present once it is settled.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub holds: Option<InspectIndexHoldsDto>,
}

/// What one index holds, shaped by the row's `index`.
#[derive(Debug, Serialize)]
#[serde(untagged)]
pub enum InspectIndexHoldsDto {
    Text { terms: u64, fields: u32 },
    Meaning { dims: u32 },
    Question { questions: u64 },
    Graph { entities: u64, relations: u64 },
    RelationshipSearch { links: u64 },
}

impl From<InspectIndexHoldsWire> for InspectIndexHoldsDto {
    fn from(holds: InspectIndexHoldsWire) -> Self {
        match holds {
            InspectIndexHoldsWire::Text { terms, fields } => Self::Text { terms, fields },
            InspectIndexHoldsWire::Meaning { dims } => Self::Meaning { dims },
            InspectIndexHoldsWire::Question { questions } => Self::Question { questions },
            InspectIndexHoldsWire::Graph {
                entities,
                relations,
            } => Self::Graph {
                entities,
                relations,
            },
            InspectIndexHoldsWire::RelationshipSearch { links } => {
                Self::RelationshipSearch { links }
            }
        }
    }
}

impl From<InspectIndexWire> for InspectIndexDto {
    fn from(row: InspectIndexWire) -> Self {
        let state = match row.state {
            MemoryPipelineWire::Settled => "settled",
            MemoryPipelineWire::Processing { .. } => "processing",
            MemoryPipelineWire::Failed { .. } => "failed",
            MemoryPipelineWire::Unknown { .. } => "unknown",
        };
        Self {
            index: row.index,
            state,
            at: row.at,
            holds: row.holds.map(Into::into),
        }
    }
}

/// One memory↔memory edge.
///
/// `peer` is a decimal string like `memory_id`, so it can be fed straight
/// back into `/v1/memories/{id}` or `/v1/links` without conversion.
#[derive(Debug, Serialize)]
pub struct MemoryEdgeDto {
    /// Snake-case kind name — the same vocabulary `POST /v1/links` accepts.
    pub kind: &'static str,
    /// `outgoing` = this memory is the edge's source.
    pub direction: &'static str,
    /// Decimal string of the memory at the other end.
    pub peer: String,
    pub weight: f32,
    pub created_at_unix_nanos: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub annotation: Option<String>,
}

impl From<MemoryEdgeWire> for MemoryEdgeDto {
    fn from(e: MemoryEdgeWire) -> Self {
        Self {
            kind: super::graph::edge_kind_str(e.kind),
            direction: match e.direction {
                EdgeDirectionWire::Outgoing => "outgoing",
                EdgeDirectionWire::Incoming => "incoming",
            },
            peer: e.peer.to_string(),
            weight: e.weight,
            created_at_unix_nanos: e.created_at_unix_nanos,
            annotation: e.annotation,
        }
    }
}

impl MemoryInspectDto {
    pub fn new(response: MemoryInspectResponse, include_vector: bool) -> Self {
        Self {
            memory_id: response.memory_id.to_string(),
            text: response.text,
            sections: MemoryInspectSectionsDto {
                statements: response
                    .statements
                    .map(|section| InspectSectionDto::project(section, InspectStatementDto::from)),
                entities: response
                    .entities
                    .map(|section| InspectSectionDto::project(section, InspectEntityDto::from)),
                relations: response
                    .relations
                    .map(|section| InspectSectionDto::project(section, InspectRelationDto::from)),
                links: InspectSectionDto::project(response.links, MemoryEdgeDto::from),
                questions: response
                    .questions
                    .map(|section| InspectSectionDto::project(section, std::convert::identity)),
                keywords: response
                    .keywords
                    .map(|section| InspectSectionDto::project(section, std::convert::identity)),
                indexing: response
                    .indexing
                    .map(|section| InspectSectionDto::project(section, InspectIndexDto::from)),
                exchange: response.exchange.map(|section| {
                    InspectSectionDto::project(section, |member| {
                        ExchangeMemberDto::new(member, true)
                    })
                }),
            },
            pending: response.pending,
            vector: include_vector.then_some(response.artifact.vector),
            source_context: response.source_context.map(Into::into),
            assertion_inspect: response.assertion_inspect.map(Into::into),
        }
    }
}

/// The assertion that promoted a recalled memory or exchange member.
#[derive(Debug, Serialize)]
pub struct PromotedAssertionDto {
    pub id: AssertionIdDto,
    pub time: Option<PromotedTimeDto>,
}

impl PromotedAssertionDto {
    #[must_use]
    pub fn new(assertion: PromotedAssertion, include_text: bool) -> Self {
        Self {
            id: assertion.assertion_id.into(),
            time: assertion
                .time
                .map(|time| PromotedTimeDto::new(time, include_text)),
        }
    }
}

#[derive(Debug, Serialize)]
pub struct PromotedTimeDto {
    #[serde(with = "AssertionTimeBoundDto")]
    start: AssertionTimeBound,
    #[serde(with = "AssertionTimeBoundDto")]
    end: AssertionTimeBound,
    #[serde(with = "TimePrecisionDto")]
    precision: TimePrecision,
    approximate: bool,
    span: Option<Span>,
    anchor: Option<AssertionTimeAnchorDto>,
    #[serde(skip_serializing_if = "Option::is_none")]
    text: Option<String>,
}

impl PromotedTimeDto {
    fn new(time: PromotedTime, include_text: bool) -> Self {
        Self {
            start: time.start,
            end: time.end,
            precision: time.precision,
            approximate: time.approximate,
            span: time.span,
            anchor: time.anchor.map(Into::into),
            text: time.text.filter(|_| include_text),
        }
    }
}

#[derive(Serialize)]
#[serde(remote = "AssertionTimeBound", rename_all = "snake_case")]
enum AssertionTimeBoundDto {
    Known(#[serde(with = "TimePointDto")] TimePoint),
    Uncertain(#[serde(with = "TimePointDto")] TimePoint),
    Open,
    Unknown,
    Unresolved,
}

/// The current assertion and receipt pages of a memory's published derivation.
#[derive(Debug, Serialize)]
pub struct AssertionInspectDto {
    pub assertions: InspectPageDto<AssertionInspectRowDto>,
    pub receipt: Option<InspectReceiptDto>,
}

impl From<AssertionInspectView> for AssertionInspectDto {
    fn from(view: AssertionInspectView) -> Self {
        Self {
            assertions: InspectPageDto::from_page(view.assertions, |row| (&row).into()),
            receipt: view.receipt.map(Into::into),
        }
    }
}

#[derive(Debug, Serialize)]
pub struct AssertionInspectRowDto {
    pub assertion_id: AssertionIdDto,
    pub schema_generation_id: String,
    pub text: Box<str>,
    pub span: Span,
    pub kind: AssertionKind,
    pub predicate: Option<AssertionPredicateView>,
    pub roles: Vec<AssertionFillerDto>,
    pub circumstances: Vec<AssertionFillerDto>,
    pub polarity: Polarity,
    pub modality: Modality,
    pub recurrence: Recurrence,
    /// The property of the subject whose value the object states, with
    /// `values` `one` (a later value replaces an earlier one) or `many`
    /// (values accumulate); `null` when the assertion states none.
    pub property: Option<AssertionProperty>,
    pub attribution: Vec<AttributionDto>,
    pub links: Vec<AssertionLinkDto>,
    pub nested: bool,
    pub fallback: AssertionFallbackDto,
    pub time: Option<AssertionTimeDto>,
}

impl From<&AssertionInspectRow> for AssertionInspectRowDto {
    fn from(row: &AssertionInspectRow) -> Self {
        Self {
            assertion_id: row.assertion_id.into(),
            schema_generation_id: hex_encode(&row.schema_generation_id),
            text: row.text.clone(),
            span: row.span,
            kind: row.kind,
            predicate: row.predicate.clone(),
            roles: row.roles().iter().cloned().map(Into::into).collect(),
            circumstances: row
                .circumstances()
                .iter()
                .cloned()
                .map(Into::into)
                .collect(),
            polarity: row.polarity,
            modality: row.modality,
            recurrence: row.recurrence,
            property: row.property.clone(),
            attribution: row.attribution().iter().cloned().map(Into::into).collect(),
            links: row.links().iter().copied().map(Into::into).collect(),
            nested: row.nested,
            fallback: row.fallback.clone().into(),
            time: row.time().cloned().map(Into::into),
        }
    }
}

#[derive(Debug, Serialize)]
pub struct AssertionFillerDto {
    slot: StructuralSlot,
    value: AssertionValueDto,
    citation: Citation,
    #[serde(skip_serializing_if = "Option::is_none")]
    schema_role: Option<Box<str>>,
    /// The composer's label for the filler's words and how their referent
    /// was decided; `null` when the composer labels no words for it.
    reference: Option<RoleReferenceView>,
    #[serde(skip_serializing_if = "Option::is_none")]
    label: Option<Box<str>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    question: Option<QuestionView>,
    #[serde(skip_serializing_if = "Option::is_none")]
    purpose: Option<bool>,
}

impl From<AssertionFillerView> for AssertionFillerDto {
    fn from(filler: AssertionFillerView) -> Self {
        Self {
            slot: filler.slot,
            value: filler.value.into(),
            citation: filler.citation,
            schema_role: filler.schema_role,
            reference: filler.reference,
            label: filler.label,
            question: filler.question,
            purpose: filler.purpose,
        }
    }
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "snake_case")]
enum AssertionValueDto {
    Entity { id: String, text: Option<Box<str>> },
    Literal(Box<str>),
    Quantity(Box<QuantityDto>),
    Time(Box<AssertionTimeDto>),
    Assertion(AssertionIdDto),
}

impl From<AssertionValueView> for AssertionValueDto {
    fn from(value: AssertionValueView) -> Self {
        match value {
            AssertionValueView::Entity { id, text } => Self::Entity {
                id: uuid_string(&id),
                text,
            },
            AssertionValueView::Literal(text) => Self::Literal(text),
            AssertionValueView::Quantity(quantity) => Self::Quantity(Box::new((*quantity).into())),
            AssertionValueView::Time(time) => Self::Time(Box::new((*time).into())),
            AssertionValueView::Assertion(id) => Self::Assertion(id.into()),
        }
    }
}

#[derive(Debug, Serialize)]
struct QuantityDto {
    value: QuantityValue,
    unit: QuantityUnit,
    property: Box<str>,
    of: Option<QuantityOfDto>,
    bound: QuantityBoundView,
    subset_of: Option<QuantityReferenceDto>,
    inferred: bool,
    derived: bool,
    spans: QuantitySpans,
}

impl From<QuantityView> for QuantityDto {
    fn from(quantity: QuantityView) -> Self {
        Self {
            value: quantity.value,
            unit: quantity.unit,
            property: quantity.property,
            of: quantity.of.map(Into::into),
            bound: quantity.bound,
            subset_of: quantity.subset_of.map(Into::into),
            inferred: quantity.inferred,
            derived: quantity.derived,
            spans: quantity.spans,
        }
    }
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "snake_case")]
enum QuantityOfDto {
    Entity(String),
    Role(Box<str>),
}

impl From<QuantityOfView> for QuantityOfDto {
    fn from(of: QuantityOfView) -> Self {
        match of {
            QuantityOfView::Entity(id) => Self::Entity(uuid_string(&id)),
            QuantityOfView::Role(role) => Self::Role(role),
        }
    }
}

#[derive(Debug, Serialize)]
struct QuantityReferenceDto {
    assertion: AssertionIdDto,
    ordinal: u16,
}

impl From<QuantityRefView> for QuantityReferenceDto {
    fn from(reference: QuantityRefView) -> Self {
        Self {
            assertion: reference.assertion.into(),
            ordinal: reference.ordinal,
        }
    }
}

#[derive(Debug, Serialize)]
pub struct AssertionTimeDto {
    text: Option<Box<str>>,
    span: Option<Span>,
    value: Option<Box<str>>,
    #[serde(with = "TimePrecisionDto")]
    precision: TimePrecision,
    zone: Zone,
    approximate: bool,
    anchor: Option<AssertionTimeAnchorDto>,
    #[serde(skip_serializing_if = "Option::is_none")]
    explanation: Option<AssertionTimeExplanationDto>,
    /// How the time repeats, as a canonical RFC 5545 recurrence rule
    /// (`FREQ=MONTHLY;BYDAY=1MO`). A repeating time names no single calendar
    /// date: its `value` is `null`, a time of day, a month or year, or the
    /// period the rule holds over. Absent for a time that does not repeat.
    #[serde(skip_serializing_if = "Option::is_none")]
    rule: Option<Box<str>>,
}

impl From<AssertionTimeView> for AssertionTimeDto {
    fn from(time: AssertionTimeView) -> Self {
        Self {
            text: time.text,
            span: time.span,
            value: time.value,
            precision: time.precision,
            zone: time.zone,
            approximate: time.approximate,
            anchor: time.anchor.map(Into::into),
            explanation: time
                .explanation
                .map(|explanation| AssertionTimeExplanationDto {
                    precision: explanation.precision,
                    anchor: explanation.anchor,
                    reference: explanation.reference,
                }),
            rule: time.rule,
        }
    }
}

#[derive(Debug, Serialize)]
struct AssertionTimeExplanationDto {
    precision: Box<str>,
    anchor: Option<Box<str>>,
    /// The clock relative expressions resolved against: `said_at` (the
    /// source's said-at) or `ingested_at` (Brain's ingestion time, when the
    /// source states none); `null` when the cited segments state different
    /// said-at times.
    reference: Option<ReferenceBasis>,
}

#[derive(Debug, Serialize)]
struct AssertionTimeAnchorDto {
    target: AssertionIdDto,
    relation: AnchorRelation,
    offset: Option<AnchorOffsetView>,
}

impl From<AssertionTimeAnchorView> for AssertionTimeAnchorDto {
    fn from(anchor: AssertionTimeAnchorView) -> Self {
        Self {
            target: anchor.target.into(),
            relation: anchor.relation,
            offset: anchor.offset,
        }
    }
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AssertionFallbackDto {
    Declared,
    Open,
    Unstructured { created_at: Option<CreatedAtDto> },
}

impl From<AssertionFallbackView> for AssertionFallbackDto {
    fn from(fallback: AssertionFallbackView) -> Self {
        match fallback {
            AssertionFallbackView::Declared => Self::Declared,
            AssertionFallbackView::Open => Self::Open,
            AssertionFallbackView::Unstructured { created_at } => Self::Unstructured {
                created_at: created_at.map(Into::into),
            },
        }
    }
}

#[derive(Debug, Serialize)]
pub struct AttributionDto {
    agent: AttributionAgentDto,
    basis: AttributionBasis,
    span: Option<Span>,
}

impl From<AttributionView> for AttributionDto {
    fn from(attribution: AttributionView) -> Self {
        Self {
            agent: attribution.agent.into(),
            basis: attribution.basis,
            span: attribution.span,
        }
    }
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "snake_case")]
enum AttributionAgentDto {
    Creator,
    Audience,
    Source,
    SegmentCreator,
    Entity(String),
    Literal(Box<str>),
}

impl From<AttributionAgent> for AttributionAgentDto {
    fn from(agent: AttributionAgent) -> Self {
        match agent {
            AttributionAgent::Creator => Self::Creator,
            AttributionAgent::Audience => Self::Audience,
            AttributionAgent::Source => Self::Source,
            AttributionAgent::SegmentCreator => Self::SegmentCreator,
            AttributionAgent::Entity(id) => Self::Entity(uuid_string(&id)),
            AttributionAgent::Literal(text) => Self::Literal(text),
        }
    }
}

#[derive(Debug, Serialize)]
pub struct AssertionLinkDto {
    kind: LinkKind,
    target: AssertionIdDto,
}

impl From<AssertionLinkView> for AssertionLinkDto {
    fn from(link: AssertionLinkView) -> Self {
        Self {
            kind: link.kind,
            target: link.target.into(),
        }
    }
}

/// The per-stage output bag. Every field is optional; a stage that produced
/// nothing leaves its field empty/null.
#[derive(Debug, Serialize)]
pub struct StageArtifactDto {
    /// The embedding vector the `embed` stage produced.
    pub vector: Vec<f32>,
    /// The metadata row the `persist` stage committed.
    pub record: Option<StageRecordDto>,
    /// Analyzed keyword terms per text-index field.
    pub keyword_fields: Vec<StageKeywordFieldDto>,
    /// The knowledge graph the extractor produced.
    pub graph: Option<StageGraphDto>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub receipt: Option<DerivationReceiptDto>,
}

impl From<EncodeStageArtifact> for StageArtifactDto {
    fn from(a: EncodeStageArtifact) -> Self {
        Self {
            vector: a.vector,
            record: a.record.map(StageRecordDto::from),
            keyword_fields: a
                .keyword_fields
                .into_iter()
                .map(StageKeywordFieldDto::from)
                .collect(),
            graph: a.graph.map(StageGraphDto::from),
            receipt: a.receipt.map(Into::into),
        }
    }
}

/// The stored metadata row a `persist` stage wrote.
#[derive(Debug, Serialize)]
pub struct StageRecordDto {
    pub memory_id: String,
    pub kind: MemoryKindDto,
    pub salience: f32,
    pub ingested_at: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub created_at: Option<CreatedAtDto>,
    pub vector_dim: u32,
    pub text_len: u32,
    /// WAL position as a decimal string.
    pub lsn: String,
}

impl From<EncodeStageRecord> for StageRecordDto {
    fn from(r: EncodeStageRecord) -> Self {
        Self {
            memory_id: r.memory_id.to_string(),
            kind: MemoryKindDto::from_byte(r.kind),
            salience: r.salience,
            ingested_at: r.ingested_at.to_string(),
            created_at: r.created_at.map(Into::into),
            vector_dim: r.vector_dim,
            text_len: r.text_len,
            lsn: r.lsn.to_string(),
        }
    }
}

/// One text-index field and the analyzed terms it will match on.
#[derive(Debug, Serialize)]
pub struct StageKeywordFieldDto {
    pub field: String,
    pub terms: Vec<String>,
}

impl From<EncodeStageKeywordField> for StageKeywordFieldDto {
    fn from(k: EncodeStageKeywordField) -> Self {
        Self {
            field: k.field,
            terms: k.terms,
        }
    }
}

/// The knowledge graph an ENCODE produced — nodes + directed edges.
#[derive(Debug, Serialize)]
pub struct StageGraphDto {
    pub nodes: Vec<StageGraphNodeDto>,
    pub edges: Vec<StageGraphEdgeDto>,
}

impl From<EncodeStageGraph> for StageGraphDto {
    fn from(g: EncodeStageGraph) -> Self {
        Self {
            nodes: g.nodes.into_iter().map(StageGraphNodeDto::from).collect(),
            edges: g.edges.into_iter().map(StageGraphEdgeDto::from).collect(),
        }
    }
}

#[derive(Debug, Serialize)]
pub struct StageGraphNodeDto {
    /// The node id, a UUID.
    pub id: String,
    /// The node's display name, or `null` when every subject who named it
    /// has been erased. The node is still addressable by `id` and still
    /// carries its edges.
    pub name: Option<String>,
    pub kind: String,
    pub type_qname: String,
}

impl From<EncodeGraphNode> for StageGraphNodeDto {
    fn from(n: EncodeGraphNode) -> Self {
        Self {
            id: uuid_string(&n.id),
            name: n.name,
            kind: n.kind,
            type_qname: n.type_qname,
        }
    }
}

#[derive(Debug, Serialize)]
pub struct StageGraphEdgeDto {
    /// The source node id, a UUID.
    pub source: String,
    /// The target node id, a UUID.
    pub target: String,
    pub predicate: String,
    pub kind: String,
    pub confidence: f32,
    /// When the EVENT this edge records happened, in unix nanos —
    /// denormalised from the backing statement. Omitted for an undated
    /// statement and for every non-statement edge kind.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub event_at_unix_nanos: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub polarity: Option<Polarity>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub modality: Option<Modality>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub recurrence: Option<Recurrence>,
}

impl From<EncodeGraphEdge> for StageGraphEdgeDto {
    fn from(e: EncodeGraphEdge) -> Self {
        let (modality, recurrence) = e.modality.map(TraceModality::qualification).unzip();
        Self {
            source: uuid_string(&e.source),
            target: uuid_string(&e.target),
            predicate: e.predicate,
            kind: e.kind,
            confidence: e.confidence,
            event_at_unix_nanos: e.event_at_unix_nanos,
            polarity: e.polarity.map(Polarity::from),
            modality,
            recurrence,
        }
    }
}

// ---- traces ---------------------------------------------------------------

/// A traced step's outcome.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TraceStatusDto {
    Ok,
    Skipped,
    Failed,
    Timeout,
}

impl From<EncodeTraceStageStatus> for TraceStatusDto {
    fn from(status: EncodeTraceStageStatus) -> Self {
        match status {
            EncodeTraceStageStatus::Ok => Self::Ok,
            EncodeTraceStageStatus::Skipped => Self::Skipped,
            EncodeTraceStageStatus::Failed => Self::Failed,
            EncodeTraceStageStatus::Timeout => Self::Timeout,
        }
    }
}

/// `trace` on `POST /v1/memories` with `wait: "derived"`: what each write
/// stage did and what it produced.
#[derive(Debug, Serialize)]
pub struct EncodeTraceDto {
    pub stages: Vec<EncodeTraceStageDto>,
    pub artifacts: EncodeTraceArtifactsDto,
    pub total_latency_us: u64,
}

impl From<EncodeTrace> for EncodeTraceDto {
    fn from(t: EncodeTrace) -> Self {
        Self {
            stages: t
                .stages
                .into_iter()
                .map(EncodeTraceStageDto::from)
                .collect(),
            artifacts: t.artifacts.into(),
            total_latency_us: t.total_latency_us,
        }
    }
}

/// One write stage.
#[derive(Debug, Serialize)]
pub struct EncodeTraceStageDto {
    pub name: String,
    pub status: TraceStatusDto,
    pub latency_us: u64,
    pub detail: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub artifact: Option<StageArtifactDto>,
}

impl From<EncodeTraceStage> for EncodeTraceStageDto {
    fn from(s: EncodeTraceStage) -> Self {
        Self {
            name: s.name,
            status: s.status.into(),
            latency_us: s.latency_us,
            detail: s.detail,
            artifact: s.artifact.map(StageArtifactDto::from),
        }
    }
}

/// What the write produced, grouped by kind.
#[derive(Debug, Serialize)]
pub struct EncodeTraceArtifactsDto {
    pub entities: Vec<EncodeTraceEntityDto>,
    pub statements: Vec<EncodeTraceStatementDto>,
    pub relations: Vec<EncodeTraceRelationDto>,
    pub indexes: Vec<EncodeTraceIndexDto>,
    pub dedup: EncodeTraceDedupDto,
}

impl From<EncodeTraceArtifacts> for EncodeTraceArtifactsDto {
    fn from(a: EncodeTraceArtifacts) -> Self {
        Self {
            entities: a
                .entities
                .into_iter()
                .map(|e| EncodeTraceEntityDto {
                    id: uuid_string(&e.id),
                    name: e.name,
                    type_qname: e.type_qname,
                })
                .collect(),
            statements: a
                .statements
                .into_iter()
                .map(|s| EncodeTraceStatementDto {
                    id: uuid_string(&s.id),
                    subject_name: s.subject_name,
                    predicate: s.predicate,
                    object_name: s.object_name,
                    confidence: s.confidence,
                    event_at_unix_nanos: s.event_at_unix_nanos,
                })
                .collect(),
            relations: a
                .relations
                .into_iter()
                .map(|r| {
                    let (modality, recurrence) = r.modality.qualification();
                    EncodeTraceRelationDto {
                        source_name: r.source_name,
                        predicate: r.predicate,
                        target_name: r.target_name,
                        polarity: r.polarity.into(),
                        modality,
                        recurrence,
                    }
                })
                .collect(),
            indexes: a
                .indexes
                .into_iter()
                .map(|i| EncodeTraceIndexDto {
                    name: i.name,
                    status: i.status.into(),
                })
                .collect(),
            dedup: EncodeTraceDedupDto {
                was_deduplicated: a.dedup.was_deduplicated,
                matched_memory_id: a.dedup.matched_memory_id.map(|id| id.to_string()),
            },
        }
    }
}

/// An entity the write resolved or created. `id` is a UUID.
#[derive(Debug, Serialize)]
pub struct EncodeTraceEntityDto {
    pub id: String,
    pub name: Option<String>,
    pub type_qname: String,
}

/// A claim the write extracted. `id` is a UUID.
#[derive(Debug, Serialize)]
pub struct EncodeTraceStatementDto {
    pub id: String,
    pub subject_name: Option<String>,
    pub predicate: String,
    pub object_name: Option<String>,
    pub confidence: f32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub event_at_unix_nanos: Option<u64>,
}

/// A typed relation the write extracted.
#[derive(Debug, Serialize)]
pub struct EncodeTraceRelationDto {
    pub source_name: Option<String>,
    pub predicate: String,
    pub target_name: Option<String>,
    pub polarity: Polarity,
    pub modality: Modality,
    pub recurrence: Recurrence,
}

/// One index the write updated.
#[derive(Debug, Serialize)]
pub struct EncodeTraceIndexDto {
    pub name: String,
    pub status: TraceStatusDto,
}

/// Whether the write matched an existing memory; `matched_memory_id` is the
/// decimal id of the memory it matched.
#[derive(Debug, Serialize)]
pub struct EncodeTraceDedupDto {
    pub was_deduplicated: bool,
    pub matched_memory_id: Option<String>,
}

/// Which id space a traced item's `id` belongs to.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TraceItemKindDto {
    Memory,
    Statement,
    Entity,
    Relation,
}

impl From<RankedItemKindWire> for TraceItemKindDto {
    fn from(kind: RankedItemKindWire) -> Self {
        match kind {
            RankedItemKindWire::Memory => Self::Memory,
            RankedItemKindWire::Statement => Self::Statement,
            RankedItemKindWire::Entity => Self::Entity,
            RankedItemKindWire::Relation => Self::Relation,
        }
    }
}

impl From<RecallCandidateKind> for TraceItemKindDto {
    fn from(kind: RecallCandidateKind) -> Self {
        match kind {
            RecallCandidateKind::Memory => Self::Memory,
            RecallCandidateKind::Statement => Self::Statement,
            RecallCandidateKind::Entity => Self::Entity,
            RecallCandidateKind::Relation => Self::Relation,
        }
    }
}

impl TraceItemKindDto {
    /// An item id in this kind's spelling: a memory id (and an id of a kind
    /// this build does not know) is a decimal string, a statement, entity or
    /// relation id a UUID.
    fn render(self, id: u128) -> String {
        match self {
            Self::Memory => id.to_string(),
            Self::Statement | Self::Entity | Self::Relation => uuid_string(&id.to_be_bytes()),
        }
    }
}

/// One traced item and the id space it belongs to.
#[derive(Debug, Serialize)]
pub struct TraceItemDto {
    pub kind: TraceItemKindDto,
    pub id: String,
}

impl From<RecallTraceDroppedId> for TraceItemDto {
    fn from(item: RecallTraceDroppedId) -> Self {
        let kind = TraceItemKindDto::from(item.kind);
        Self {
            kind,
            id: kind.render(item.id),
        }
    }
}

fn memory_ids(ids: Vec<WireMemoryId>) -> Vec<String> {
    ids.into_iter().map(|id| id.to_string()).collect()
}

fn trace_items(items: Vec<RecallTraceDroppedId>) -> Vec<TraceItemDto> {
    items.into_iter().map(TraceItemDto::from).collect()
}

#[derive(Debug, Serialize)]
pub struct RecallTraceDiagnosticsDto {
    pub lexical_terms: Vec<String>,
    pub scorer_promotions: Vec<RecallTraceScorerPromotionDto>,
    pub scores: Vec<RecallTraceScoreDto>,
    pub graph_seed_ids: Vec<String>,
    pub graph_peer_ids: Vec<String>,
    pub graph_truncations: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    multihop: Option<MultihopRecallTraceDto>,
    #[serde(skip_serializing_if = "Option::is_none")]
    relevance: Option<RecallTraceRelevanceDto>,
    /// Parts of the response's evidence a read fault left out; empty when
    /// it carries every claim and set the recall read.
    pub omitted_evidence: Vec<RecallTraceEvidencePartDto>,
}

/// A part of a recall response's evidence: the claims on its hits, or its
/// sets.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RecallTraceEvidencePartDto {
    Claims,
    Sets,
}

impl From<RecallTraceEvidencePart> for RecallTraceEvidencePartDto {
    fn from(part: RecallTraceEvidencePart) -> Self {
        match part {
            RecallTraceEvidencePart::Claims => Self::Claims,
            RecallTraceEvidencePart::Sets => Self::Sets,
        }
    }
}

#[derive(Debug, Serialize)]
pub struct RecallTraceScorerPromotionDto {
    pub scorer: String,
    pub memory_ids: Vec<String>,
}

#[derive(Debug, Serialize)]
pub struct RecallTraceScoreDto {
    pub memory_id: String,
    pub before_weight: f64,
    pub after_weight: Option<f64>,
    pub rank_before_diversity: Option<u32>,
    pub rank_after_diversity: Option<u32>,
}

impl From<RecallTraceDiagnostics> for RecallTraceDiagnosticsDto {
    fn from(value: RecallTraceDiagnostics) -> Self {
        Self {
            lexical_terms: value.lexical_terms,
            scorer_promotions: value
                .scorer_promotions
                .into_iter()
                .map(|promotion| RecallTraceScorerPromotionDto {
                    scorer: promotion.scorer,
                    memory_ids: memory_ids(promotion.memory_ids),
                })
                .collect(),
            scores: value
                .scores
                .into_iter()
                .map(|score| RecallTraceScoreDto {
                    memory_id: score.memory_id.to_string(),
                    before_weight: score.before_weight,
                    after_weight: score.after_weight,
                    rank_before_diversity: score.rank_before_diversity,
                    rank_after_diversity: score.rank_after_diversity,
                })
                .collect(),
            graph_seed_ids: memory_ids(value.graph_seed_ids),
            graph_peer_ids: memory_ids(value.graph_peer_ids),
            graph_truncations: value.graph_truncations,
            multihop: value.multihop.map(Into::into),
            relevance: value.relevance.map(Into::into),
            omitted_evidence: value.omitted_evidence.into_iter().map(Into::into).collect(),
        }
    }
}

#[derive(Debug, Serialize)]
struct RecallTraceRelevanceDto {
    verdict: RecallRelevanceDto,
    memory_scale: Option<RecallTraceCosineScaleDto>,
    question_scale: Option<RecallTraceCosineScaleDto>,
    statement_scale: Option<RecallTraceCosineScaleDto>,
    hits: Vec<RecallTraceHitEvidenceDto>,
}

impl From<RecallTraceRelevance> for RecallTraceRelevanceDto {
    fn from(relevance: RecallTraceRelevance) -> Self {
        Self {
            verdict: relevance.verdict.into(),
            memory_scale: relevance.memory_scale.map(Into::into),
            question_scale: relevance.question_scale.map(Into::into),
            statement_scale: relevance.statement_scale.map(Into::into),
            hits: relevance.hits.into_iter().map(Into::into).collect(),
        }
    }
}

#[derive(Debug, Serialize)]
struct RecallTraceCosineScaleDto {
    answering: u32,
    other: u32,
    floor: Option<f32>,
}

impl From<RecallTraceCosineScale> for RecallTraceCosineScaleDto {
    fn from(scale: RecallTraceCosineScale) -> Self {
        Self {
            answering: scale.answering,
            other: scale.other,
            floor: scale.floor,
        }
    }
}

#[derive(Debug, Serialize)]
struct RecallTraceHitEvidenceDto {
    memory_id: String,
    cosine: Option<f32>,
    memory: Option<f32>,
    question_cosine: Option<f32>,
    question: Option<f32>,
    statement_cosine: Option<f32>,
    statement: Option<f32>,
    terms: Option<f32>,
    structured: bool,
    confidence: f32,
}

impl From<RecallTraceHitEvidence> for RecallTraceHitEvidenceDto {
    fn from(hit: RecallTraceHitEvidence) -> Self {
        Self {
            memory_id: hit.memory_id.to_string(),
            cosine: hit.cosine,
            memory: hit.memory,
            question_cosine: hit.question_cosine,
            question: hit.question,
            statement_cosine: hit.statement_cosine,
            statement: hit.statement,
            terms: hit.terms,
            structured: hit.structured,
            confidence: hit.confidence,
        }
    }
}

#[derive(Debug, Serialize)]
struct MultihopRecallTraceDto {
    identity: RecallTraceIdentityDto,
    #[serde(skip_serializing_if = "Option::is_none")]
    slots: Option<RecallTraceSectionDto<RecallTraceSlotDto>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    clauses: Option<RecallTraceSectionDto<RecallTraceClause>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    lanes: Option<RecallTraceSectionDto<RecallTraceLaneBudget>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    dispositions: Option<RecallTraceSectionDto<RecallTraceDispositionDto>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    ranks: Option<RecallTraceSectionDto<RecallTraceRanksDto>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    coverage: Option<RecallTraceSectionDto<RecallTraceCoverageRowDto>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    hydration: Option<RecallTraceSectionDto<RecallTraceHydrationDto>>,
}

impl From<MultihopRecallTrace> for MultihopRecallTraceDto {
    fn from(trace: MultihopRecallTrace) -> Self {
        Self {
            identity: trace.identity.into(),
            slots: trace.slots.map(RecallTraceSectionDto::from),
            clauses: trace.clauses.map(RecallTraceSectionDto::from),
            lanes: trace.lanes.map(RecallTraceSectionDto::from),
            dispositions: trace.dispositions.map(RecallTraceSectionDto::from),
            ranks: trace.ranks.map(RecallTraceSectionDto::from),
            coverage: trace.coverage.map(RecallTraceSectionDto::from),
            hydration: trace.hydration.map(RecallTraceSectionDto::from),
        }
    }
}

#[derive(Debug, Serialize)]
struct RecallTraceSectionDto<T> {
    observed: u64,
    rows: Vec<T>,
    truncated: bool,
}

impl<W, T: From<W>> From<TraceSection<W>> for RecallTraceSectionDto<T> {
    fn from(section: TraceSection<W>) -> Self {
        Self {
            observed: section.observed,
            rows: section.rows.into_iter().map(Into::into).collect(),
            truncated: section.truncated,
        }
    }
}

#[derive(Debug, Serialize)]
struct RecallTraceIdentityDto {
    build_id: String,
    query_id: String,
    namespace_id: String,
    space_id: String,
    generation_id: String,
    records_frontier: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    overlay: Option<RecallTraceOverlayDto>,
}

impl From<RecallTraceIdentity> for RecallTraceIdentityDto {
    fn from(identity: RecallTraceIdentity) -> Self {
        Self {
            build_id: identity.build_id,
            query_id: identity.query_id.to_string(),
            namespace_id: uuid_string(&identity.namespace_id),
            space_id: uuid_string(&identity.space_id),
            generation_id: uuid_string(&identity.generation_id),
            records_frontier: identity.records_frontier,
            overlay: identity.overlay.map(Into::into),
        }
    }
}

#[derive(Debug, Serialize)]
struct RecallTraceOverlayDto {
    transaction_id: String,
    frontier: u64,
}

impl From<RecallTraceOverlay> for RecallTraceOverlayDto {
    fn from(overlay: RecallTraceOverlay) -> Self {
        Self {
            transaction_id: uuid_string(&overlay.transaction_id),
            frontier: overlay.frontier,
        }
    }
}

#[derive(Debug, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum RecallTraceSlotDto {
    Subject {
        operand: u32,
        #[serde(skip_serializing_if = "Option::is_none")]
        direction: Option<EdgeDirectionWire>,
        resolution: RecallTraceSlotResolutionDto<String>,
    },
    Relation {
        resolution: RecallTraceSlotResolutionDto<u32>,
    },
    AnswerType {
        resolution: RecallTraceSlotResolutionDto<u32>,
    },
    Time {
        resolution: RecallTraceSlotResolutionDto<TraceTimeBounds>,
    },
    Shape {
        resolution: RecallTraceSlotResolutionDto<WantWire>,
    },
}

impl From<RecallTraceSlot> for RecallTraceSlotDto {
    fn from(slot: RecallTraceSlot) -> Self {
        match slot {
            RecallTraceSlot::Subject {
                operand,
                direction,
                resolution,
            } => Self::Subject {
                operand,
                direction,
                resolution: RecallTraceSlotResolutionDto::project(resolution, |entity| {
                    uuid_string(&entity.0)
                }),
            },
            RecallTraceSlot::Relation { resolution } => Self::Relation {
                resolution: RecallTraceSlotResolutionDto::project(
                    resolution,
                    std::convert::identity,
                ),
            },
            RecallTraceSlot::AnswerType { resolution } => Self::AnswerType {
                resolution: RecallTraceSlotResolutionDto::project(
                    resolution,
                    std::convert::identity,
                ),
            },
            RecallTraceSlot::Time { resolution } => Self::Time {
                resolution: RecallTraceSlotResolutionDto::project(
                    resolution,
                    std::convert::identity,
                ),
            },
            RecallTraceSlot::Shape { resolution } => Self::Shape {
                resolution: RecallTraceSlotResolutionDto::project(
                    resolution,
                    std::convert::identity,
                ),
            },
        }
    }
}

#[derive(Debug, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
enum RecallTraceSlotResolutionDto<T> {
    Unknown,
    Ambiguous { matches: u64 },
    Resolved { value: T },
}

impl<T> RecallTraceSlotResolutionDto<T> {
    fn project<W>(resolution: RecallTraceSlotResolution<W>, project: impl FnOnce(W) -> T) -> Self {
        match resolution {
            RecallTraceSlotResolution::Unknown => Self::Unknown,
            RecallTraceSlotResolution::Ambiguous { matches } => Self::Ambiguous { matches },
            RecallTraceSlotResolution::Resolved { value } => Self::Resolved {
                value: project(value),
            },
        }
    }
}

#[derive(Debug, Serialize)]
struct RecallTraceDispositionDto {
    lane: RecallTraceLane,
    admission: RecallTraceAdmission,
    count: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    source_memory_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    document_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    document_kind: Option<TraceDocumentKind>,
    #[serde(skip_serializing_if = "Option::is_none")]
    evidence: Option<TraceEvidenceIdDto>,
}

impl From<RecallTraceDisposition> for RecallTraceDispositionDto {
    fn from(row: RecallTraceDisposition) -> Self {
        Self {
            lane: row.lane,
            admission: row.admission,
            count: row.count,
            source_memory_id: row.source_memory_id.map(|id| id.to_string()),
            document_id: row.document_id.map(|id| uuid_string(&id)),
            document_kind: row.document_kind,
            evidence: row.evidence.map(Into::into),
        }
    }
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "snake_case")]
enum TraceEvidenceIdDto {
    Memory(String),
    Fact(String),
    Event(String),
    Episode(String),
}

impl From<TraceEvidenceId> for TraceEvidenceIdDto {
    fn from(evidence: TraceEvidenceId) -> Self {
        match evidence {
            TraceEvidenceId::Memory(id) => Self::Memory(id.to_string()),
            TraceEvidenceId::Fact(id) => Self::Fact(uuid_string(&id)),
            TraceEvidenceId::Event(id) => Self::Event(uuid_string(&id)),
            TraceEvidenceId::Episode(id) => Self::Episode(uuid_string(&id)),
        }
    }
}

#[derive(Debug, Serialize)]
struct RecallTraceRanksDto {
    memory_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    backend: Option<TraceReadBackend>,
    #[serde(skip_serializing_if = "Option::is_none")]
    lane: Option<RecallTraceLane>,
    #[serde(skip_serializing_if = "Option::is_none")]
    raw_rank: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    fused_rank: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    weighted_rank: Option<u32>,
}

impl From<RecallTraceRanks> for RecallTraceRanksDto {
    fn from(row: RecallTraceRanks) -> Self {
        Self {
            memory_id: row.memory_id.to_string(),
            backend: row.backend,
            lane: row.lane,
            raw_rank: row.raw_rank,
            fused_rank: row.fused_rank,
            weighted_rank: row.weighted_rank,
        }
    }
}

#[derive(Debug, Serialize)]
struct RecallTraceCoverageRowDto {
    memory_id: String,
    window_anchor_id: String,
    decision: RecallTraceCoverageDecision,
    #[serde(skip_serializing_if = "Option::is_none")]
    new_evidence: Option<RecallTraceSectionDto<TraceEvidenceIdDto>>,
}

impl From<RecallTraceCoverageRow> for RecallTraceCoverageRowDto {
    fn from(row: RecallTraceCoverageRow) -> Self {
        Self {
            memory_id: row.memory_id.to_string(),
            window_anchor_id: row.window_anchor_id.to_string(),
            decision: row.decision,
            new_evidence: row.new_evidence.map(RecallTraceSectionDto::from),
        }
    }
}

#[derive(Debug, Serialize)]
struct RecallTraceHydrationDto {
    window_anchor_id: String,
    outcome: RecallTraceHydrationOutcome,
    tokens_used: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    witnesses: Option<RecallTraceSectionDto<TraceCitationDto>>,
}

impl From<RecallTraceHydration> for RecallTraceHydrationDto {
    fn from(row: RecallTraceHydration) -> Self {
        Self {
            window_anchor_id: row.window_anchor_id.to_string(),
            outcome: row.outcome,
            tokens_used: row.tokens_used,
            witnesses: row.witnesses.map(RecallTraceSectionDto::from),
        }
    }
}

#[derive(Debug, Serialize)]
struct TraceCitationDto {
    memory_id: String,
    span: TraceSpanDto,
}

impl From<TraceCitation> for TraceCitationDto {
    fn from(citation: TraceCitation) -> Self {
        Self {
            memory_id: citation.memory_id.to_string(),
            span: citation.span.into(),
        }
    }
}

#[derive(Debug, Serialize)]
struct TraceSpanDto {
    start: u32,
    end: u32,
}

impl From<TraceSpan> for TraceSpanDto {
    fn from(span: TraceSpan) -> Self {
        Self {
            start: span.start(),
            end: span.end(),
        }
    }
}

/// `trace` on `POST /v1/recall` with `include_trace`: Brain's read pipeline,
/// lane by lane. Memory ids are decimal strings; other item ids are UUIDs
/// tagged with their `kind`.
#[derive(Debug, Serialize)]
pub struct RecallTraceDto {
    pub matched_questions: Vec<RecallTraceMatchedQuestionDto>,
    pub occurrence: RecallTraceOccurrenceDto,
    pub diagnostics: RecallTraceDiagnosticsDto,
    pub retrievers: Vec<RecallTraceRetrieverDto>,
    pub space_reads: Vec<RecallTraceSpaceReadDto>,
    pub filter_chain: RecallTraceFilterChainDto,
    pub rerank: Option<RecallTraceRerankDto>,
    pub total_latency_ms: f64,
    pub fusion: Option<RecallTraceFusionDto>,
    pub assembly: RecallTraceAssemblyDto,
    pub resolution: RecallTraceResolutionDto,
    pub embed: RecallTraceEmbedDto,
    /// The graph walk of a recall that planned a chain of relations; absent
    /// otherwise.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub walk: Option<RecallTraceWalk>,
}

#[derive(Debug, Serialize)]
pub struct RecallTraceMatchedQuestionDto {
    pub memory_id: String,
    pub question: MatchedQuestion,
}

#[derive(Debug, Serialize)]
pub struct RecallTraceOccurrenceDto {
    pub seeds: usize,
    /// Reached memories no direct lane found, admitted below every lane
    /// candidate.
    pub admissions: usize,
    /// Distinct memories the walk and the hop reached, lane-found ones
    /// included.
    pub reached: usize,
    pub visited: usize,
    pub cap: Option<RecallTraceOccurrenceCapDto>,
    pub hop: RecallTraceHopDto,
}

/// The second hop: seed memory, bridge entity, target memory.
#[derive(Debug, Serialize)]
pub struct RecallTraceHopDto {
    /// Index reads spent; never more than the hop's fixed bound.
    pub reads: usize,
    /// Bridges skipped because more memories mention them than one bridge
    /// may reach.
    pub hubs_skipped: usize,
    /// Steps refused because the target's text does not witness a spelling
    /// consistent with the seed's.
    pub steps_rejected_by_witness: usize,
    /// One path per reached memory, strongest first.
    pub paths: Vec<RecallTraceHopPathDto>,
}

/// How one memory was reached: `seed -[r1]-> entity -[r2]-> target`.
/// Memory ids are decimal strings; statement and entity ids are UUIDs.
#[derive(Debug, Serialize)]
pub struct RecallTraceHopPathDto {
    pub seed: String,
    /// The seed's statement binding the entity; `null` when the seed binds
    /// it by mention only.
    pub r1: Option<String>,
    pub entity: String,
    /// The target's statement binding the entity; `null` when the target is
    /// reached through a mention or a witnessed spelling.
    pub r2: Option<String>,
    pub target: String,
    /// The seed's fused score times the cue's similarity to the target's
    /// evidence.
    pub path_score: f64,
    /// Edges from the seed: always 2.
    pub depth: u8,
    /// `false` when a direct lane had already found the target.
    pub admitted: bool,
}

impl From<brain_db_sdk::wire::types::RecallTraceOccurrence> for RecallTraceOccurrenceDto {
    fn from(o: brain_db_sdk::wire::types::RecallTraceOccurrence) -> Self {
        Self {
            seeds: o.seeds,
            admissions: o.admissions,
            reached: o.reached,
            visited: o.visited,
            cap: o.cap.map(Into::into),
            hop: RecallTraceHopDto {
                reads: o.hop.reads,
                hubs_skipped: o.hop.hubs_skipped,
                steps_rejected_by_witness: o.hop.steps_rejected_by_witness,
                paths: o
                    .hop
                    .paths
                    .into_iter()
                    .map(|p| RecallTraceHopPathDto {
                        seed: p.seed.to_string(),
                        r1: p.r1.as_ref().map(uuid_string),
                        entity: uuid_string(&p.entity),
                        r2: p.r2.as_ref().map(uuid_string),
                        target: p.target.to_string(),
                        path_score: p.path_score,
                        depth: p.depth,
                        admitted: p.admitted,
                    })
                    .collect(),
            },
        }
    }
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RecallTraceOccurrenceCapDto {
    RecordSeeds,
    Peers,
    Visited,
    Candidates,
    Hydration,
    Deadline,
}

impl From<brain_db_sdk::wire::types::RecallTraceOccurrenceCap> for RecallTraceOccurrenceCapDto {
    fn from(cap: brain_db_sdk::wire::types::RecallTraceOccurrenceCap) -> Self {
        use brain_db_sdk::wire::types::RecallTraceOccurrenceCap;

        match cap {
            RecallTraceOccurrenceCap::RecordSeeds => Self::RecordSeeds,
            RecallTraceOccurrenceCap::Peers => Self::Peers,
            RecallTraceOccurrenceCap::Visited => Self::Visited,
            RecallTraceOccurrenceCap::Candidates => Self::Candidates,
            RecallTraceOccurrenceCap::Hydration => Self::Hydration,
            RecallTraceOccurrenceCap::Deadline => Self::Deadline,
        }
    }
}

impl RecallTraceDto {
    /// The trace, each space read named by `spaces`.
    #[must_use]
    pub fn new(t: RecallTrace, spaces: &SpaceNames) -> Self {
        Self {
            matched_questions: Vec::new(),
            occurrence: t.occurrence.into(),
            diagnostics: t.diagnostics.into(),
            retrievers: t
                .retrievers
                .into_iter()
                .map(|r| RecallTraceRetrieverDto {
                    name: r.name.into(),
                    lane: r.lane,
                    status: retriever_status(r.status),
                    status_detail: r.status_detail,
                    latency_ms: r.latency_ms,
                    candidate_count: r.candidate_count,
                    candidates: r
                        .candidates
                        .into_iter()
                        .map(|c| {
                            let kind = TraceItemKindDto::from(c.kind);
                            RecallTraceCandidateDto {
                                kind,
                                id: kind.render(c.item_id),
                                text: c.text,
                                score: c.score,
                            }
                        })
                        .collect(),
                })
                .collect(),
            space_reads: t
                .space_reads
                .into_iter()
                .map(|read| RecallTraceSpaceReadDto {
                    space_id: spaces.name(&read.space),
                    tip: read.tip.map(|tip| RecallTraceSpaceTipDto {
                        frames: tip.frames,
                        rows: tip.rows,
                    }),
                    coverage: coverage(read.coverage),
                    strategy: read_strategy(read.strategy),
                    frames_opened: read.frames_opened,
                    rows_visited: read.rows_visited,
                    rows_scored: read.rows_scored,
                    rows_dropped_dead: read.rows_dropped_dead,
                    hits: read.hits,
                    latency_micros: read.latency_micros,
                    planned: read.planned.map(RecallTraceVectorPlanDto::from),
                    disk_ivf: read.disk_ivf.map(RecallTraceDiskIvfDto::from),
                })
                .collect(),
            filter_chain: t.filter_chain.into(),
            rerank: t.rerank.map(|r| RecallTraceRerankDto {
                applied: r.applied,
                candidates: r.candidates,
                latency_ms: r.latency_ms,
                before_order: memory_ids(r.before_order),
                after_order: memory_ids(r.after_order),
            }),
            total_latency_ms: t.total_latency_ms,
            fusion: t.fusion.map(|f| RecallTraceFusionDto {
                items: f
                    .items
                    .into_iter()
                    .map(|item| RecallTraceFusionItemDto {
                        memory_id: item.memory_id.to_string(),
                        rrf_score: item.rrf_score,
                        lane_scores: item
                            .lane_scores
                            .into_iter()
                            .map(|(lane, score)| LaneScoreDto {
                                retriever: lane.into(),
                                score,
                            })
                            .collect(),
                    })
                    .collect(),
            }),
            assembly: t.assembly.into(),
            resolution: RecallTraceResolutionDto {
                outcome: resolution_outcome(t.resolution.outcome),
                gaps: t
                    .resolution
                    .gaps
                    .into_iter()
                    .map(|g| RecallTraceGapDto {
                        item: g.item.into(),
                        reason: g.reason.map(drop_reason),
                    })
                    .collect(),
            },
            embed: RecallTraceEmbedDto {
                cue_latency_ms: t.embed.cue_latency_ms,
                query_latency_ms: t.embed.query_latency_ms,
                query_reused_cue: t.embed.query_reused_cue,
                query_hedge_fired: t.embed.query_hedge_fired,
                query_hedge_won: t.embed.query_hedge_won,
                semantic_unavailable: t.embed.semantic_unavailable,
            },
            walk: t.walk,
        }
    }
}

impl From<RecallTraceFilterChain> for RecallTraceFilterChainDto {
    fn from(f: RecallTraceFilterChain) -> Self {
        Self {
            before: f.before,
            after_salience: f.after_salience,
            after_type: f.after_type,
            after_temporal: f.after_temporal,
            after_confidence: f.after_confidence,
            after_tombstone: f.after_tombstone,
            after_supersession: f.after_supersession,
            after_as_of: f.after_as_of,
            after_summary: f.after_summary,
            after_limit: f.after_limit,
            dropped_by_salience: trace_items(f.dropped_by_salience),
            dropped_by_type: memory_ids(f.dropped_by_type),
            dropped_by_temporal: memory_ids(f.dropped_by_temporal),
            dropped_by_confidence: memory_ids(f.dropped_by_confidence),
            dropped_by_tombstone: memory_ids(f.dropped_by_tombstone),
            dropped_by_supersession: trace_items(f.dropped_by_supersession),
            dropped_by_as_of: trace_items(f.dropped_by_as_of),
            dropped_by_summary: trace_items(f.dropped_by_summary),
            dropped_by_limit: trace_items(f.dropped_by_limit),
        }
    }
}

impl From<RecallTraceAssembly> for RecallTraceAssemblyDto {
    fn from(a: RecallTraceAssembly) -> Self {
        Self {
            graph_only: memory_ids(a.graph_only),
            statement_sourced: a
                .statement_sourced
                .into_iter()
                .map(|s| RecallTraceStatementSourceDto {
                    memory_id: s.memory_id.to_string(),
                    statement_id: uuid_string(&s.statement_id),
                    fused_rank: s.fused_rank,
                    fused_score: s.fused_score,
                })
                .collect(),
            projector_dropped: a
                .projector_dropped
                .into_iter()
                .map(|d| RecallTraceProjectorDropDto {
                    item: d.item.into(),
                    cause: projector_drop_cause(d.cause),
                })
                .collect(),
            order_into_resolution: memory_ids(a.order_into_resolution),
        }
    }
}

/// One retriever lane's run.
#[derive(Debug, Serialize)]
pub struct RecallTraceRetrieverDto {
    pub name: RetrieverNameDto,
    /// The lane this entry reports: several statement lanes share the
    /// `statement` name, and `hype` is the answered-question lane.
    pub lane: brain_db_sdk::wire::types::RecallTraceLane,
    pub status: RetrieverStatusDto,
    pub status_detail: String,
    pub latency_ms: f64,
    pub candidate_count: u32,
    pub candidates: Vec<RecallTraceCandidateDto>,
}

/// A lane's outcome.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RetrieverStatusDto {
    Success,
    Skipped,
    Timeout,
    Failure,
}

fn retriever_status(status: RecallTraceRetrieverStatus) -> RetrieverStatusDto {
    match status {
        RecallTraceRetrieverStatus::Success => RetrieverStatusDto::Success,
        RecallTraceRetrieverStatus::Skipped => RetrieverStatusDto::Skipped,
        RecallTraceRetrieverStatus::Timeout => RetrieverStatusDto::Timeout,
        RecallTraceRetrieverStatus::Failure => RetrieverStatusDto::Failure,
    }
}

/// One candidate a lane surfaced, in the lane's rank order.
#[derive(Debug, Serialize)]
pub struct RecallTraceCandidateDto {
    pub kind: TraceItemKindDto,
    pub id: String,
    pub text: String,
    pub score: f32,
}

/// One space the recall read. `space_id` names it as the deployment does;
/// `null` for a space whose name the edge cannot learn.
#[derive(Debug, Serialize)]
pub struct RecallTraceSpaceReadDto {
    pub space_id: Option<String>,
    pub tip: Option<RecallTraceSpaceTipDto>,
    pub coverage: CoverageDto,
    pub strategy: ReadStrategyDto,
    pub frames_opened: Option<u64>,
    /// Rows the read took from the space: every row an exact scan visited,
    /// or every candidate an index probe re-read. `null` without a scan
    /// report.
    pub rows_visited: Option<u64>,
    pub rows_scored: Option<u64>,
    pub rows_dropped_dead: Option<u64>,
    pub hits: u64,
    pub latency_micros: u64,
    /// The access path the plan chose for this read before it ran, beside
    /// what `strategy`, `coverage` and the counters report it carried out.
    /// `null` when the read was not planned from the space's statistics.
    pub planned: Option<RecallTraceVectorPlanDto>,
    /// Measured work of an executed disk IVF probe.
    #[serde(skip_serializing_if = "Option::is_none")]
    disk_ivf: Option<RecallTraceDiskIvfDto>,
}

/// Measured list and rerank work for a disk IVF probe.
#[derive(Debug, Serialize)]
pub struct RecallTraceDiskIvfDto {
    planned_lists: u64,
    lists_read: u64,
    chunks_opened: u64,
    chunks_erased: u64,
    codes_scored: u64,
    rows_opened: u64,
    rows_reranked: u64,
    bytes_read: u64,
    cache_hits: u64,
    cache_temperature: IvfCacheTemperatureDto,
    io_wait_us: u64,
    hop_us: u64,
    complete: bool,
}

impl From<RecallTraceDiskIvf> for RecallTraceDiskIvfDto {
    fn from(work: RecallTraceDiskIvf) -> Self {
        Self {
            planned_lists: work.planned_lists,
            lists_read: work.lists_read,
            chunks_opened: work.chunks_opened,
            chunks_erased: work.chunks_erased,
            codes_scored: work.codes_scored,
            rows_opened: work.rows_opened,
            rows_reranked: work.rows_reranked,
            bytes_read: work.bytes_read,
            cache_hits: work.cache_hits,
            cache_temperature: work.cache_temperature.into(),
            io_wait_us: work.io_wait_us,
            hop_us: work.hop_us,
            complete: work.complete,
        }
    }
}

/// The mix of cache lookups the probe observed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum IvfCacheTemperatureDto {
    Unobserved,
    Cold,
    Mixed,
    Warm,
}

impl From<RecallTraceIvfCacheTemperature> for IvfCacheTemperatureDto {
    fn from(temperature: RecallTraceIvfCacheTemperature) -> Self {
        match temperature {
            RecallTraceIvfCacheTemperature::Unobserved => Self::Unobserved,
            RecallTraceIvfCacheTemperature::Cold => Self::Cold,
            RecallTraceIvfCacheTemperature::Mixed => Self::Mixed,
            RecallTraceIvfCacheTemperature::Warm => Self::Warm,
        }
    }
}

/// The memory-vector access path a recall planned for one space.
#[derive(Debug, Serialize)]
pub struct RecallTraceVectorPlanDto {
    pub path: VectorPathDto,
    /// Which rows feed the path and how the read's filter is applied.
    pub regime: VectorRegimeDto,
    /// The probe beam of an `ann` path. Other paths carry `null`.
    pub ef: Option<u32>,
    /// Committed memory rows the plan counted: the counted matches for an
    /// `over_matches` or `match_aware` regime, else the space's rows. A
    /// transaction's own pending writes are scored beside them and not
    /// counted. `null` when the plan had no row count.
    pub rows: Option<u64>,
    /// The planned cost of the path in microseconds: the whole exact scan
    /// for `exact` and `exact_bounded`, one probe with its re-scores for
    /// `ann`. `null` while the shard has not measured that cost.
    pub estimate_micros: Option<u64>,
    /// The part of the request's remaining time the read may spend, in
    /// microseconds; `null` when the read runs to the request deadline.
    pub share_micros: Option<u64>,
    /// The plan asked for the space's approximate index to be built for
    /// later reads.
    pub index_wanted: bool,
}

impl From<RecallTraceVectorPlan> for RecallTraceVectorPlanDto {
    fn from(p: RecallTraceVectorPlan) -> Self {
        Self {
            path: p.path.into(),
            regime: p.regime.into(),
            ef: p.ef,
            rows: p.rows,
            estimate_micros: p.estimate_micros,
            share_micros: p.share_micros,
            index_wanted: p.index_wanted,
        }
    }
}

/// How a planned memory-vector read takes rows from the space.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum VectorPathDto {
    /// Every row scored exactly; the estimate fits the share, or no cost is
    /// measured yet.
    Exact,
    /// The approximate index probed, every candidate re-scored exactly.
    Ann,
    /// The estimate does not fit its share and no index is ready: rows are
    /// scored exactly until the share ends.
    ExactBounded,
    /// The disk IVF index probed at its calibrated depth, with exact reranking.
    Ivf,
}

impl From<RecallTraceVectorPath> for VectorPathDto {
    fn from(p: RecallTraceVectorPath) -> Self {
        match p {
            RecallTraceVectorPath::Exact => Self::Exact,
            RecallTraceVectorPath::Ann => Self::Ann,
            RecallTraceVectorPath::ExactBounded => Self::ExactBounded,
            RecallTraceVectorPath::Ivf => Self::Ivf,
        }
    }
}

/// Which rows feed a planned memory-vector read and how its filter is applied.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum VectorRegimeDto {
    /// The read admits every row of the path.
    Unfiltered,
    /// An exact scan whose filter drops excluded rows.
    ScanFiltered,
    /// Only the counted matches are read and scored exactly.
    OverMatches,
    /// The index probes only lists holding admitted rows and scores admitted
    /// keys.
    MatchAware,
    /// The index probe is deepened by the filter's inverse selectivity and its
    /// re-read is post-filtered.
    Deepened,
}

impl From<RecallTraceVectorRegime> for VectorRegimeDto {
    fn from(r: RecallTraceVectorRegime) -> Self {
        match r {
            RecallTraceVectorRegime::Unfiltered => Self::Unfiltered,
            RecallTraceVectorRegime::ScanFiltered => Self::ScanFiltered,
            RecallTraceVectorRegime::OverMatches => Self::OverMatches,
            RecallTraceVectorRegime::MatchAware => Self::MatchAware,
            RecallTraceVectorRegime::Deepened => Self::Deepened,
        }
    }
}

/// The size of a space's unindexed tail when it was read.
#[derive(Debug, Serialize)]
pub struct RecallTraceSpaceTipDto {
    pub frames: u64,
    pub rows: u64,
}

/// How far the space's index covered its rows.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CoverageDto {
    Empty,
    Covered,
    Behind,
    Diverged,
    Unavailable,
}

fn coverage(c: RecallTraceCoverage) -> CoverageDto {
    match c {
        RecallTraceCoverage::Empty => CoverageDto::Empty,
        RecallTraceCoverage::Covered => CoverageDto::Covered,
        RecallTraceCoverage::Behind => CoverageDto::Behind,
        RecallTraceCoverage::Diverged => CoverageDto::Diverged,
        RecallTraceCoverage::Unavailable => CoverageDto::Unavailable,
    }
}

/// How the space's vectors were scored.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ReadStrategyDto {
    Rescore,
    CodesThenRescore,
    ResidentHnsw,
    SharedHnsw,
    Mixed,
    DiskIvf,
}

fn read_strategy(s: RecallTraceReadStrategy) -> ReadStrategyDto {
    match s {
        RecallTraceReadStrategy::Rescore => ReadStrategyDto::Rescore,
        RecallTraceReadStrategy::CodesThenRescore => ReadStrategyDto::CodesThenRescore,
        RecallTraceReadStrategy::ResidentHnsw => ReadStrategyDto::ResidentHnsw,
        RecallTraceReadStrategy::SharedHnsw => ReadStrategyDto::SharedHnsw,
        RecallTraceReadStrategy::Mixed => ReadStrategyDto::Mixed,
        RecallTraceReadStrategy::DiskIvf => ReadStrategyDto::DiskIvf,
    }
}

/// How the candidate set narrowed, step by step, and what each step dropped.
/// `before` counts every fused candidate; each one is either returned or
/// named in exactly one `dropped_by_*` list (each list holds at most 64 ids,
/// the counts are exact).
#[derive(Debug, Serialize)]
pub struct RecallTraceFilterChainDto {
    pub before: u32,
    /// Candidates whose salience at the read time reaches the recall's floor.
    pub after_salience: u32,
    pub after_type: u32,
    pub after_temporal: u32,
    pub after_confidence: u32,
    pub after_tombstone: u32,
    pub after_supersession: u32,
    pub after_as_of: u32,
    /// Candidates left once every consolidated memory whose sources all rank
    /// ahead of it is withheld.
    pub after_summary: u32,
    pub after_limit: u32,
    pub dropped_by_salience: Vec<TraceItemDto>,
    pub dropped_by_type: Vec<String>,
    pub dropped_by_temporal: Vec<String>,
    pub dropped_by_confidence: Vec<String>,
    pub dropped_by_tombstone: Vec<String>,
    pub dropped_by_supersession: Vec<TraceItemDto>,
    pub dropped_by_as_of: Vec<TraceItemDto>,
    pub dropped_by_summary: Vec<TraceItemDto>,
    pub dropped_by_limit: Vec<TraceItemDto>,
}

/// What the reranker did to the order.
#[derive(Debug, Serialize)]
pub struct RecallTraceRerankDto {
    pub applied: bool,
    pub candidates: u32,
    pub latency_ms: f64,
    pub before_order: Vec<String>,
    pub after_order: Vec<String>,
}

/// Reciprocal-rank fusion, item by item.
#[derive(Debug, Serialize)]
pub struct RecallTraceFusionDto {
    pub items: Vec<RecallTraceFusionItemDto>,
}

/// One fused memory and each lane's contribution.
#[derive(Debug, Serialize)]
pub struct RecallTraceFusionItemDto {
    pub memory_id: String,
    pub rrf_score: f32,
    pub lane_scores: Vec<LaneScoreDto>,
}

/// One lane's score for a fused memory.
#[derive(Debug, Serialize)]
pub struct LaneScoreDto {
    pub retriever: RetrieverNameDto,
    pub score: f32,
}

/// How the fused set became the answer's memories.
#[derive(Debug, Serialize)]
pub struct RecallTraceAssemblyDto {
    pub graph_only: Vec<String>,
    pub statement_sourced: Vec<RecallTraceStatementSourceDto>,
    pub projector_dropped: Vec<RecallTraceProjectorDropDto>,
    pub order_into_resolution: Vec<String>,
}

/// A memory that entered the answer as a statement's evidence.
#[derive(Debug, Serialize)]
pub struct RecallTraceStatementSourceDto {
    pub memory_id: String,
    pub statement_id: String,
    pub fused_rank: u32,
    pub fused_score: f32,
}

/// An item the projector left out, and why.
#[derive(Debug, Serialize)]
pub struct RecallTraceProjectorDropDto {
    pub item: TraceItemDto,
    pub cause: ProjectorDropCauseDto,
}

/// Why the projector left an item out.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ProjectorDropCauseDto {
    NotMemoryBacked,
    StatementHasNoEvidenceMemory,
    DuplicateMemory,
    MemoryRowMissing,
    MemoryTombstoned,
    OutOfCallerScope,
}

fn projector_drop_cause(c: RecallTraceProjectorDropCause) -> ProjectorDropCauseDto {
    match c {
        RecallTraceProjectorDropCause::NotMemoryBacked => ProjectorDropCauseDto::NotMemoryBacked,
        RecallTraceProjectorDropCause::StatementHasNoEvidenceMemory => {
            ProjectorDropCauseDto::StatementHasNoEvidenceMemory
        }
        RecallTraceProjectorDropCause::DuplicateMemory => ProjectorDropCauseDto::DuplicateMemory,
        RecallTraceProjectorDropCause::MemoryRowMissing => ProjectorDropCauseDto::MemoryRowMissing,
        RecallTraceProjectorDropCause::MemoryTombstoned => ProjectorDropCauseDto::MemoryTombstoned,
        RecallTraceProjectorDropCause::OutOfCallerScope => ProjectorDropCauseDto::OutOfCallerScope,
    }
}

/// How the declared answer shape was resolved, and what it could not show.
#[derive(Debug, Serialize)]
pub struct RecallTraceResolutionDto {
    pub outcome: ResolutionOutcomeDto,
    pub gaps: Vec<RecallTraceGapDto>,
}

/// The resolution's outcome.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ResolutionOutcomeDto {
    NotDeclared,
    Honoured,
    DisplacedContested,
    DisplacedEmptyNoCell,
    DisplacedEmptyNoCurrentClaim,
    DisplacedEmptyNotInForce,
    DisplacedOneCurrentClaim,
    DisplacedMultiValued,
}

fn resolution_outcome(o: RecallTraceResolutionOutcome) -> ResolutionOutcomeDto {
    use RecallTraceResolutionOutcome as W;
    match o {
        W::NotDeclared => ResolutionOutcomeDto::NotDeclared,
        W::Honoured => ResolutionOutcomeDto::Honoured,
        W::DisplacedContested => ResolutionOutcomeDto::DisplacedContested,
        W::DisplacedEmptyNoCell => ResolutionOutcomeDto::DisplacedEmptyNoCell,
        W::DisplacedEmptyNoCurrentClaim => ResolutionOutcomeDto::DisplacedEmptyNoCurrentClaim,
        W::DisplacedEmptyNotInForce => ResolutionOutcomeDto::DisplacedEmptyNotInForce,
        W::DisplacedOneCurrentClaim => ResolutionOutcomeDto::DisplacedOneCurrentClaim,
        W::DisplacedMultiValued => ResolutionOutcomeDto::DisplacedMultiValued,
    }
}

/// Evidence the answer rests on but does not carry, and why.
#[derive(Debug, Serialize)]
pub struct RecallTraceGapDto {
    pub item: TraceItemDto,
    pub reason: Option<DropReasonDto>,
}

/// Why evidence was left out of the answer.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DropReasonDto {
    Filter,
    Exclude,
    Budget,
    Diversity,
    LaneDeclined,
}

fn drop_reason(r: RecallTraceDropReason) -> DropReasonDto {
    match r {
        RecallTraceDropReason::Filter => DropReasonDto::Filter,
        RecallTraceDropReason::Exclude => DropReasonDto::Exclude,
        RecallTraceDropReason::Budget => DropReasonDto::Budget,
        RecallTraceDropReason::Diversity => DropReasonDto::Diversity,
        RecallTraceDropReason::LaneDeclined => DropReasonDto::LaneDeclined,
    }
}

/// Where the query embedding's latency went.
#[derive(Debug, Serialize)]
pub struct RecallTraceEmbedDto {
    pub cue_latency_ms: f64,
    pub query_latency_ms: f64,
    pub query_reused_cue: bool,
    /// The query embed was still open at the deployment's hedge delay and
    /// sent its one duplicate request; `query_latency_ms` covers both.
    pub query_hedge_fired: bool,
    /// The query vector came from the hedge rather than the first request.
    pub query_hedge_won: bool,
    /// The query went unembedded because the embedding endpoint has not
    /// verified the vector space or is unreachable, so the semantic lane did
    /// not run.
    pub semantic_unavailable: bool,
}

#[cfg(test)]
mod memory_tests {
    use super::*;
    use brain_db_sdk::wire::types::{
        AnswerShapeWire, DeclaredAgentView, EncodeResponse, ForgetResponse, MemoryKindWire,
        MemoryResult,
    };

    #[test]
    fn checked_answer_serializes_every_state_and_value() {
        use brain_db_sdk::wire::types::{CheckedRowsWire, StatementObjectWire, StatementValueWire};
        use serde_json::json;

        let sources = CheckedSourcesWire::new(vec![u128::MAX, 42]).expect("two sources");
        let claim = CheckedRowWire {
            value: CheckedValueWire::Claim {
                value: ClaimValueWire::Quantity {
                    value: "1.5".into(),
                    high: Some("2.25".into()),
                    unit: Some("kg".into()),
                },
            },
            sources: sources.clone(),
        };
        let boolean = CheckedRowWire {
            value: CheckedValueWire::Boolean { value: false },
            sources: CheckedSourcesWire::default(),
        };
        let statement = CheckedRowWire {
            value: CheckedValueWire::Statement {
                value: StatementObjectWire::Value(StatementValueWire::UnixNanos(u64::MAX)),
            },
            sources: sources.clone(),
        };
        let decimal_ids = json!([u128::MAX.to_string(), "42"]);
        let claim_json = json!({
            "value": {"type":"claim", "value":{"type":"quantity","value":"1.5","high":"2.25","unit":"kg"}},
            "sources": decimal_ids
        });
        let cases = [
            (
                CheckedAnswerWire::Value { row: claim.clone() },
                json!({"state":"value", "row":claim_json}),
            ),
            (
                CheckedAnswerWire::List {
                    rows: CheckedRowsWire::new(vec![claim, boolean, statement])
                        .expect("three rows"),
                },
                json!({"state":"list", "rows":[
                    claim_json,
                    {"value":{"type":"boolean","value":false}, "sources":[]},
                    {"value":{"type":"statement","value":{"kind":"value",
                        "value":{"type":"unix_nanos","value":u64::MAX}}}, "sources":decimal_ids}
                ]}),
            ),
            (
                CheckedAnswerWire::Count {
                    count: u64::MAX,
                    sources,
                },
                json!({"state":"count","count":u64::MAX.to_string(),"sources":decimal_ids}),
            ),
            (CheckedAnswerWire::Absent, json!({"state":"absent"})),
            (CheckedAnswerWire::Ambiguous, json!({"state":"ambiguous"})),
        ];
        for (wire, expected) in cases {
            assert_eq!(
                serde_json::to_value(RecallCheckedAnswerDto::from(wire)).expect("checked answer"),
                expected
            );
        }
    }

    #[test]
    fn checked_answer_serializes_every_stop_reason() {
        use CheckedStopWire::*;
        use serde_json::json;

        let cases = [
            (Unbound, "unbound"),
            (BindingBudget, "binding_budget"),
            (Unavailable, "unavailable"),
            (Deadline, "deadline"),
            (RowBudget, "row_budget"),
            (WorkBudget, "work_budget"),
            (FrontierBudget, "frontier_budget"),
            (PageBudget, "page_budget"),
            (SourceUnavailable, "source_unavailable"),
            (UnsupportedProjection, "unsupported_projection"),
            (PremiseUnproven, "premise_unproven"),
            (Execution, "execution"),
        ];
        for (reason, tag) in cases {
            let answer = RecallCheckedAnswerDto::from(CheckedAnswerWire::Incomplete { reason });
            assert_eq!(
                serde_json::to_value(answer).expect("checked stop"),
                json!({"state":"incomplete","reason":tag})
            );
        }
    }

    /// A fact quoted from a source the creator shared reads back with the
    /// `shared` basis, and a quantity names how its amount bounds the value.
    #[test]
    fn inspect_attribution_and_quantity_bound_render_as_snake_case() {
        let attribution = AttributionDto::from(AttributionView {
            agent: AttributionAgent::Creator,
            basis: AttributionBasis::Shared,
            span: None,
        });
        let json = serde_json::to_value(&attribution).expect("attribution JSON");
        assert_eq!(json["basis"], "shared");
        for (bound, text) in [
            (QuantityBoundView::Exact, "exact"),
            (QuantityBoundView::Approximate, "approximate"),
            (QuantityBoundView::AtLeast, "at_least"),
            (QuantityBoundView::AtMost, "at_most"),
        ] {
            let quantity = QuantityDto::from(QuantityView {
                value: QuantityValue::Value("3".into()),
                unit: QuantityUnit {
                    text: "doses".into(),
                    code: None,
                },
                property: "count".into(),
                of: None,
                bound,
                subset_of: None,
                inferred: false,
                derived: false,
                spans: QuantitySpans {
                    value: None,
                    unit: None,
                    of: None,
                },
            });
            let json = serde_json::to_value(&quantity).expect("quantity JSON");
            assert_eq!(json["bound"], text);
            assert!(json.get("approximate").is_none());
        }
    }

    /// A said-at window takes a range or a reference, and no other key.
    #[test]
    fn recall_body_reads_a_said_at_window() {
        let body: RecallBody = serde_json::from_str(
            r#"{"query":"q","time_window":{"from_unix_nanos":-5,"until_unix_nanos":9}}"#,
        )
        .expect("window parses");
        assert_eq!(
            body.time_window.map(RecallTimeWindowWire::from),
            Some(RecallTimeWindowWire::range(Some(-5), Some(9)))
        );
        assert!(
            serde_json::from_str::<RecallBody>(r#"{"query":"q","time_window":{"at":1}}"#).is_err()
        );
        assert!(
            serde_json::from_str::<RecallBody>(
                r#"{"query":"q","time_window":{"from_unix_nanos":"1"}}"#
            )
            .is_err()
        );
    }

    #[test]
    fn list_row_counts_render_people() {
        let row = MemoryListItem {
            memory_id: 42,
            space_id: [0xAA; 16],
            session_id: 0,
            session_ordinal: None,
            speaker: None,
            text: "Example memory".into(),
            kind: 0,
            lifecycle: MemoryLifecycleWire::Current,
            ingested_at: 3,
            created_at: None,
            salience_now: 0.5,
            salience_initial: 0.5,
            counts: Known::Exact {
                value: MemoryRowCounts {
                    statements: 0,
                    entities: 3,
                    people: 1,
                    relations: 0,
                    links_in: 0,
                    links_out: 0,
                },
            },
            pipeline: MemoryPipelineWire::Settled,
            source: None,
        };

        let json = serde_json::to_value(MemoryListItemDto::new(row, "own".into())).unwrap();

        assert_eq!(json["counts"]["state"], "exact");
        assert_eq!(json["counts"]["value"]["entities"], 3);
        assert_eq!(json["counts"]["value"]["people"], 1);
    }

    fn recall_frame(
        shape: AnswerShapeWire,
        evidence_complete: bool,
        memories: Vec<MemoryResult>,
    ) -> brain_db_sdk::wire::types::RecallResponseFrame {
        brain_db_sdk::wire::types::RecallResponseFrame {
            shape,
            shape_disposition: brain_db_sdk::wire::types::ShapeDispositionWire::NotDeclared,
            empty_reason: None,
            emptied_by_state: None,
            cell: None,
            claims: Vec::new(),
            claims_next_cursor: Vec::new(),
            event_result: None,
            checked_answer: None,
            evidence_complete,
            sets: brain_db_sdk::wire::types::Sets::default(),
            paths: brain_db_sdk::wire::types::Paths::default(),
            relevance: brain_db_sdk::wire::types::RecallRelevanceWire::Unjudged,
            premise: None,
            cumulative_count: u32::try_from(memories.len()).unwrap_or(u32::MAX),
            memories,
            is_final: true,
            estimated_remaining: Some(0),
            trace: None,
            settled_through_lsn: 0,
            accepted_write_lsn: 0,
            degraded: None,
        }
    }

    /// The request's own space: storage id `[0xAA; 16]`, public id `own`.
    fn names() -> SpaceNames {
        SpaceNames::own([0xAA; 16], "own".into())
    }

    fn sample_result(tag: u8, text: &str) -> MemoryResult {
        MemoryResult {
            attachments: Vec::new(),
            speaker: None,
            memory_id: u128::from(tag),
            text: text.into(),
            similarity_score: 0.9,
            confidence: 0.8,
            salience_now: 0.5,
            kind: MemoryKindWire::Semantic,
            space_id: [tag; 16],
            session_id: 0,
            ingested_at: 1,
            session_ordinal: None,
            lifecycle: MemoryLifecycleWire::Current,
            counts: Known::Unknown {
                reason: brain_db_sdk::wire::types::UnknownReason::Unavailable,
            },
            pipeline: MemoryPipelineWire::Settled,
            matched_question: None,
            edges: None,
            contributing_retrievers: vec![],
            claims: brain_db_sdk::wire::types::HitClaims::default(),
            exchange: vec![brain_db_sdk::wire::types::ExchangeMember {
                attachments: Vec::new(),
                memory_id: u128::from(tag),
                text: text.into(),
                created_at: None,
                promoted_assertion: None,
                ingested_at: 1,
                speaker: None,
                matched: true,
            }],
            fused_score: 0.7,
            rerank_score: None,
            salience_initial: 0.5,
            lsn: 1,
            flags: 0,
            consolidated_at_unix_nanos: None,
            created_at: None,
            promoted_assertion: None,
            edges_out_count: 0,
            edges_in_count: 0,
            graph: None,
        }
    }

    #[test]
    fn forget_body_parses_decimal_id_and_rejects_junk() {
        let ok = ForgetBody {
            memory_id: "42".into(),
            hard: true,
        };
        assert_eq!(ok.parse_id().unwrap(), 42u128);
        assert!(
            ForgetBody {
                memory_id: "not-a-number".into(),
                hard: false,
            }
            .parse_id()
            .is_err()
        );
    }

    #[test]
    fn encode_response_maps_every_field_and_kind_byte() {
        let resp = EncodeResponse {
            memory_id: 7,
            was_deduplicated: true,
            salience: 0.42,
            auto_edges_added: 3,
            lsn: u64::MAX,
            space_id: [0xAB; 16],
            session_id: u64::MAX,
            kind: MemoryKindWire::Consolidated,
            ingested_at: 1_700_000_000,
            edges_out_count: 0,
            embedding_model_fp: [0; 16],
            pending_stages: vec![],
            has_active_schema: true,
            trace: None,
            processing_lag: u64::MAX,
        };
        let dto = EncodeResponseDto::new(resp, "own".into());
        assert_eq!(dto.processing_lag, u64::MAX);
        assert_eq!(dto.memory_id, "7"); // 128-bit id -> decimal string
        assert!(dto.was_deduplicated);
        assert_eq!(dto.salience.to_bits(), 0.42f32.to_bits());
        assert_eq!(dto.kind, MemoryKindDto::Consolidated);
        assert_eq!(
            dto.space_id, "own",
            "the public id, never Brain's storage id"
        );
        assert_eq!(dto.ingested_at, "1700000000");
        assert_eq!(dto.auto_edges_added, 3);
        let json = serde_json::to_value(dto).unwrap();
        assert_eq!(json["lsn"], "18446744073709551615");
        assert_eq!(json["session_id"], "18446744073709551615");
    }

    #[test]
    fn stage_record_lsn_is_a_decimal_string() {
        let dto = StageRecordDto::from(EncodeStageRecord {
            memory_id: 7,
            kind: 0,
            salience: 0.5,
            ingested_at: 100,
            created_at: None,
            vector_dim: 384,
            text_len: 5,
            lsn: u64::MAX,
        });
        let json = serde_json::to_value(dto).unwrap();
        assert_eq!(json["lsn"], "18446744073709551615");
    }

    fn set_with_quote(label: &str) -> brain_db_sdk::wire::types::Sets {
        serde_json::from_value(serde_json::json!([{
            "holder": {"id": vec![1_u8; 16], "name": "Ada", "kind": "person"},
            "spans": [{
                "readings": [{"label": label, "kind": "class"}],
                "relaxed": false,
                "occurrences": {"occurrences": 2, "open_ended": 0, "possibly_restated": 1}
            }],
            "members": [{
                "claim": {
                    "holder": null, "subject_text": "Ada",
                    "relation": {"label": "owns", "class": "declared"},
                    "value": {"time": {"stated": "2023-05"}},
                    "polarity": "positive", "modality": "intended", "kind": "event",
                    "event_at_unix_nanos": null, "currency": "contested",
                    "sources": {"count": 0, "first": []}
                },
                "role": "object",
                "occurrences": [{
                    "memory_id": 9, "session_ordinal": null, "at_unix_nanos": 5
                }],
                "occurrence_total": 3,
                "evidence": {"quote": {"memory_id": 9, "text": "Ada booked it"}}
            }],
            "total": 4, "truncation": "deadline"
        }]))
        .expect("sets fixture")
    }

    /// An occurrence whose citing memory states no time reaches the response
    /// with a null `at_unix_nanos`, not a zero date.
    #[test]
    fn an_undated_set_occurrence_reads_null() {
        let mut sets = serde_json::to_value(set_with_quote("undated")).unwrap();
        sets[0]["members"][0]["occurrences"][0]["at_unix_nanos"] = serde_json::Value::Null;
        let sets: brain_db_sdk::wire::types::Sets = serde_json::from_value(sets).unwrap();
        let json = serde_json::to_value(RecallSetDto::new(&sets[0], true)).unwrap();
        assert_eq!(
            json["members"][0]["occurrences"][0]["at_unix_nanos"],
            serde_json::Value::Null
        );
    }

    /// A member whose words a page hit already shows names that hit's rank;
    /// a span with no occurrence count leaves `occurrences` out.
    #[test]
    fn a_hit_evidenced_member_names_its_rank() {
        let mut sets = serde_json::to_value(set_with_quote("pets")).unwrap();
        sets[0]["members"][0]["evidence"] = serde_json::json!({"hit": {"rank": 2}});
        sets[0]["spans"][0]
            .as_object_mut()
            .unwrap()
            .remove("occurrences");
        sets[0]["spans"][0]["readings"][0]["kind"] = serde_json::json!("relation_of");
        sets[0]["members"][0]["role"] = serde_json::json!("subject");
        sets[0]["truncation"] = serde_json::Value::Null;
        sets[0]["total"] = serde_json::json!(1);
        let sets: brain_db_sdk::wire::types::Sets = serde_json::from_value(sets).unwrap();
        let json = serde_json::to_value(RecallSetDto::new(&sets[0], false)).unwrap();
        assert_eq!(
            json["members"][0]["evidence"],
            serde_json::json!({"type": "hit", "rank": 2})
        );
        assert_eq!(json["members"][0]["role"], "subject");
        assert_eq!(
            json["spans"][0],
            serde_json::json!({
                "readings": [{"label": "pets", "kind": "relation_of"}],
                "relaxed": false
            })
        );
        assert_eq!(json["truncation"], serde_json::Value::Null);
    }

    /// Each filler carries its reference record: the cited words, the
    /// composer's label and how the referent was decided; a filler the
    /// composer labels no words for carries `"reference": null`. An asked
    /// assertion's modality reads `asked`.
    #[test]
    fn an_inspected_filler_carries_its_reference_record() {
        use brain_db_sdk::wire::types::{
            IdentityRuleView, ReferenceLabelView, ReferenceResolutionView,
        };
        let filler = |reference| AssertionFillerView {
            slot: StructuralSlot::Subject,
            value: AssertionValueView::Literal("Nate".into()),
            citation: Citation::Span(Span { start: 0, end: 4 }),
            schema_role: None,
            reference,
            label: None,
            question: None,
            purpose: None,
        };
        let cases = [
            (
                Some(RoleReferenceView {
                    span: Some(Span { start: 0, end: 4 }),
                    label: ReferenceLabelView::Named,
                    resolution: ReferenceResolutionView::Identity {
                        rule: IdentityRuleView::ShortForm,
                    },
                }),
                serde_json::json!({
                    "span": {"start": 0, "end": 4}, "label": "named",
                    "resolution": {"basis": "identity", "rule": "short_form"}
                }),
            ),
            (
                Some(RoleReferenceView {
                    span: None,
                    label: ReferenceLabelView::Speaker,
                    resolution: ReferenceResolutionView::Declared {
                        agent: DeclaredAgentView::SegmentCreator,
                    },
                }),
                serde_json::json!({
                    "span": null, "label": "speaker",
                    "resolution": {"basis": "declared", "agent": "segment_creator"}
                }),
            ),
            (
                Some(RoleReferenceView {
                    span: Some(Span { start: 0, end: 2 }),
                    label: ReferenceLabelView::ProForm,
                    resolution: ReferenceResolutionView::Unresolved,
                }),
                serde_json::json!({
                    "span": {"start": 0, "end": 2}, "label": "pro_form",
                    "resolution": {"basis": "unresolved"}
                }),
            ),
            (None, serde_json::Value::Null),
        ];
        for (reference, expected) in cases {
            let json = serde_json::to_value(AssertionFillerDto::from(filler(reference))).unwrap();
            assert_eq!(json.get("reference"), Some(&expected), "{json}");
        }
        assert_eq!(serde_json::to_value(Modality::Asked).unwrap(), "asked");
    }

    #[test]
    fn recall_sets_come_from_the_final_frame_and_quote_only_with_text() {
        let mut earlier = recall_frame(AnswerShapeWire::Passages, true, Vec::new());
        earlier.is_final = false;
        earlier.sets = set_with_quote("earlier");
        let mut last = recall_frame(AnswerShapeWire::Passages, true, Vec::new());
        last.sets = set_with_quote("final");

        let json = serde_json::to_value(RecallResponseDto::from_frames(
            vec![earlier.clone(), last.clone()],
            &names(),
            true,
        ))
        .unwrap();
        assert_eq!(json["sets"].as_array().map(Vec::len), Some(1));
        let set = &json["sets"][0];
        assert_eq!(
            set["spans"],
            serde_json::json!([{
                "readings": [{"label": "final", "kind": "class"}],
                "relaxed": false,
                "occurrences": {"occurrences": 2, "open_ended": 0, "possibly_restated": 1}
            }])
        );
        assert_eq!(set["total"], 4);
        assert_eq!(set["truncation"], "deadline");
        assert_eq!(set["holder"]["id"], "01010101-0101-0101-0101-010101010101");
        let member = &set["members"][0];
        assert_eq!(
            member["claim"]["relation"],
            serde_json::json!({"class": "declared", "label": "owns"})
        );
        assert_eq!(
            member["claim"]["value"],
            serde_json::json!({"type": "time", "stated": "2023-05"})
        );
        assert_eq!(member["claim"]["currency"], "contested");
        assert_eq!(member["claim"]["modality"], "intended");
        assert_eq!(member["role"], "object");
        assert_eq!(member["occurrence_total"], 3);
        assert_eq!(
            member["occurrences"][0],
            serde_json::json!({"memory_id": "9", "session_ordinal": null, "at_unix_nanos": 5})
        );
        assert_eq!(
            member["evidence"],
            serde_json::json!({"type": "quote", "memory_id": "9", "text": "Ada booked it"})
        );

        let withheld = serde_json::to_value(RecallResponseDto::from_frames(
            vec![earlier, last],
            &names(),
            false,
        ))
        .unwrap();
        assert_eq!(
            withheld["sets"][0]["members"][0]["evidence"]["text"],
            serde_json::Value::Null
        );
    }

    #[test]
    fn a_recall_without_sets_or_claims_carries_empty_lists() {
        let json = serde_json::to_value(RecallResponseDto::from_frames(
            vec![recall_frame(
                AnswerShapeWire::Passages,
                true,
                vec![sample_result(0xAA, "hit")],
            )],
            &names(),
            true,
        ))
        .unwrap();
        assert_eq!(json["sets"], serde_json::json!([]));
        assert_eq!(json["memories"][0]["claims"], serde_json::json!([]));
    }

    #[test]
    fn every_answer_shape_has_its_own_json_name() {
        let cases = [
            (AnswerShapeWire::Singular, "singular"),
            (AnswerShapeWire::Set, "set"),
            (AnswerShapeWire::Contested, "contested"),
            (AnswerShapeWire::Scalar, "scalar"),
            (AnswerShapeWire::Empty, "empty"),
            (AnswerShapeWire::Passages, "passages"),
        ];
        for (shape, expected) in cases {
            let dto = RecallResponseDto::from_frames(
                vec![recall_frame(shape, true, vec![sample_result(0xAA, "hit")])],
                &names(),
                true,
            );
            assert_eq!(dto.shape, expected);
            assert_eq!(dto.memories.len(), 1);
            assert_eq!(dto.memories[0].memory_id, "170"); // 0xAA decimal
            assert_eq!(dto.memories[0].text, "hit");
            assert_eq!(dto.memories[0].kind, MemoryKindDto::Semantic);
            assert_eq!(dto.memories[0].space_id.as_deref(), Some("own"));
        }
    }

    /// The answer header is decided before retrieval runs, so every frame
    /// carries it identically and the final one speaks for the recall. An
    /// incomplete verdict must survive the fold: it is the engine saying
    /// *this is the answer and I could not show you all of it*.
    #[test]
    fn the_evidence_verdict_survives_the_fold_across_frames() {
        let dto = RecallResponseDto::from_frames(
            vec![
                recall_frame(
                    AnswerShapeWire::Passages,
                    false,
                    vec![sample_result(0xAA, "first")],
                ),
                recall_frame(
                    AnswerShapeWire::Passages,
                    false,
                    vec![sample_result(0xBB, "second")],
                ),
            ],
            &names(),
            true,
        );
        assert!(!dto.evidence_complete);
        assert_eq!(dto.memories.len(), 2, "frames are flattened");
    }

    /// A recall that streamed nothing answered nothing. That is `passages`
    /// with no memories — never `empty`, which would claim a cell was read
    /// and found to hold no claim in force.
    #[test]
    fn a_recall_that_streamed_no_frame_is_passages_and_not_empty() {
        let dto = RecallResponseDto::from_frames(Vec::new(), &names(), true);
        assert_eq!(dto.shape, "passages");
        assert!(!dto.evidence_complete);
        assert!(dto.memories.is_empty());
        assert_eq!(
            (
                dto.settled_through_lsn.as_str(),
                dto.accepted_write_lsn.as_str()
            ),
            ("0", "0")
        );
    }

    /// The watermarks are the space's state when the read started, carried by
    /// the final frame as decimal strings so a 64-bit LSN survives JSON.
    #[test]
    fn recall_carries_the_read_start_watermarks_as_decimal_strings() {
        let mut first = recall_frame(AnswerShapeWire::Passages, true, Vec::new());
        first.settled_through_lsn = 1;
        first.accepted_write_lsn = 2;
        let mut last = recall_frame(AnswerShapeWire::Passages, true, Vec::new());
        last.settled_through_lsn = u64::MAX - 1;
        last.accepted_write_lsn = u64::MAX;
        let json = serde_json::to_value(RecallResponseDto::from_frames(
            vec![first, last],
            &names(),
            true,
        ))
        .unwrap();
        assert_eq!(json["settled_through_lsn"], "18446744073709551614");
        assert_eq!(json["accepted_write_lsn"], "18446744073709551615");
    }

    /// A recall read without the semantic lane names that part on the
    /// response; a recall that ran whole carries no `degraded`.
    #[test]
    fn recall_names_the_pipeline_part_it_was_read_without() {
        let mut frame = recall_frame(AnswerShapeWire::Passages, true, Vec::new());
        frame.degraded = Some(RecallDegradedWire::SemanticUnavailable);
        let json =
            serde_json::to_value(RecallResponseDto::from_frames(vec![frame], &names(), true))
                .unwrap();
        assert_eq!(json["degraded"], "semantic_unavailable");

        let whole = recall_frame(AnswerShapeWire::Passages, true, Vec::new());
        let json =
            serde_json::to_value(RecallResponseDto::from_frames(vec![whole], &names(), true))
                .unwrap();
        assert!(json.get("degraded").is_none());
    }

    /// A chain walk stopped at the deadline names the graph walk as the part
    /// read short, and a frame without paths sends an empty list.
    #[test]
    fn a_walk_stopped_at_the_deadline_is_a_degraded_graph_walk() {
        let mut frame = recall_frame(AnswerShapeWire::Passages, true, Vec::new());
        frame.degraded = Some(RecallDegradedWire::GraphWalk);
        let json =
            serde_json::to_value(RecallResponseDto::from_frames(vec![frame], &names(), true))
                .unwrap();
        assert_eq!(json["degraded"], "graph_walk");
        assert_eq!(json["paths"], serde_json::json!([]));
    }

    /// Each degraded marker reaches the response under its own name.
    #[test]
    fn every_degraded_marker_has_its_own_name() {
        for (wire, name) in [
            (
                RecallDegradedWire::SemanticUnavailable,
                "semantic_unavailable",
            ),
            (RecallDegradedWire::GraphWalk, "graph_walk"),
            (RecallDegradedWire::SemanticPartial, "semantic_partial"),
            (
                RecallDegradedWire::SemanticApproximate,
                "semantic_approximate",
            ),
            (RecallDegradedWire::SlotsPartial, "slots_partial"),
        ] {
            let mut frame = recall_frame(AnswerShapeWire::Passages, true, Vec::new());
            frame.degraded = Some(wire);
            let json =
                serde_json::to_value(RecallResponseDto::from_frames(vec![frame], &names(), true))
                    .unwrap();
            assert_eq!(json["degraded"], name);
        }
    }

    /// The final frame's premise check reaches the response with entity ids
    /// as UUID strings; a recall that did not check carries no `premise`.
    #[test]
    fn recall_reports_the_premise_check_by_entity_id() {
        let mut frame = recall_frame(AnswerShapeWire::Passages, true, Vec::new());
        frame.premise = Some(PremiseWire {
            state: PremiseStateWire::Contradicted,
            asked: vec![[0x11; 16]],
            found: vec![[0x22; 16], [0x33; 16]],
            contradiction: Some(PremiseContradictionWire::OtherSubject),
            unknown: None,
            claims: vec![PremiseClaimWire {
                statement: [0x77; 16],
                memory: 9,
                subject: [0x22; 16],
                basis: PremiseBasisWire::Declared {
                    agent: DeclaredAgentView::Creator,
                },
            }],
            memories: vec![PremiseMemoryWire {
                memory: 9,
                extraction: PremiseExtractionWire::Settled,
                unresolved: 0,
            }],
        });
        let json =
            serde_json::to_value(RecallResponseDto::from_frames(vec![frame], &names(), true))
                .unwrap();
        assert_eq!(
            json["premise"],
            serde_json::json!({
                "state": "contradicted",
                "asked": ["11111111-1111-1111-1111-111111111111"],
                "found": [
                    "22222222-2222-2222-2222-222222222222",
                    "33333333-3333-3333-3333-333333333333"
                ],
                "contradiction": "other_subject",
                "claims": [{
                    "statement": "77777777-7777-7777-7777-777777777777",
                    "memory": "9",
                    "subject": "22222222-2222-2222-2222-222222222222",
                    "basis": {"basis": "declared", "agent": "creator"}
                }],
                "memories": [{"memory": "9", "extraction": "settled", "unresolved": 0}]
            })
        );
        for (state, name) in [
            (PremiseStateWire::Supported, "supported"),
            (PremiseStateWire::NoEvidence, "no_evidence"),
            (PremiseStateWire::Contested, "contested"),
            (PremiseStateWire::Unknown, "unknown"),
        ] {
            assert_eq!(
                serde_json::to_value(PremiseStateDto::from(state)).unwrap(),
                name
            );
        }
        let unchecked = serde_json::to_value(RecallResponseDto::from_frames(
            vec![recall_frame(AnswerShapeWire::Passages, true, Vec::new())],
            &names(),
            true,
        ))
        .unwrap();
        assert!(unchecked.get("premise").is_none(), "{unchecked}");
    }

    /// A premise that cannot be judged reaches the response as `unknown` with
    /// its reason and the memories read, never as `no_evidence`; a composer
    /// basis without a label carries an explicit null.
    #[test]
    fn recall_reports_an_unknown_premise_with_its_reason_and_the_memories_read() {
        let mut frame = recall_frame(AnswerShapeWire::Passages, true, Vec::new());
        frame.premise = Some(PremiseWire {
            state: PremiseStateWire::Unknown,
            asked: vec![[0x11; 16]],
            found: Vec::new(),
            contradiction: None,
            unknown: Some(PremiseUnknownWire::ExtractionPending),
            claims: Vec::new(),
            memories: vec![
                PremiseMemoryWire {
                    memory: 3,
                    extraction: PremiseExtractionWire::Pending,
                    unresolved: 0,
                },
                PremiseMemoryWire {
                    memory: 4,
                    extraction: PremiseExtractionWire::ReadFault,
                    unresolved: 2,
                },
            ],
        });
        let json =
            serde_json::to_value(RecallResponseDto::from_frames(vec![frame], &names(), true))
                .unwrap();
        assert_eq!(
            json["premise"],
            serde_json::json!({
                "state": "unknown",
                "asked": ["11111111-1111-1111-1111-111111111111"],
                "found": [],
                "unknown": "extraction_pending",
                "claims": [],
                "memories": [
                    {"memory": "3", "extraction": "pending", "unresolved": 0},
                    {"memory": "4", "extraction": "read_fault", "unresolved": 2}
                ]
            })
        );
        let composer = RecallPremiseClaimDto::from(PremiseClaimWire {
            statement: [0x01; 16],
            memory: 5,
            subject: [0x02; 16],
            basis: PremiseBasisWire::Composer { label: None },
        });
        assert_eq!(
            serde_json::to_value(composer).unwrap()["basis"],
            serde_json::json!({"basis": "composer", "label": null})
        );
        for (contradiction, name) in [
            (PremiseContradictionWire::Value, "value"),
            (PremiseContradictionWire::Denied, "denied"),
        ] {
            assert_eq!(
                serde_json::to_value(PremiseContradictionDto::from(contradiction)).unwrap(),
                name
            );
        }
        for (unknown, name) in [
            (PremiseUnknownWire::Unresolved, "unresolved"),
            (PremiseUnknownWire::ExtractionFailed, "extraction_failed"),
            (PremiseUnknownWire::ReadFault, "read_fault"),
            (PremiseUnknownWire::OtherHolder, "other_holder"),
        ] {
            assert_eq!(
                serde_json::to_value(PremiseUnknownDto::from(unknown)).unwrap(),
                name
            );
        }
    }

    /// Every enumerated value is a snake_case name and the claims cursor is
    /// hex; no field of a recall answer is a number standing for a name.
    #[test]
    fn a_recall_answer_carries_names_and_a_hex_cursor() {
        use brain_db_sdk::wire::types::{
            ClaimView, EdgeKindWire, EdgeView, EmptyReasonWire, ShapeDispositionWire,
        };
        let mut frame = recall_frame(
            AnswerShapeWire::Empty,
            true,
            vec![MemoryResult {
                attachments: Vec::new(),
                speaker: None,
                contributing_retrievers: vec![
                    RetrieverNameWire::Semantic,
                    RetrieverNameWire::Lexical,
                ],
                edges: Some(vec![EdgeView {
                    target: 5,
                    kind: EdgeKindWire::FollowedBy,
                    weight: 0.5,
                }]),
                ..sample_result(0xAA, "hit")
            }],
        );
        frame.shape_disposition = ShapeDispositionWire::Displaced;
        frame.empty_reason = Some(EmptyReasonWire::NotInForce);
        frame.emptied_by_state = Some(ClaimStateWire::Retracted);
        frame.claims_next_cursor = vec![0x0a, 0xff];
        frame.claims = vec![ClaimView {
            statement_id: [1; 16],
            object_label: "x".into(),
            object_entity_id: None,
            object_value: None,
            state: ClaimStateWire::Unspecified,
            polarity: Polarity::Negative,
            tier: 3,
            confidence: 0.5,
            valid_from_unix_nanos: 0,
            valid_to_unix_nanos: 0,
            evidence: vec![7],
        }];
        let json =
            serde_json::to_value(RecallResponseDto::from_frames(vec![frame], &names(), true))
                .expect("serialize");
        assert_eq!(json["shape_disposition"], "displaced");
        assert_eq!(json["empty_reason"], "not_in_force");
        assert_eq!(json["emptied_by_state"], "retracted");
        assert_eq!(json["claims_next_cursor"], "0aff");
        assert_eq!(json["claims"][0]["polarity"], "negative");
        assert_eq!(json["claims"][0]["state"], "unspecified");
        assert_eq!(json["claims"][0]["tier"], "curated");
        let hit = &json["memories"][0];
        assert_eq!(hit["kind"], "semantic");
        assert_eq!(hit["space_id"], "own");
        assert_eq!(
            hit["contributing_retrievers"],
            serde_json::json!(["semantic", "lexical"])
        );
        assert_eq!(hit["edges"][0]["kind"], "followed_by");
    }

    /// An exhausted claims list carries no cursor key at all.
    #[test]
    fn an_exhausted_claims_list_has_no_cursor() {
        let json = serde_json::to_value(RecallResponseDto::from_frames(
            vec![recall_frame(AnswerShapeWire::Passages, true, Vec::new())],
            &names(),
            true,
        ))
        .expect("serialize");
        assert!(json.get("claims_next_cursor").is_none(), "{json}");
    }

    /// A recall that found nothing answering the query says `no_match`, which
    /// an empty space's empty page (`unjudged`) does not.
    #[test]
    fn a_no_match_recall_is_distinguishable_from_an_empty_space() {
        let mut no_match = recall_frame(AnswerShapeWire::Passages, true, Vec::new());
        no_match.relevance = brain_db_sdk::wire::types::RecallRelevanceWire::NoMatch;
        let empty = recall_frame(AnswerShapeWire::Passages, true, Vec::new());
        let json = |frame| {
            serde_json::to_value(RecallResponseDto::from_frames(vec![frame], &names(), true))
                .expect("serialize")
        };
        let (no_match, empty) = (json(no_match), json(empty));
        assert_eq!(no_match["relevance"], "no_match");
        assert_eq!(no_match["memories"], serde_json::json!([]));
        assert_eq!(empty["relevance"], "unjudged");
        assert_eq!(empty["memories"], serde_json::json!([]));
    }

    #[test]
    fn recall_hit_with_an_unknown_storage_space_has_no_public_name() {
        let hit = MemoryHit::new(sample_result(0xBB, "elsewhere"), &names(), true);
        let json = serde_json::to_value(&hit).expect("serialize");
        assert_eq!(json.get("space_id"), Some(&serde_json::Value::Null));
    }

    /// Request enums are names; a number or an unknown name is refused.
    #[test]
    fn request_enums_are_names_only() {
        let body: RecallBody = serde_json::from_str(
            r#"{"query":"q","want":"singular","kinds":["episodic","consolidated"],"claims_cursor":"0aff"}"#,
        )
        .expect("names parse");
        assert_eq!(body.want, Some(WantDto::Singular));
        assert_eq!(
            body.kinds().unwrap(),
            vec![MemoryKindWire::Episodic, MemoryKindWire::Consolidated]
        );
        assert_eq!(body.claims_cursor().unwrap(), vec![0x0a, 0xff]);
        assert!(serde_json::from_str::<RecallBody>(r#"{"query":"q","want":0}"#).is_err());
        assert!(
            serde_json::from_str::<RecallBody>(r#"{"query":"q","scope":"namespace"}"#).is_err()
        );
        assert!(serde_json::from_str::<RecallBody>(r#"{"query":"q","kinds":[1]}"#).is_err());
        let unknown: RecallBody =
            serde_json::from_str(r#"{"query":"q","kinds":["unknown"]}"#).unwrap();
        assert!(unknown.kinds().is_err());
        let bad_cursor: RecallBody =
            serde_json::from_str(r#"{"query":"q","claims_cursor":"zz"}"#).unwrap();
        assert!(bad_cursor.claims_cursor().is_err());

        let encode: EncodeBody = serde_json::from_str(r#"{"text":"x","wait":"derived"}"#).unwrap();
        assert_eq!(encode.wait, WaitModeDto::Derived);
        assert!(serde_json::from_str::<EncodeBody>(r#"{"text":"x","wait":1}"#).is_err());
    }

    #[test]
    fn pending_stages_are_names() {
        let resp = EncodeResponse {
            memory_id: 1,
            was_deduplicated: false,
            salience: 0.5,
            auto_edges_added: 0,
            lsn: 1,
            space_id: [0xAB; 16],
            session_id: 0,
            kind: MemoryKindWire::Episodic,
            ingested_at: 1,
            edges_out_count: 0,
            embedding_model_fp: [0; 16],
            pending_stages: vec![
                StageKind::Embedding,
                StageKind::AutoEdge,
                StageKind::TemporalEdge,
                StageKind::Extractor,
            ],
            has_active_schema: false,
            trace: None,
            processing_lag: 3,
        };
        let json = serde_json::to_value(EncodeResponseDto::new(resp, "own".into())).unwrap();
        assert_eq!(
            json["pending_stages"],
            serde_json::json!(["embedding", "auto_edge", "temporal_edge", "extractor"])
        );
        assert_eq!(json["processing_lag"], 3);
        assert_eq!(json["kind"], "episodic");
        assert_eq!(json["space_id"], "own");
    }

    #[test]
    fn forget_response_maps_fields() {
        let dto = ForgetResponseDto::from(ForgetResponse {
            memory_id: 42,
            was_already_forgotten: true,
            edges_removed: 4,
            restore_until: Some(123),
        });
        assert_eq!(dto.memory_id, "42");
        assert!(dto.was_already_forgotten);
        assert_eq!(dto.edges_removed, 4);
        assert_eq!(dto.restore_until, Some(123));
    }

    /// A caller that does not set `include_graph` sees no `graph` key at all,
    /// not `null` — `skip_serializing_if` keeps the response unchanged for
    /// them.
    #[test]
    fn a_hit_without_enrichment_gains_no_key() {
        let hit = MemoryHit::new(sample_result(7, "t"), &names(), true);
        let json = serde_json::to_value(&hit).expect("serialize");
        assert!(
            json.get("graph").is_none(),
            "an unasked-for graph must be absent, not null: {json}"
        );
    }

    fn attachment(text: &str, media_type: &str) -> Attachment {
        Attachment {
            text: text.into(),
            media_type: media_type.into(),
        }
    }

    /// A hit and each exchange turn carry their attachment descriptions in the
    /// order supplied; a turn whose text is withheld withholds them too.
    #[test]
    fn a_hit_and_its_turns_carry_their_attachments_in_order() {
        let mut result = sample_result(7, "t");
        result.attachments = vec![
            attachment("a red kite over the beach", "image/jpeg"),
            attachment("ticket stub", "image/png"),
        ];
        result.exchange[0].attachments = vec![attachment("the agenda", "application/pdf")];

        let json = serde_json::to_value(MemoryHit::new(result.clone(), &names(), true))
            .expect("serialize");
        assert_eq!(
            json["attachments"],
            serde_json::json!([
                {"text": "a red kite over the beach", "media_type": "image/jpeg"},
                {"text": "ticket stub", "media_type": "image/png"},
            ])
        );
        assert_eq!(
            json["exchange"][0]["attachments"],
            serde_json::json!([{"text": "the agenda", "media_type": "application/pdf"}])
        );

        let withheld =
            serde_json::to_value(MemoryHit::new(result, &names(), false)).expect("serialize");
        assert_eq!(withheld["exchange"][0]["text"], serde_json::Value::Null);
        assert!(withheld["exchange"][0].get("attachments").is_none());
    }

    /// A hit or turn without attachments has no `attachments` key.
    #[test]
    fn a_hit_without_attachments_gains_no_key() {
        let json =
            serde_json::to_value(MemoryHit::new(sample_result(7, "t"), &names(), true)).unwrap();
        assert!(json.get("attachments").is_none(), "{json}");
        assert!(json["exchange"][0].get("attachments").is_none(), "{json}");
    }

    /// The hit as a client parses it off the wire: `to_value` keeps an `f32`
    /// widened to `f64`, while the serialized text carries its shortest
    /// decimal.
    fn wire_json(hit: &MemoryHit) -> serde_json::Value {
        let text = serde_json::to_string(hit).expect("serialize");
        serde_json::from_str(&text).expect("parse")
    }

    /// Both ranking scores travel from the Brain frame unchanged; a hit the
    /// reranker scored carries the number, one it did not carries `null`.
    #[test]
    fn a_hit_carries_fused_and_rerank_scores() {
        let reranked = MemoryHit::new(
            MemoryResult {
                attachments: Vec::new(),
                speaker: None,
                similarity_score: 0.0,
                fused_score: 0.0635,
                rerank_score: Some(4.25),
                ..sample_result(1, "lexical only")
            },
            &names(),
            true,
        );
        let json = wire_json(&reranked);
        assert_eq!(json["similarity_score"].as_f64(), Some(0.0));
        assert_eq!(json["fused_score"].as_f64(), Some(0.0635));
        assert_eq!(json["rerank_score"].as_f64(), Some(4.25));

        let unreranked = MemoryHit::new(
            MemoryResult {
                attachments: Vec::new(),
                speaker: None,
                rerank_score: None,
                ..sample_result(2, "not reranked")
            },
            &names(),
            true,
        );
        let json = wire_json(&unreranked);
        assert_eq!(json["fused_score"].as_f64(), Some(0.7));
        assert!(
            json.get("rerank_score")
                .is_some_and(serde_json::Value::is_null),
            "an unreranked hit carries rerank_score: null, not an absent key: {json}"
        );
    }

    /// Entity and statement ids are UUIDs, the form the entity and statement
    /// routes take them in.
    #[test]
    fn enrichment_maps_across_and_renders_its_ids_as_uuids() {
        let g = WireGraphEnrichment {
            entities: vec![WireEnrichedEntity {
                id: [0x11; 16],
                name: Some("Lina".to_string()),
                type_qname: "brain:Person".to_string(),
            }],
            statements: vec![WireEnrichedStatement {
                id: [0x22; 16],
                subject_name: Some("Lina".to_string()),
                predicate: "acme:owns".to_string(),
                object_label: Some("the cart".to_string()),
                object_entity_id: Some([0x33; 16]),
                confidence: 0.82,
                polarity: Polarity::Negative,
                event_at_unix_nanos: Some(99),
            }],
            relations: vec![WireEnrichedRelation {
                from_name: Some("Lina".to_string()),
                predicate: "brain:reports_to".to_string(),
                to_name: Some("Mira".to_string()),
                polarity: brain_db_sdk::wire::types::TracePolarity::Affirmed,
                modality: TraceModality::Habitual,
            }],
        };
        let dto = RecallGraphDto::from(g);
        assert_eq!(dto.relations[0].modality, Modality::Actual);
        assert_eq!(dto.relations[0].recurrence, Recurrence::Recurring);

        assert_eq!(dto.entities[0].id, "11111111-1111-1111-1111-111111111111");
        assert_eq!(dto.entities[0].type_qname, "brain:Person");
        assert_eq!(dto.statements[0].id, "22222222-2222-2222-2222-222222222222");
        // Entity-ness comes from the id, not the label: a literal whose text
        // equals an entity's name breaks a label-based guess.
        assert_eq!(
            dto.statements[0].object_entity_id.as_deref(),
            Some("33333333-3333-3333-3333-333333333333")
        );
        assert_eq!(dto.relations[0].to_name.as_deref(), Some("Mira"));
        let json = serde_json::to_value(&dto.statements[0]).expect("serialize");
        assert_eq!(json["polarity"], "negative");
    }

    /// A literal object carries no entity id, and the key is absent rather
    /// than null so `"object_entity_id" in s` is a usable test.
    #[test]
    fn a_literal_object_carries_no_entity_id() {
        let g = WireGraphEnrichment {
            entities: Vec::new(),
            statements: vec![WireEnrichedStatement {
                id: [0x44; 16],
                subject_name: Some("Lina".to_string()),
                predicate: "acme:status".to_string(),
                object_label: Some("Lina".to_string()),
                object_entity_id: None,
                confidence: 0.4,
                polarity: Polarity::Positive,
                event_at_unix_nanos: None,
            }],
            relations: Vec::new(),
        };
        let dto = RecallGraphDto::from(g);
        let json = serde_json::to_value(&dto.statements[0]).expect("serialize");
        assert!(json.get("object_entity_id").is_none(), "{json}");
        assert!(json.get("event_at_unix_nanos").is_none(), "{json}");
    }

    #[test]
    fn stage_artifact_maps_stages_and_renders_graph_ids_as_uuids() {
        let artifact = StageArtifactDto::from(EncodeStageArtifact {
            vector: vec![0.1, 0.2],
            record: Some(EncodeStageRecord {
                memory_id: 0,
                kind: 1,
                salience: 0.5,
                ingested_at: 1,
                created_at: None,
                vector_dim: 384,
                text_len: 5,
                lsn: 7,
            }),
            keyword_fields: vec![EncodeStageKeywordField {
                field: "text".into(),
                terms: vec!["hello".into()],
            }],
            graph: Some(EncodeStageGraph {
                nodes: vec![EncodeGraphNode {
                    id: [0x11; 16],
                    name: Some("Ada".into()),
                    kind: "entity".into(),
                    type_qname: "brain:Person".into(),
                }],
                edges: vec![EncodeGraphEdge {
                    source: [0x11; 16],
                    target: [0x22; 16],
                    predicate: "born_in".into(),
                    kind: "statement".into(),
                    confidence: 0.9,
                    event_at_unix_nanos: Some(123),
                    polarity: None,
                    modality: None,
                }],
            }),
            receipt: None,
        });
        assert_eq!(artifact.vector, vec![0.1, 0.2]);
        assert_eq!(artifact.record.as_ref().unwrap().vector_dim, 384);
        let graph = artifact.graph.unwrap();
        assert_eq!(graph.nodes[0].id, "11111111-1111-1111-1111-111111111111");
        assert_eq!(
            graph.edges[0].source,
            "11111111-1111-1111-1111-111111111111"
        );
        assert_eq!(
            graph.edges[0].target,
            "22222222-2222-2222-2222-222222222222"
        );
        assert_eq!(graph.edges[0].event_at_unix_nanos, Some(123));
    }
}

// --- Direct vector encode ---------------------------------------------------

/// `POST /v1/memories/vector` body — store a memory with a caller-supplied
/// embedding (`ENCODE_VECTOR_DIRECT`).
///
/// For callers that already embed with their own model and want Brain to skip
/// its embedder. `model_fingerprint` identifies that model: vectors from
/// different models are not comparable, so a recall that mixed them would
/// return nonsense ranked confidently. It is required for that reason.
#[derive(Debug, Deserialize)]
pub struct EncodeVectorBody {
    /// The text the vector was computed from. Stored as the memory's content.
    pub text: String,
    pub source_context: Option<SourceContextDto>,
    /// The embedding.
    pub vector: Vec<f32>,
    /// A 16-byte identifier for the model that produced it, lowercase hex
    /// (32 characters).
    pub model_fingerprint: String,
    /// Optional session ID as a canonical decimal string.
    #[serde(default)]
    pub session: Option<DecimalU64>,
    /// The memory's kind; `episodic` when omitted.
    #[serde(default)]
    pub kind: Option<MemoryKindDto>,
    /// A salience hint in `[0,1]`; Brain decides the final value.
    #[serde(default)]
    pub salience_hint: Option<f32>,
    /// Skip the write when an identical memory already exists — identical
    /// meaning the same text in the same session and space. Defaults to
    /// skipping it: this route carries a fresh request id per call, so the
    /// engine's idempotency cache cannot absorb a transport retry and content
    /// dedup is the only thing that keeps a retried write from storing a
    /// second copy. Send `false` to store the duplicate anyway.
    #[serde(default = "default_deduplicate")]
    pub deduplicate: bool,
    #[serde(flatten, deserialize_with = "reject_retired_source_fields")]
    _other: RemainingWriteFields,
}

const fn default_deduplicate() -> bool {
    true
}

impl EncodeVectorBody {
    /// Build the wire request.
    ///
    /// # Errors
    /// A malformed fingerprint or an unknown memory kind.
    pub fn to_request(self) -> Result<EncodeVectorDirectRequest, String> {
        let fp = hex_decode(&self.model_fingerprint)?;
        let model_fingerprint: [u8; 16] = fp
            .try_into()
            .map_err(|_| "model_fingerprint must be 16 bytes (32 hex characters)".to_string())?;
        let kind = MemoryKindWire::try_from(self.kind.unwrap_or(MemoryKindDto::Episodic))?;
        Ok(EncodeVectorDirectRequest {
            text: self.text,
            source_context: self.source_context.map(Into::into),
            vector: self.vector,
            model_fingerprint,
            session_id: self.session.map_or(0, DecimalU64::get),
            kind,
            salience_hint: self.salience_hint.unwrap_or(0.0),
            edges: Vec::new(),

            txn_id: None,
            deduplicate: self.deduplicate,
            act_as: None,
        })
    }
}

// --- Procedural materialisation ---------------------------------------------

/// `POST /v1/procedural/materialize` body — render the caller's directives
/// into a system prompt block (`MATERIALIZE_PROCEDURAL`).
///
/// This is the op that turns remembered preferences and directives into text
/// an agent can put in front of a model, which is otherwise something every
/// caller reimplements over `/v1/recall`.
#[derive(Debug, Default, Deserialize)]
pub struct MaterializeProceduralBody {
    /// Only directives from these sessions, given as canonical decimal strings.
    /// At most `MAX_SESSION_FILTER`
    /// (1024) of them — Brain refuses a longer list, so a caller wanting a
    /// wider read drops the filter rather than enumerating every session.
    #[serde(default)]
    pub sessions: Vec<DecimalU64>,
    /// How many to consider. `0` = the server default.
    #[serde(default)]
    pub top_k: u32,
    /// Drop anything below this confidence.
    #[serde(default)]
    pub min_confidence: f32,
    /// Only these directive categories.
    #[serde(default)]
    pub categories: Vec<String>,
}

impl MaterializeProceduralBody {
    /// Build the wire request. The space is the caller's own, so `space_id`
    /// is left zero for Brain to fill from `act_as`.
    ///
    /// # Errors
    /// A confidence floor outside `[0,1]`, or a session list past
    /// `MAX_SESSION_FILTER`.
    pub fn to_request(self) -> Result<MaterializeProceduralRequest, String> {
        if !(0.0..=1.0).contains(&self.min_confidence) {
            return Err("min_confidence must be between 0.0 and 1.0".into());
        }
        Ok(MaterializeProceduralRequest {
            space_id: [0u8; 16],
            session_filter: super::session_filter(
                self.sessions.into_iter().map(DecimalU64::get).collect(),
            )?,
            top_k: self.top_k,
            min_confidence: self.min_confidence,
            categories: self.categories,

            act_as: None,
        })
    }
}

/// `POST /v1/procedural/materialize` response.
#[derive(Debug, Serialize)]
pub struct MaterializeProceduralResponseDto {
    /// The rendered block, ready to put in a system prompt.
    pub system_block: String,
    /// The statements it was rendered from (UUIDs) — so a caller can show its
    /// work, or follow one back to the memory it came from.
    pub statement_ids: Vec<String>,
    /// How many candidates were considered before trimming.
    pub total_candidates: u32,
    /// Whether the block was cut short by the token budget, meaning some
    /// directives did not make it in.
    pub trimmed_by_budget: bool,
}

impl From<MaterializeProceduralResponse> for MaterializeProceduralResponseDto {
    fn from(r: MaterializeProceduralResponse) -> Self {
        Self {
            system_block: r.system_block,
            statement_ids: r.statement_ids.iter().map(uuid_string).collect(),
            total_candidates: r.total_candidates,
            trimmed_by_budget: r.trimmed_by_budget,
        }
    }
}

#[cfg(test)]
mod memory_extras_tests {
    use super::*;

    fn vector_body() -> EncodeVectorBody {
        EncodeVectorBody {
            text: "hello".into(),
            source_context: None,
            vector: vec![0.1, 0.2],
            model_fingerprint: "000102030405060708090a0b0c0d0e0f".into(),
            session: None,
            kind: None,
            salience_hint: None,
            deduplicate: false,
            _other: RemainingWriteFields,
        }
    }

    fn repeating_time(rule: Option<&str>) -> AssertionTimeView {
        AssertionTimeView {
            text: Some("on the first Monday of each month".into()),
            span: None,
            value: None,
            precision: TimePrecision::Unknown,
            zone: Zone::Floating,
            approximate: false,
            anchor: None,
            explanation: None,
            rule: rule.map(Into::into),
        }
    }

    #[test]
    fn a_repeating_time_names_its_rule_and_no_calendar_day() {
        let json = serde_json::to_value(AssertionTimeDto::from(repeating_time(Some(
            "FREQ=MONTHLY;BYDAY=1MO",
        ))))
        .unwrap();
        assert_eq!(json["rule"], "FREQ=MONTHLY;BYDAY=1MO");
        assert!(json["value"].is_null(), "{json}");
    }

    #[test]
    fn a_time_that_does_not_repeat_carries_no_rule() {
        let json = serde_json::to_value(AssertionTimeDto::from(repeating_time(None))).unwrap();
        assert!(json.get("rule").is_none(), "{json}");
    }

    #[test]
    fn encode_accepts_source_context_and_refuses_retired_time_fields() {
        let body: EncodeBody =
            serde_json::from_str(r#"{"text":"x","source_context":{"lang":"en-US"}}"#).unwrap();
        assert_eq!(body.source_context.unwrap().lang.as_deref(), Some("en-US"));
        for obsolete in [
            r#"{"text":"x","occurred_at_unix_nanos":7}"#,
            r#"{"text":"x","occurred_at":7}"#,
        ] {
            assert!(serde_json::from_str::<EncodeBody>(obsolete).is_err());
        }
    }

    /// The declared utterance reaches Brain field for field, and reads back
    /// in the same snake_case names.
    #[test]
    fn source_context_carries_the_declared_utterance() {
        let body: EncodeBody = serde_json::from_str(
            r#"{"text":"x","source_context":{"creator":"Ada","source_kind":"conversation_turn","creator_kind":"person","participants":["Ada","Sam"],"audience_group":"ops","on_behalf_of":"Lin","organization":"Acme"}}"#,
        )
        .unwrap();
        let source = SourceContext::from(body.source_context.unwrap());
        assert_eq!(source.source_kind, Some(SourceKindWire::ConversationTurn));
        assert_eq!(source.creator_kind, Some(AgentKindWire::Person));
        assert_eq!(
            source.participants,
            vec!["Ada".to_owned(), "Sam".to_owned()]
        );
        assert_eq!(source.audience_group.as_deref(), Some("ops"));
        assert_eq!(source.on_behalf_of.as_deref(), Some("Lin"));
        assert_eq!(source.organization.as_deref(), Some("Acme"));
        let json = serde_json::to_value(SourceContextDto::from(source)).unwrap();
        assert_eq!(json["source_kind"], "conversation_turn");
        assert_eq!(json["creator_kind"], "person");
        assert_eq!(json["participants"], serde_json::json!(["Ada", "Sam"]));
        assert_eq!(json["organization"], "Acme");
    }

    /// An undeclared utterance is absent from the read-back, not null.
    #[test]
    fn source_context_omits_an_undeclared_utterance() {
        let body: EncodeBody =
            serde_json::from_str(r#"{"text":"x","source_context":{"lang":"en"}}"#).unwrap();
        let json = serde_json::to_value(SourceContextDto::from(SourceContext::from(
            body.source_context.unwrap(),
        )))
        .unwrap();
        for field in [
            "source_kind",
            "creator_kind",
            "participants",
            "audience_group",
            "on_behalf_of",
            "organization",
        ] {
            assert!(json.get(field).is_none(), "{field}: {json}");
        }
    }

    /// A write names at most 64 participants, and only declared kinds.
    #[test]
    fn source_context_refuses_a_65th_participant_and_an_unknown_kind() {
        let names = |n: usize| {
            (0..n)
                .map(|i| format!("\"p{i}\""))
                .collect::<Vec<_>>()
                .join(",")
        };
        let body = |n: usize| {
            format!(
                r#"{{"text":"x","source_context":{{"participants":[{}]}}}}"#,
                names(n)
            )
        };
        assert!(serde_json::from_str::<EncodeBody>(&body(64)).is_ok());
        assert!(serde_json::from_str::<EncodeBody>(&body(65)).is_err());
        for refused in [
            r#"{"text":"x","source_context":{"source_kind":"chat"}}"#,
            r#"{"text":"x","source_context":{"creator_kind":"robot"}}"#,
        ] {
            assert!(
                serde_json::from_str::<EncodeBody>(refused).is_err(),
                "{refused}"
            );
        }
    }

    #[test]
    fn memory_writes_refuse_a_client_ingestion_clock() {
        for field in ["ingested_at", "created_at_unix_nanos"] {
            let clock = format!(r#""{field}":null"#);
            let encode = format!(r#"{{"text":"x",{clock}}}"#);
            let vector = format!(
                r#"{{"text":"x","vector":[0.1],"model_fingerprint":"000102030405060708090a0b0c0d0e0f",{clock}}}"#
            );
            let errors = [
                serde_json::from_str::<EncodeBody>(&encode).unwrap_err(),
                serde_json::from_str::<EncodeVectorBody>(&vector).unwrap_err(),
            ];
            for error in errors {
                assert!(error.to_string().contains(field), "{error}");
            }
        }
    }

    #[test]
    fn a_vector_encode_requires_the_model_that_produced_it() {
        let req = vector_body().to_request().unwrap();
        assert_eq!(req.model_fingerprint[15], 0x0f);
        assert_eq!(req.vector, vec![0.1, 0.2]);
        assert_eq!(req.kind, MemoryKindWire::Episodic, "0 is the default kind");

        // Vectors from different models are not comparable, so a recall that
        // mixed them would rank nonsense confidently. A wrong-length
        // fingerprint must not silently become a zero one.
        assert!(
            EncodeVectorBody {
                model_fingerprint: "00ff".into(),
                ..vector_body()
            }
            .to_request()
            .is_err()
        );
        assert!(
            EncodeVectorBody {
                model_fingerprint: "nothex".repeat(6),
                ..vector_body()
            }
            .to_request()
            .is_err()
        );
    }

    const VECTOR_FINGERPRINT: &str = "000102030405060708090a0b0c0d0e0f";

    #[test]
    fn a_vector_encode_that_omits_deduplicate_still_deduplicates() {
        // This route mints a fresh request id per call, so the engine's
        // idempotency cache cannot absorb a transport retry. An omitted
        // `deduplicate` must therefore still dedup, or a retried write stores
        // a second copy of the same memory.
        let omitted: EncodeVectorBody = serde_json::from_str(&format!(
            r#"{{"text":"x","vector":[0.1],"model_fingerprint":"{VECTOR_FINGERPRINT}"}}"#
        ))
        .unwrap();
        assert!(omitted.deduplicate);
        assert!(omitted.to_request().unwrap().deduplicate);
    }

    #[test]
    fn a_vector_encode_can_ask_for_the_duplicate_to_be_stored() {
        // An explicit `false` wins over the default: a caller that wants the
        // second copy gets it.
        let opted_out: EncodeVectorBody = serde_json::from_str(&format!(
            r#"{{"text":"x","vector":[0.1],"model_fingerprint":"{VECTOR_FINGERPRINT}","deduplicate":false}}"#
        ))
        .unwrap();
        assert!(!opted_out.deduplicate);
        assert!(!opted_out.to_request().unwrap().deduplicate);
    }

    #[test]
    fn a_vector_encode_forwards_native_values_and_rejects_unknown_kind() {
        assert_eq!(
            EncodeVectorBody {
                text: "  ".into(),
                ..vector_body()
            }
            .to_request()
            .unwrap()
            .text,
            "  "
        );
        assert_eq!(
            EncodeVectorBody {
                vector: vec![],
                ..vector_body()
            }
            .to_request()
            .unwrap()
            .vector,
            Vec::<f32>::new()
        );
        assert_eq!(
            EncodeVectorBody {
                salience_hint: Some(2.0),
                ..vector_body()
            }
            .to_request()
            .unwrap()
            .salience_hint,
            2.0
        );
        assert!(
            EncodeVectorBody {
                kind: Some(MemoryKindDto::Unknown),
                ..vector_body()
            }
            .to_request()
            .is_err(),
            "`unknown` is not a request kind"
        );
    }

    #[test]
    fn materialize_defaults_to_no_filters() {
        let req = MaterializeProceduralBody::default().to_request().unwrap();
        assert!(
            req.session_filter.is_none(),
            "an empty list is no filter, not a filter matching nothing"
        );
        assert_eq!(req.categories, Vec::<String>::new());
        assert_eq!(req.space_id, [0u8; 16], "the space comes from act_as");
    }

    #[test]
    fn materialize_carries_filters_and_guards_confidence() {
        let req = MaterializeProceduralBody {
            sessions: vec![1_u64.into(), 2_u64.into()],
            top_k: 5,
            min_confidence: 0.4,
            categories: vec!["tone".into()],
        }
        .to_request()
        .unwrap();
        assert_eq!(req.session_filter.unwrap(), vec![1, 2]);
        assert_eq!(req.top_k, 5);
        assert_eq!(req.categories, vec!["tone".to_string()]);

        assert!(
            MaterializeProceduralBody {
                min_confidence: 1.5,
                ..MaterializeProceduralBody::default()
            }
            .to_request()
            .is_err()
        );
    }

    #[test]
    fn a_materialize_session_filter_past_the_cap_is_refused_here() {
        use super::super::MAX_SESSION_FILTER;

        let req = MaterializeProceduralBody {
            sessions: vec![1_u64.into(); MAX_SESSION_FILTER],
            ..MaterializeProceduralBody::default()
        }
        .to_request()
        .expect("a list at the cap is accepted");
        assert_eq!(req.session_filter.unwrap().len(), MAX_SESSION_FILTER);

        let err = MaterializeProceduralBody {
            sessions: vec![1_u64.into(); MAX_SESSION_FILTER + 1],
            ..MaterializeProceduralBody::default()
        }
        .to_request()
        .expect_err("past the cap Brain answers InvalidArgument; name it here");
        assert!(err.contains("1024"), "names the cap: {err}");
    }

    #[test]
    fn a_trimmed_block_says_so() {
        let dto = MaterializeProceduralResponseDto::from(MaterializeProceduralResponse {
            system_block: "Be terse.".into(),
            statement_ids: vec![[1u8; 16]],
            total_candidates: 9,
            trimmed_by_budget: true,
        });
        // Without this a caller assumes the block is complete and silently
        // drops directives it never learned about.
        assert!(dto.trimmed_by_budget);
        assert_eq!(dto.total_candidates, 9);
        assert_eq!(dto.statement_ids.len(), 1);
        assert!(dto.statement_ids[0].contains('-'));
    }
}

#[cfg(test)]
mod recall_trace_tests {
    use super::RecallResponseDto;
    use crate::port::space_names::SpaceNames;
    use brain_db_sdk::wire::envelope::ServerRequestId;
    use brain_db_sdk::wire::types::{
        AnswerShapeWire, MultihopRecallTrace, RankedItemKindWire, RecallRelevanceWire,
        RecallResponseFrame, RecallTrace, RecallTraceAdmission, RecallTraceAssembly,
        RecallTraceCosineScale, RecallTraceCoverageDecision, RecallTraceCoverageRow,
        RecallTraceDisposition, RecallTraceDropReason, RecallTraceDroppedId, RecallTraceEmbed,
        RecallTraceFilterChain, RecallTraceGap, RecallTraceHitEvidence, RecallTraceHydration,
        RecallTraceHydrationOutcome, RecallTraceIdentity, RecallTraceLane, RecallTraceOverlay,
        RecallTraceRanks, RecallTraceRelevance, RecallTraceResolution,
        RecallTraceResolutionOutcome, RecallTraceSlot, RecallTraceSlotEntity,
        RecallTraceSlotResolution, ShapeDispositionWire, TraceCitation, TraceEvidenceId,
        TraceSection, TraceSpan,
    };
    use serde_json::{Value, json};

    fn frame_with_trace() -> RecallResponseFrame {
        RecallResponseFrame {
            shape: AnswerShapeWire::Passages,
            shape_disposition: ShapeDispositionWire::NotDeclared,
            empty_reason: None,
            emptied_by_state: None,
            cell: None,
            claims: Vec::new(),
            claims_next_cursor: Vec::new(),
            event_result: None,
            checked_answer: None,
            evidence_complete: true,
            sets: brain_db_sdk::wire::types::Sets::default(),
            paths: brain_db_sdk::wire::types::Paths::default(),
            relevance: brain_db_sdk::wire::types::RecallRelevanceWire::Unjudged,
            premise: None,
            memories: Vec::new(),
            is_final: true,
            cumulative_count: 0,
            estimated_remaining: Some(0),
            settled_through_lsn: 0,
            accepted_write_lsn: 0,
            degraded: None,
            trace: Some(Box::new(RecallTrace {
                occurrence: brain_db_sdk::wire::types::RecallTraceOccurrence::default(),
                diagnostics: super::RecallTraceDiagnostics::default(),
                walk: None,
                retrievers: Vec::new(),
                space_reads: Vec::new(),
                filter_chain: RecallTraceFilterChain {
                    before: 11,
                    after_salience: 10,
                    after_type: 10,
                    after_temporal: 10,
                    after_confidence: 10,
                    after_tombstone: 10,
                    after_supersession: 5,
                    after_as_of: 5,
                    after_summary: 4,
                    after_limit: 4,
                    dropped_by_salience: vec![RecallTraceDroppedId {
                        kind: RankedItemKindWire::Memory,
                        id: 3,
                    }],
                    dropped_by_type: Vec::new(),
                    dropped_by_temporal: Vec::new(),
                    dropped_by_confidence: Vec::new(),
                    dropped_by_tombstone: Vec::new(),
                    dropped_by_supersession: Vec::new(),
                    dropped_by_as_of: Vec::new(),
                    dropped_by_summary: vec![RecallTraceDroppedId {
                        kind: RankedItemKindWire::Memory,
                        id: 5,
                    }],
                    dropped_by_limit: Vec::new(),
                },
                rerank: None,
                total_latency_ms: 1.5,
                plan_micros: None,
                plan_stats_micros: None,
                bind_micros: None,
                fusion: None,
                assembly: RecallTraceAssembly {
                    graph_only: Vec::new(),
                    statement_sourced: Vec::new(),
                    projector_dropped: Vec::new(),
                    order_into_resolution: vec![7, 9],
                },
                resolution: RecallTraceResolution {
                    outcome: RecallTraceResolutionOutcome::NotDeclared,
                    gaps: vec![RecallTraceGap {
                        item: RecallTraceDroppedId {
                            kind: RankedItemKindWire::Memory,
                            id: 9,
                        },
                        reason: Some(RecallTraceDropReason::Budget),
                    }],
                },
                embed: RecallTraceEmbed {
                    cue_latency_ms: 1.25,
                    query_latency_ms: 0.0,
                    query_reused_cue: false,
                    query_hedge_fired: true,
                    query_hedge_won: true,
                    semantic_unavailable: false,
                },
            })),
        }
    }

    fn recall_body(frame: RecallResponseFrame) -> Value {
        let dto = RecallResponseDto::from_frames(
            vec![frame],
            &SpaceNames::own([0; 16], "own".into()),
            true,
        );
        serde_json::to_value(dto).expect("serialize recall response")
    }

    #[test]
    fn the_http_trace_preserves_the_relevance_verdict_scales_and_ranked_hits() {
        let mut frame = frame_with_trace();
        frame.relevance = RecallRelevanceWire::NoMatch;
        frame.trace.as_mut().expect("trace").diagnostics.relevance = Some(RecallTraceRelevance {
            verdict: RecallRelevanceWire::NoMatch,
            memory_scale: Some(RecallTraceCosineScale {
                answering: 7,
                other: 13,
                floor: Some(0.75),
            }),
            question_scale: Some(RecallTraceCosineScale {
                answering: 5,
                other: 11,
                floor: None,
            }),
            statement_scale: Some(RecallTraceCosineScale {
                answering: 9,
                other: 17,
                floor: Some(0.5),
            }),
            hits: vec![
                RecallTraceHitEvidence {
                    memory_id: u128::MAX,
                    cosine: Some(0.5),
                    memory: Some(0.125),
                    question_cosine: Some(0.25),
                    question: Some(0.125),
                    statement_cosine: Some(-0.25),
                    statement: Some(0.0),
                    terms: Some(0.0),
                    structured: false,
                    confidence: 0.125,
                },
                RecallTraceHitEvidence {
                    memory_id: 7,
                    confidence: 0.25,
                    ..Default::default()
                },
            ],
        });

        let body = recall_body(frame);
        assert_eq!(body["relevance"], "no_match");
        assert_eq!(body["memories"], json!([]));
        assert_eq!(
            body["trace"]["diagnostics"]["relevance"],
            json!({
                "verdict": "no_match",
                "memory_scale": {"answering": 7, "other": 13, "floor": 0.75},
                "question_scale": {"answering": 5, "other": 11, "floor": null},
                "statement_scale": {"answering": 9, "other": 17, "floor": 0.5},
                "hits": [{
                    "memory_id": "340282366920938463463374607431768211455",
                    "cosine": 0.5, "memory": 0.125, "question_cosine": 0.25, "question": 0.125,
                    "statement_cosine": -0.25, "statement": 0.0, "terms": 0.0,
                    "structured": false, "confidence": 0.125
                }, {
                    "memory_id": "7",
                    "cosine": null, "memory": null, "question_cosine": null, "question": null,
                    "statement_cosine": null, "statement": null, "terms": null,
                    "structured": false, "confidence": 0.25
                }]
            }),
        );
        assert!(body["trace"]["diagnostics"].get("multihop").is_none());
    }

    fn multihop_trace_with_wide_memory_ids() -> MultihopRecallTrace {
        fn section<T>(row: T) -> TraceSection<T> {
            TraceSection {
                observed: 2,
                rows: vec![row],
                truncated: true,
            }
        }

        let memory = u128::MAX;
        let anchor = memory - 1;
        MultihopRecallTrace {
            identity: RecallTraceIdentity {
                build_id: "revision".into(),
                query_id: ServerRequestId(1),
                namespace_id: [2; 16],
                space_id: [3; 16],
                generation_id: [4; 16],
                records_frontier: 12,
                overlay: Some(RecallTraceOverlay {
                    transaction_id: [5; 16],
                    frontier: 14,
                }),
            },
            slots: Some(section(RecallTraceSlot::Subject {
                operand: 0,
                direction: None,
                resolution: RecallTraceSlotResolution::Resolved {
                    value: RecallTraceSlotEntity([6; 16]),
                },
            })),
            clauses: None,
            lanes: None,
            dispositions: Some(section(RecallTraceDisposition {
                lane: RecallTraceLane::Hype,
                admission: RecallTraceAdmission::Admitted,
                count: 1,
                source_memory_id: Some(memory),
                document_id: None,
                document_kind: None,
                evidence: Some(TraceEvidenceId::Memory(anchor)),
            })),
            ranks: Some(section(RecallTraceRanks {
                memory_id: memory,
                backend: None,
                lane: None,
                raw_rank: None,
                fused_rank: Some(2),
                weighted_rank: Some(1),
            })),
            coverage: Some(section(RecallTraceCoverageRow {
                memory_id: memory,
                window_anchor_id: anchor,
                decision: RecallTraceCoverageDecision::AddsEvidence,
                new_evidence: Some(section(TraceEvidenceId::Memory(memory))),
            })),
            hydration: Some(section(RecallTraceHydration {
                window_anchor_id: anchor,
                outcome: RecallTraceHydrationOutcome::Returned,
                tokens_used: 15,
                witnesses: Some(section(TraceCitation {
                    memory_id: memory,
                    span: TraceSpan::new(1, 7).expect("nonempty span"),
                })),
            })),
        }
    }

    #[test]
    fn the_http_trace_uses_decimal_memory_ids_throughout_multihop_diagnostics() {
        let mut frame = frame_with_trace();
        frame.trace.as_mut().expect("trace").diagnostics.multihop =
            Some(multihop_trace_with_wide_memory_ids());
        let body = recall_body(frame);
        let diagnostics = &body["trace"]["diagnostics"];
        let multihop = &diagnostics["multihop"];
        assert!(diagnostics.get("relevance").is_none());
        assert!(multihop.get("clauses").is_none());
        assert!(multihop.get("lanes").is_none());
        let memory = "340282366920938463463374607431768211455";
        let anchor = "340282366920938463463374607431768211454";
        assert_eq!(
            multihop["identity"],
            json!({
                "build_id": "revision",
                "query_id": "00000000000000000000000000000001",
                "namespace_id": "02020202-0202-0202-0202-020202020202",
                "space_id": "03030303-0303-0303-0303-030303030303",
                "generation_id": "04040404-0404-0404-0404-040404040404",
                "records_frontier": 12,
                "overlay": {"transaction_id": "05050505-0505-0505-0505-050505050505", "frontier": 14}
            })
        );
        assert_eq!(
            multihop["slots"]["rows"][0],
            json!({
                "kind": "subject", "operand": 0,
                "resolution": {"status": "resolved", "value": "06060606-0606-0606-0606-060606060606"}
            })
        );
        assert_eq!(
            multihop["ranks"],
            json!({
                "observed": 2, "truncated": true,
                "rows": [{"memory_id": memory, "fused_rank": 2, "weighted_rank": 1}]
            })
        );
        assert_eq!(
            multihop["dispositions"]["rows"][0],
            json!({
                "lane": "hype", "admission": {"status": "admitted"}, "count": 1,
                "source_memory_id": memory, "evidence": {"memory": anchor}
            })
        );
        assert_eq!(multihop["coverage"]["rows"][0]["memory_id"], memory);
        assert_eq!(multihop["coverage"]["rows"][0]["window_anchor_id"], anchor);
        assert_eq!(
            multihop["coverage"]["rows"][0]["new_evidence"]["rows"],
            json!([{"memory": memory}])
        );
        assert_eq!(multihop["hydration"]["rows"][0]["window_anchor_id"], anchor);
        assert_eq!(
            multihop["hydration"]["rows"][0]["witnesses"]["rows"],
            json!([{"memory_id": memory, "span": {"start": 1, "end": 7}}])
        );
    }

    #[test]
    fn the_http_trace_omits_absent_relevance_and_multihop_diagnostics() {
        let body = recall_body(frame_with_trace());
        let diagnostics = body["trace"]["diagnostics"]
            .as_object()
            .expect("diagnostics");
        assert!(!diagnostics.contains_key("relevance"));
        assert!(!diagnostics.contains_key("multihop"));
    }

    #[test]
    fn no_trace_on_the_frames_means_nothing_to_serialize() {
        let mut frame = frame_with_trace();
        frame.trace = None;
        assert!(
            RecallResponseDto::from_frames(
                vec![frame],
                &SpaceNames::own([0; 16], "own".into()),
                true
            )
            .trace
            .is_none()
        );
    }

    /// Ids in the trace are strings in their kind's spelling and enums are
    /// names: a memory id decimal, a statement id a UUID, no number lists.
    #[test]
    fn the_trace_renders_names_and_string_ids() {
        let dto = RecallResponseDto::from_frames(
            vec![frame_with_trace()],
            &SpaceNames::own([0; 16], "own".into()),
            true,
        );
        let json = serde_json::to_value(dto.trace.expect("trace")).expect("serialize");
        assert_eq!(json["resolution"]["outcome"], "not_declared");
        assert_eq!(json["resolution"]["gaps"][0]["item"]["kind"], "memory");
        assert_eq!(json["resolution"]["gaps"][0]["item"]["id"], "9");
        assert_eq!(json["resolution"]["gaps"][0]["reason"], "budget");
        assert_eq!(
            json["assembly"]["order_into_resolution"],
            serde_json::json!(["7", "9"])
        );
        assert_eq!(json["embed"]["query_hedge_fired"], true);
        assert_eq!(json["embed"]["query_hedge_won"], true);
        assert_eq!(json["filter_chain"]["after_salience"], 10);
        assert_eq!(json["filter_chain"]["after_summary"], 4);
        assert_eq!(
            json["filter_chain"]["dropped_by_salience"],
            serde_json::json!([{"kind": "memory", "id": "3"}])
        );
        assert_eq!(
            json["filter_chain"]["dropped_by_summary"],
            serde_json::json!([{"kind": "memory", "id": "5"}])
        );
    }

    /// A recall read without the semantic lane says so on the trace; a whole
    /// read reports `false`.
    #[test]
    fn the_trace_reports_whether_the_semantic_lane_was_unavailable() {
        for unavailable in [true, false] {
            let mut frame = frame_with_trace();
            if let Some(trace) = frame.trace.as_mut() {
                trace.embed.semantic_unavailable = unavailable;
            }
            let dto = RecallResponseDto::from_frames(
                vec![frame],
                &SpaceNames::own([0; 16], "own".into()),
                true,
            );
            let json = serde_json::to_value(dto.trace.expect("trace")).expect("serialize");
            assert_eq!(json["embed"]["semantic_unavailable"], unavailable);
        }
    }

    /// A hedge that never fired still reports both flags, as `false`.
    #[test]
    fn an_unfired_hedge_reports_false() {
        let mut frame = frame_with_trace();
        if let Some(trace) = frame.trace.as_mut() {
            trace.embed.query_hedge_fired = false;
            trace.embed.query_hedge_won = false;
        }
        let dto = RecallResponseDto::from_frames(
            vec![frame],
            &SpaceNames::own([0; 16], "own".into()),
            true,
        );
        let json = serde_json::to_value(dto.trace.expect("trace")).expect("serialize");
        assert_eq!(json["embed"]["query_hedge_fired"], false);
        assert_eq!(json["embed"]["query_hedge_won"], false);
    }

    /// Brain's storage id for a space read never reaches the caller: the
    /// request's own space carries its public id, a space the edge cannot
    /// name carries `null`.
    #[test]
    fn a_space_read_is_named_by_its_public_id_or_null() {
        use brain_db_sdk::wire::types::{
            RecallTraceCoverage, RecallTraceReadStrategy, RecallTraceSpaceRead,
        };
        let read = |space: [u8; 16]| RecallTraceSpaceRead {
            space,
            tip: None,
            coverage: RecallTraceCoverage::Unavailable,
            strategy: RecallTraceReadStrategy::SharedHnsw,
            frames_opened: None,
            rows_visited: None,
            rows_scored: Some(3),
            rows_dropped_dead: None,
            hits: 1,
            latency_micros: 10,
            planned: None,
            disk_ivf: None,
        };
        let mut frame = frame_with_trace();
        if let Some(trace) = frame.trace.as_mut() {
            trace.space_reads = vec![read([1; 16]), read([2; 16])];
        }
        let dto = RecallResponseDto::from_frames(
            vec![frame],
            &SpaceNames::own([1; 16], "01a26973-210a-7882-a14e-813ac74189d1".into()),
            true,
        );
        let json = serde_json::to_value(dto.trace.expect("trace")).expect("serialize");
        let reads = &json["space_reads"];
        assert_eq!(reads[0]["space_id"], "01a26973-210a-7882-a14e-813ac74189d1");
        assert_eq!(reads[0]["coverage"], "unavailable");
        assert_eq!(reads[0]["strategy"], "shared_hnsw");
        assert!(reads[1]["space_id"].is_null());
        assert!(reads[0].get("space").is_none());
        assert!(reads[0]["rows_visited"].is_null());
        assert!(reads[0]["planned"].is_null());
    }

    /// A planned space read carries the rows it visited and the access path
    /// the plan chose, every plan field by name, unknown values as `null`.
    #[test]
    fn a_planned_space_read_carries_its_path_regime_and_rows_visited() {
        use brain_db_sdk::wire::types::{
            RecallTraceCoverage, RecallTraceReadStrategy, RecallTraceSpaceRead,
            RecallTraceVectorPath, RecallTraceVectorPlan, RecallTraceVectorRegime,
        };
        let read = |path: RecallTraceVectorPath,
                    regime: RecallTraceVectorRegime,
                    strategy: RecallTraceReadStrategy,
                    ef: Option<u32>| RecallTraceSpaceRead {
            space: [1; 16],
            tip: None,
            coverage: RecallTraceCoverage::Covered,
            strategy,
            frames_opened: Some(2),
            rows_visited: Some(300),
            rows_scored: Some(300),
            rows_dropped_dead: Some(0),
            hits: 5,
            latency_micros: 4100,
            planned: Some(RecallTraceVectorPlan {
                path,
                regime,
                ef,
                rows: Some(300),
                estimate_micros: Some(9000),
                share_micros: None,
                index_wanted: true,
            }),
            disk_ivf: None,
        };
        let mut frame = frame_with_trace();
        if let Some(trace) = frame.trace.as_mut() {
            trace.space_reads = vec![
                read(
                    RecallTraceVectorPath::ExactBounded,
                    RecallTraceVectorRegime::OverMatches,
                    RecallTraceReadStrategy::Rescore,
                    None,
                ),
                read(
                    RecallTraceVectorPath::Ann,
                    RecallTraceVectorRegime::Deepened,
                    RecallTraceReadStrategy::ResidentHnsw,
                    Some(64),
                ),
                read(
                    RecallTraceVectorPath::Exact,
                    RecallTraceVectorRegime::ScanFiltered,
                    RecallTraceReadStrategy::Rescore,
                    None,
                ),
                read(
                    RecallTraceVectorPath::Ivf,
                    RecallTraceVectorRegime::Unfiltered,
                    RecallTraceReadStrategy::Rescore,
                    None,
                ),
            ];
        }
        let dto = RecallResponseDto::from_frames(
            vec![frame],
            &SpaceNames::own([1; 16], "own".into()),
            true,
        );
        let json = serde_json::to_value(dto.trace.expect("trace")).expect("serialize");
        let reads = &json["space_reads"];
        for read in reads.as_array().expect("space reads") {
            assert!(read.get("disk_ivf").is_none(), "{read}");
        }
        assert_eq!(reads[0]["rows_visited"], 300);
        assert_eq!(
            reads[0]["planned"],
            serde_json::json!({
                "path": "exact_bounded",
                "regime": "over_matches",
                "ef": null,
                "rows": 300,
                "estimate_micros": 9000,
                "share_micros": null,
                "index_wanted": true,
            })
        );
        assert_eq!(reads[1]["planned"]["path"], "ann");
        assert_eq!(reads[1]["planned"]["ef"], 64);
        assert_eq!(reads[1]["planned"]["regime"], "deepened");
        assert_eq!(reads[2]["planned"]["path"], "exact");
        assert_eq!(reads[2]["planned"]["regime"], "scan_filtered");
        assert_eq!(reads[3]["planned"]["path"], "ivf");
        assert_eq!(
            reads[3]["planned"].get("ef"),
            Some(&serde_json::Value::Null)
        );
    }

    #[test]
    fn disk_ivf_work_preserves_cache_temperature_erasure_and_completion() {
        use brain_db_sdk::wire::types::{
            RecallTraceCoverage, RecallTraceDiskIvf, RecallTraceIvfCacheTemperature,
            RecallTraceReadStrategy, RecallTraceSpaceRead,
        };
        for (cache_temperature, label, complete, lists_read, cache_hits) in [
            (RecallTraceIvfCacheTemperature::Cold, "cold", true, 4, 0),
            (RecallTraceIvfCacheTemperature::Mixed, "mixed", false, 3, 1),
            (RecallTraceIvfCacheTemperature::Warm, "warm", true, 4, 4),
        ] {
            let mut frame = frame_with_trace();
            frame.trace.as_mut().expect("trace").space_reads = vec![RecallTraceSpaceRead {
                space: [0; 16],
                tip: None,
                coverage: RecallTraceCoverage::Covered,
                strategy: RecallTraceReadStrategy::DiskIvf,
                frames_opened: None,
                rows_visited: Some(9),
                rows_scored: Some(7),
                rows_dropped_dead: None,
                hits: 2,
                latency_micros: 40,
                planned: None,
                disk_ivf: Some(RecallTraceDiskIvf {
                    planned_lists: 4,
                    lists_read,
                    chunks_opened: 5,
                    chunks_erased: 6,
                    codes_scored: 20,
                    rows_opened: 7,
                    rows_reranked: 9,
                    bytes_read: u64::MAX,
                    cache_hits,
                    cache_temperature,
                    io_wait_us: 12,
                    hop_us: 13,
                    complete,
                }),
            }];
            let body = recall_body(frame);
            assert_eq!(
                body["trace"]["space_reads"][0]["disk_ivf"],
                json!({
                    "planned_lists": 4,
                    "lists_read": lists_read,
                    "chunks_opened": 5,
                    "chunks_erased": 6,
                    "codes_scored": 20,
                    "rows_opened": 7,
                    "rows_reranked": 9,
                    "bytes_read": u64::MAX,
                    "cache_hits": cache_hits,
                    "cache_temperature": label,
                    "io_wait_us": 12,
                    "hop_us": 13,
                    "complete": complete,
                }),
            );
        }
        assert_eq!(
            serde_json::to_value(super::IvfCacheTemperatureDto::from(
                RecallTraceIvfCacheTemperature::Unobserved,
            ))
            .expect("serialize cache temperature"),
            "unobserved",
        );
    }
}

#[cfg(test)]
mod path_evidence_tests {
    use super::*;
    use brain_db_sdk::wire::types::{AssertionId, AssertionTimeBounds, GenericRelationSlot};
    use serde_json::json;

    fn role(slot: GenericRelationSlot, name: Option<&str>) -> RelationRole {
        RelationRole {
            slot,
            name: name.map(Into::into),
        }
    }

    fn stated(anchor: AssertionTimeAnchor) -> ProjectedAssertionTime {
        ProjectedAssertionTime::Stated {
            axis: AssertionTimeAxis::Valid,
            bounds: AssertionTimeBounds {
                start: AssertionTimeBound::Known(TimePoint::Instant(1_700_000_000_000_000_000)),
                end: AssertionTimeBound::Open,
            },
            precision: TimePrecision::Day,
            approximate: true,
            anchor,
        }
    }

    fn edge(evidence: PathEdgeEvidenceWire) -> serde_json::Value {
        let wire: PathEdgeWire = serde_json::from_value(json!({
            "evidence": serde_json::to_value(evidence).unwrap(),
            "relation": {"label": "works_at", "class": "declared"},
            "direction": "forward",
            "from": {"id": vec![1_u8; 16], "name": "Ada", "kind": "person"},
            "to": {"literal": {"text": "Northside Clinic"}},
            "memories": [{"memory_id": 170, "quote": "Ada works at Northside"}]
        }))
        .expect("path edge fixture");
        serde_json::to_value(RecallPathEdgeDto::new(wire, true)).unwrap()
    }

    /// A claim edge names its statement by UUID under `evidence`, with no
    /// other evidence field.
    #[test]
    fn a_claim_edge_names_its_statement() {
        let json = edge(PathEdgeEvidenceWire::Claim {
            statement_id: [0x33; 16],
        });
        assert_eq!(
            json["evidence"],
            json!({"type": "claim", "statement_id": "33333333-3333-3333-3333-333333333333"})
        );
        assert!(json.get("statement").is_none(), "{json}");
        assert_eq!(json["memories"][0]["memory_id"], "170");
    }

    /// An assertion-relation edge carries its relation UUID, the roles of
    /// both ends and the assertion's stated interval.
    #[test]
    fn an_assertion_relation_edge_carries_its_roles_and_time() {
        let json = edge(PathEdgeEvidenceWire::AssertionRelation(Box::new(
            AssertionPathEdgeWire {
                relation_id: [0x44; 16],
                from_role: role(GenericRelationSlot::Subject, None),
                to_role: role(GenericRelationSlot::Qualifier, Some("employer")),
                time: stated(AssertionTimeAnchor::SourceCreated(Some(
                    TimePoint::Instant(-5),
                ))),
            },
        )));
        assert_eq!(
            json["evidence"],
            json!({
                "type": "assertion_relation",
                "relation_id": "44444444-4444-4444-4444-444444444444",
                "from_role": {"slot": "subject"},
                "to_role": {"slot": "qualifier", "name": "employer"},
                "time": {
                    "state": "stated",
                    "axis": "valid",
                    "start": {"known": {"instant": "1700000000000000000"}},
                    "end": "open",
                    "precision": "day",
                    "approximate": true,
                    "anchor": {"type": "source_created", "at": {"instant": "-5"}}
                }
            })
        );
    }

    /// Every anchor and the unknown time reach the response under their own
    /// names, a civil point with its fields and an absent point as null.
    #[test]
    fn every_projected_time_and_anchor_has_its_own_shape() {
        let civil = CivilDateTime {
            year: 2024,
            month: 2,
            day: 29,
            hour: 9,
            minute: 30,
            second: 0,
            nanosecond: 0,
        };
        for (anchor, expected) in [
            (AssertionTimeAnchor::Absolute, json!({"type": "absolute"})),
            (
                AssertionTimeAnchor::SourceCreated(None),
                json!({"type": "source_created", "at": null}),
            ),
            (
                AssertionTimeAnchor::SourceRecorded(Some(TimePoint::Civil(civil))),
                json!({"type": "source_recorded", "at": {"civil": {
                    "year": 2024, "month": 2, "day": 29, "hour": 9,
                    "minute": 30, "second": 0, "nanosecond": 0
                }}}),
            ),
            (
                AssertionTimeAnchor::Assertion {
                    ordinal: 3,
                    relation: AnchorRelation::Until,
                },
                json!({"type": "assertion", "ordinal": 3, "relation": "until"}),
            ),
        ] {
            let json =
                serde_json::to_value(ProjectedAssertionTimeDto::from(stated(anchor))).unwrap();
            assert_eq!(json["anchor"], expected);
        }
        for (axis, name) in [
            (AssertionTimeAxis::Occurred, "occurred"),
            (AssertionTimeAxis::Valid, "valid"),
            (AssertionTimeAxis::Recorded, "recorded"),
        ] {
            assert_eq!(
                serde_json::to_value(ProjectedAssertionTimeDto::from(
                    ProjectedAssertionTime::Unknown { axis }
                ))
                .unwrap(),
                json!({"state": "unknown", "axis": name})
            );
        }
    }

    fn claim(assertion_times: serde_json::Value) -> serde_json::Value {
        let mut wire = json!({
            "holder": null,
            "subject_text": "Ada",
            "relation": {"label": "works_at", "class": "declared"},
            "value": {"literal": {"text": "Northside Clinic"}},
            "polarity": "positive", "modality": "actual", "kind": "state",
            "event_at_unix_nanos": null, "currency": "current",
            "sources": {"count": 1, "first": [{"memory_id": 170, "session_ordinal": null}]}
        });
        if !assertion_times.is_null() {
            wire["assertion_times"] = assertion_times;
        }
        let claim: HitClaim = serde_json::from_value(wire).expect("hit claim fixture");
        serde_json::to_value(RecallHitClaimDto::from(claim)).unwrap()
    }

    /// A claim lists the cited time of each supporting assertion; a claim
    /// whose supporting assertions were not projected lists none.
    #[test]
    fn a_claim_lists_the_cited_times_of_its_supporting_assertions() {
        let cited = CitedAssertionTime {
            assertion_id: AssertionId {
                memory_id: 170 << 16,
                generation: 2,
                ordinal: 1,
            },
            citation: Span { start: 4, end: 21 },
            time: ProjectedAssertionTime::Unknown {
                axis: AssertionTimeAxis::Occurred,
            },
            recorded_at_unix_nanos: 1_700_000_000_000_000_001,
        };
        let json = claim(json!([serde_json::to_value(cited).unwrap()]));
        assert_eq!(
            json["assertion_times"],
            json!([{
                "assertion_id": {
                    "memory_id": (170_u64 << 16).to_string(),
                    "generation": "2",
                    "ordinal": 1
                },
                "citation": {"start": 4, "end": 21},
                "time": {"state": "unknown", "axis": "occurred"},
                "recorded_at_unix_nanos": 1_700_000_000_000_000_001_u64
            }])
        );
        assert_eq!(claim(serde_json::Value::Null)["assertion_times"], json!([]));
    }
}
