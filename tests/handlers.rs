//! Handler happy-path tests driven end to end through the real axum router and
//! a real Brain wire client, against an in-process **mock Brain** TCP server.
//!
//! `tests/ports.rs` proves every route consults the resolver (with a *rejecting*
//! resolver, so no route ever reaches Brain). This file is the complementary
//! half: an **accepting** resolver, a pool pointed at a mock Brain that does the
//! HELLO/WELCOME/AUTH/AUTH_OK handshake and answers each op frame with a canned
//! response, so a request runs all the way through
//! `resolve -> client_for -> <verb> -> DTO` and back out as JSON. Each test
//! asserts both the HTTP status and the response body.
//!
//! The mock is deliberately minimal — a single dispatcher over the ops these
//! tests exercise. Ops it is never sent (e.g. LINK, TRAVERSE) are simply not in
//! the match; adding a route to this file means adding its op to `dispatch`.

use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use axum::body::Body;
use axum::http::{HeaderMap, Request, StatusCode};
use tokio::net::{TcpListener, TcpStream};
use tower::ServiceExt;

use brain_db_sdk::transport::{read_frame, write_frame};
use brain_db_sdk::wire::cbor::{from_cbor_bytes, from_cbor_prefix, to_cbor_bytes};
use brain_db_sdk::wire::envelope::{
    Receipt, ReceiptOutcome, RequestEnvelope, ResponseEnvelope, ServerRequestId,
};
use brain_db_sdk::wire::frame::{FLAG_EOS, Frame};
use brain_db_sdk::wire::opcode::Opcode;
use brain_db_sdk::wire::types::{
    ActAs, AssertionId, AuthOkPayload, AuthPayload, Capabilities, CreatedAt, EdgeDirectionWire,
    EdgeKindWire, EncodeRequest, EncodeResponse, EncodeStageArtifact, EntityCreateRequest,
    EntityCreateResponse, EntityGetResponse, EntityListItem, EntityListResponseFrame,
    EntityResolveResponse, EntityView, ErrorCategoryWire, ErrorCodeWire, ErrorDetails,
    ErrorResponse, EvidenceRefWire, ForgetMode, ForgetRequest, ForgetResponse, GenericRelationSlot,
    GetCapabilitiesResponse, GraphEdge, GraphEdgeKindWire, GraphFetchResponseFrame, GraphNode,
    GraphNodeKindWire, HelloPayload, InferenceKind, InferenceStep, Known, LinkResponse,
    MatchedQuestion, MatchedQuestionSourceWire, MemoryEdgeWire, MemoryGetRequest,
    MemoryGetResponse, MemoryHistoryActorKind, MemoryHistoryEntry, MemoryHistoryKind,
    MemoryHistoryRequest, MemoryHistoryResponse, MemoryInspectRequest, MemoryInspectResponse,
    MemoryKindWire, MemoryLifecycleReason, MemoryLifecycleWire, MemoryListDirWire, MemoryListItem,
    MemoryListPipelineWire, MemoryListRequest, MemoryListResponseFrame, MemoryListSortWire,
    MemoryListStateWire, MemoryListTotalWire, MemoryPipelineCauseWire, MemoryPipelineDetailWire,
    MemoryPipelineStageRecordWire, MemoryPipelineStageStateWire, MemoryPipelineStageWire,
    MemoryPipelineWire, MemoryRelatedGroup, MemoryRelatedGroupKind, MemoryRelatedItem,
    MemoryRelatedRequest, MemoryRelatedResponse, MemoryResult, MemoryRowCounts, MemorySimilarItem,
    MemorySimilarRequest, MemorySimilarResponse, MemorySourceWire, MemorySupersedeRequest,
    MemorySupersedeResponse, Modality, OpenRelationLabel, PingRequest, PlanResponseFrame,
    PlanStatus, PlanStep, Polarity, PongResponse, ReasonResponseFrame, ReasonStatus, RecallRequest,
    RecallResponseFrame, RecallTimeWindowWire, Recurrence, ReextractOutcome, ReextractRequest,
    ReextractResponse, RelationCreateRequest, RelationEvidence, RelationGetResponse,
    RelationIdentity, RelationListFromResponseFrame, RelationListToResponseFrame, RelationRole,
    RelationSource, RelationSupersedeRequest, RelationTraverseResponseFrame, RelationView,
    ResolutionOutcomeWire, RestoreOutcome, RestoreRequest, RestoreResponse, RetrieverNameWire,
    SchemaGetResponse, SchemaRederivationState, SchemaRederivationStatus, SchemaReplaceRequest,
    SchemaReplaceResponse, SchemaScope, SchemaUploadRequest, SchemaUploadResponse,
    SchemaValidateRequest, SchemaValidateResponse, SchemaValidationErrorWire, ServerFeatures,
    SessionCreateResponse, SessionDeleteResponse, SessionGetRequest, SessionListResponse,
    SessionView, SourceContext, SpaceCreateResponse, SpaceDeleteResponse, SpaceListResponse,
    SpacePermissions, SpaceView, StatementCreateRequest, StatementCreateResponse,
    StatementGetResponse, StatementKindWire, StatementListResponseFrame, StatementObjectWire,
    StatementValueWire, StatementView, TimePoint, TimePrecision, TransitionKind, TraversalPathWire,
    TraversalStepWire, UnlinkResponse, WelcomePayload, Zone,
};
use brain_db_sdk::wire::types::{
    ClientRequestId, Count, ExtractionMode, LifecycleFailureCause, LifecycleStage,
    MemoryKindCounts, SpaceCounts, SpaceStateRequest, SpaceStateResponse, SpaceStatusFailure,
    SpaceStatusResponse, StoreClassBytes, UnknownReason,
};
use serde_json::json;

use brain_edge::port::{CredentialResolver, ResolvedCredential};
use brain_edge::{ApiError, EdgeConfig, EdgeState};

// --- test doubles ----------------------------------------------------------

/// A resolver that always accepts, standing in for the gateway's API-key path.
#[derive(Debug)]
struct AcceptingResolver;

#[async_trait::async_trait]
impl CredentialResolver for AcceptingResolver {
    async fn resolve(&self, _headers: &HeaderMap) -> Result<ResolvedCredential, ApiError> {
        Ok(ResolvedCredential {
            credential: "test-key".into(),
            tenant: Some("acme/prod".into()),
            act_as: None,
            key_space: None,
        })
    }
}

/// A resolver that delegates, as the hosted gateway does: namespace, space and
/// grant come from the credential it knows, the subject from the request.
#[derive(Debug)]
struct DelegatingResolver;

#[async_trait::async_trait]
impl CredentialResolver for DelegatingResolver {
    async fn resolve(&self, headers: &HeaderMap) -> Result<ResolvedCredential, ApiError> {
        let subject = brain_edge::port::subject_from_headers(headers)?;
        Ok(ResolvedCredential {
            credential: "service-principal".into(),
            tenant: Some("acme/prod".into()),
            act_as: Some(ActAs {
                namespace: "acme".into(),
                space: "support-bot".into(),
                subject,
                grant: 0,
            }),
            key_space: None,
        })
    }
}

/// A delegating resolver whose deployment names the space by a slug as well,
/// as the hosted gateway does.
#[derive(Debug)]
struct SluggedResolver;

#[async_trait::async_trait]
impl CredentialResolver for SluggedResolver {
    async fn resolve(&self, _headers: &HeaderMap) -> Result<ResolvedCredential, ApiError> {
        Ok(ResolvedCredential {
            credential: "service-principal".into(),
            tenant: Some("acme/prod".into()),
            act_as: Some(ActAs {
                namespace: "acme".into(),
                space: NAMED_KEY_SPACE.into(),
                subject: String::new(),
                grant: 0,
            }),
            key_space: None,
        })
    }

    async fn space_slug(&self, _ident: &ResolvedCredential) -> Result<Option<String>, ApiError> {
        Ok(Some("notes".into()))
    }
}

// --- the mock Brain server -------------------------------------------------

/// A 16-byte id filled with `seed`, for readable assertions.
fn seeded_wire_id(seed: u8) -> [u8; 16] {
    [seed; 16]
}

const SOURCE_CIVIL: brain_db_sdk::wire::types::CivilDateTime =
    brain_db_sdk::wire::types::CivilDateTime {
        year: 2022,
        month: 11,
        day: 11,
        hour: 0,
        minute: 6,
        second: 0,
        nanosecond: 0,
    };
const SOURCE_MINUTE: CreatedAt = CreatedAt {
    value: TimePoint::Civil(SOURCE_CIVIL),
    precision: TimePrecision::Minute,
    zone: Some(Zone::Floating),
};
const INSPECT_MEMORY_ID: u128 = u128::MAX << 16;
const EMPTY_INSPECT_MEMORY_ID: u128 = INSPECT_MEMORY_ID - (1 << 16);
const UNRESOLVED_MEMORY_ID: u128 = EMPTY_INSPECT_MEMORY_ID - (1 << 16);
const CAPPED_INSPECT_MEMORY_ID: u128 = UNRESOLVED_MEMORY_ID - (1 << 16);
/// A traced inspection whose engine reply names an admission drop reason
/// outside the closed set.
const UNKNOWN_DROP_REASON_MEMORY_ID: u128 = CAPPED_INSPECT_MEMORY_ID - (1 << 16);
const DERIVATION_GENERATION: u64 = 9_007_199_254_740_993;
const ASSERTION_INGESTED_AT: u64 = 9_007_199_254_740_995;
const SCHEMA_GENERATION: [u8; 32] = [0xab; 32];
const ASSERTION_UTTERANCE: &str = "Checked 5 racks Tuesday; rechecked 2 racks Thursday.";

/// A recall cue the mock Brain answers without the semantic lane.
const SEMANTIC_UNAVAILABLE_CUE: &str = "while the embedder is down";
const DISK_IVF_TRACE_CUE: &str = "disk probe interrupted by its time share";

fn source_minute_json() -> serde_json::Value {
    json!({"value": {"civil": SOURCE_CIVIL}, "precision": "minute", "zone": "floating"})
}

fn inspection_source() -> SourceContext {
    use brain_db_sdk::wire::types::{Attachment, Audience, Source};

    SourceContext {
        created_at: Some(SOURCE_MINUTE),
        creator: Some("Ada".into()),
        submitter: Some("Lin".into()),
        audience: vec![Audience {
            agent: "Sam".into(),
            primary: true,
        }],
        source: Some(Source {
            id: Some("shift-23".into()),
            title: Some("Shift log".into()),
            part_of: Some("operations".into()),
        }),
        attachments: vec![Attachment {
            text: "Rack photo".into(),
            media_type: "image/jpeg".into(),
        }],
        lang: Some("en".into()),
        region: Some("US".into()),
        segments: Vec::new(),
        source_kind: None,
        creator_kind: None,
        participants: Vec::new(),
        audience_group: None,
        on_behalf_of: None,
        organization: None,
    }
}

fn inspection_source_json() -> serde_json::Value {
    json!({
        "created_at": source_minute_json(),
        "creator": "Ada",
        "submitter": "Lin",
        "audience": [{"agent": "Sam", "primary": true}],
        "source": {"id": "shift-23", "title": "Shift log", "part_of": "operations"},
        "attachments": [{"text": "Rack photo", "media_type": "image/jpeg"}],
        "lang": "en",
        "region": "US"
    })
}

fn sample_entity_view() -> EntityView {
    EntityView {
        entity_id: seeded_wire_id(0x07),
        entity_type_id: 1,
        kind: Some("person".into()),
        canonical_name: Some("Alice".into()),
        normalized_name: Some("alice".into()),
        aliases: vec!["A.".into()],
        attributes_blob: Vec::new(),
        mention_count: 3,
        created_at_unix_nanos: Some(1),
        updated_at_unix_nanos: Some(2),
        merged_into: [0; 16],
        embedding_version: 1,
        flags: 0,
    }
}

/// The time one supporting assertion states: "occurred" from 1000000001,
/// ending around 1000000002, positioned after assertion 2 of its derivation,
/// cited at bytes 0..12 of memory `memory_id`.
fn cited_assertion_time(
    memory_id: u128,
    ordinal: u32,
) -> brain_db_sdk::wire::types::CitedAssertionTime {
    serde_json::from_value(json!({
        "assertion_id": {"memory_id": memory_id, "generation": 1, "ordinal": ordinal},
        "citation": {"start": 0, "end": 12},
        "time": {"stated": {
            "axis": "occurred",
            "bounds": {
                "start": {"known": {"Instant": 1_000_000_001_u64}},
                "end": {"uncertain": {"Instant": 1_000_000_002_u64}}
            },
            "precision": "Second",
            "approximate": false,
            "anchor": {"assertion": {"ordinal": 2, "relation": "after"}}
        }},
        "recorded_at_unix_nanos": 5
    }))
    .expect("cited assertion time fixture")
}

/// `cited_assertion_time` as every read renders it.
fn cited_assertion_time_json(memory_id: u128, ordinal: u32) -> serde_json::Value {
    json!({
        "assertion_id": {"memory_id": memory_id.to_string(), "generation": "1", "ordinal": ordinal},
        "citation": {"start": 0, "end": 12},
        "time": {
            "state": "stated",
            "axis": "occurred",
            "start": {"known": {"instant": "1000000001"}},
            "end": {"uncertain": {"instant": "1000000002"}},
            "precision": "second",
            "approximate": false,
            "anchor": {"type": "assertion", "ordinal": 2, "relation": "after"}
        },
        "recorded_at_unix_nanos": 5
    })
}

fn declared_relation_identity() -> RelationIdentity {
    RelationIdentity {
        relation_id: seeded_wire_id(0x10),
        relation_type: "tenant:knows".into(),
        open_label: None,
        symmetric: false,
        evidence: RelationEvidence {
            count: 1,
            sources: vec![RelationSource {
                memory_id: INSPECT_MEMORY_ID,
                assertion_id: None,
            }],
            assertion_times: Vec::new(),
        },
    }
}

fn open_relation_identity() -> RelationIdentity {
    RelationIdentity {
        relation_id: seeded_wire_id(0x2f),
        relation_type: "brain:related_to".into(),
        open_label: Some(OpenRelationLabel {
            text: "worked alongside".into(),
            definition: "collaborated with on assigned work".into(),
            role: None,
            source_role: None,
            predicate: None,
        }),
        symmetric: false,
        evidence: RelationEvidence {
            count: 1,
            sources: vec![RelationSource {
                memory_id: INSPECT_MEMORY_ID,
                assertion_id: None,
            }],
            assertion_times: Vec::new(),
        },
    }
}

/// "Leah works there with Tom": a co-participant relation projected from an
/// assertion, symmetric, evidenced by two memories.
fn projected_relation_identity() -> RelationIdentity {
    RelationIdentity {
        relation_id: seeded_wire_id(0x2e),
        relation_type: "brain:related_to".into(),
        open_label: Some(OpenRelationLabel {
            text: "works there with".into(),
            definition: "collaborate with on assigned work".into(),
            role: Some(RelationRole {
                slot: GenericRelationSlot::Participant,
                name: None,
            }),
            source_role: Some(RelationRole {
                slot: GenericRelationSlot::Subject,
                name: None,
            }),
            predicate: Some(17),
        }),
        symmetric: true,
        evidence: RelationEvidence {
            count: 2,
            sources: vec![
                RelationSource {
                    memory_id: INSPECT_MEMORY_ID,
                    assertion_id: Some(AssertionId {
                        memory_id: INSPECT_MEMORY_ID,
                        generation: DERIVATION_GENERATION,
                        ordinal: 1,
                    }),
                },
                RelationSource {
                    memory_id: 9u128 << 16,
                    assertion_id: Some(AssertionId {
                        memory_id: 9 << 16,
                        generation: 1,
                        ordinal: 0,
                    }),
                },
            ],
            assertion_times: vec![cited_assertion_time(9 << 16, 0)],
        },
    }
}

fn relation_view(identity: RelationIdentity) -> RelationView {
    RelationView {
        chain_root: identity.relation_id,
        identity,
        from_entity: seeded_wire_id(0x11),
        to_entity: seeded_wire_id(0x12),
        from_caption: brain_db_sdk::wire::types::EntityCaptionWire {
            name: Some("Ada Lovelace".into()),
            kind: Some("person".into()),
        },
        to_caption: brain_db_sdk::wire::types::EntityCaptionWire::default(),
        polarity: Polarity::Negative,
        modality: Modality::Scheduled,
        recurrence: Recurrence::Single,
        properties_blob: Vec::new(),
        extractor_id: 0,
        extracted_at_unix_nanos: 1,
        confidence: 0.9,
        valid_from_unix_nanos: 0,
        valid_to_unix_nanos: 0,
        version: 1,
        superseded_by: [0; 16],
        supersedes: [0; 16],
        tombstoned: false,
        tombstoned_at_unix_nanos: 0,
    }
}

fn sample_relation_view() -> RelationView {
    relation_view(declared_relation_identity())
}

fn sample_memory_result(tag: u8, text: &str) -> MemoryResult {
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

fn sample_statement_view() -> StatementView {
    StatementView {
        statement_id: seeded_wire_id(0x20),
        kind: StatementKindWire::Fact,
        subject: seeded_wire_id(0x21),
        subject_pending_audit_id: [0; 16],
        predicate: "brain:works_at".into(),
        object: StatementObjectWire::Value(StatementValueWire::Text("Acme".into())),
        subject_caption: brain_db_sdk::wire::types::EntityCaptionWire {
            name: Some("Ada Lovelace".into()),
            kind: Some("person".into()),
        },
        object_caption: brain_db_sdk::wire::types::EntityCaptionWire::default(),
        polarity: brain_db_sdk::wire::types::Polarity::Negative,
        confidence: 0.95,
        evidence: EvidenceRefWire::Inline(Vec::new()),
        extractor_id: 0,
        extracted_at_unix_nanos: 1,
        schema_version: 1,
        valid_from_unix_nanos: Some(10),
        valid_to_unix_nanos: None,
        event_at_unix_nanos: Some(5),
        assertion_times: vec![cited_assertion_time(INSPECT_MEMORY_ID, 1)],
        event_time: None,
        version: 1,
        superseded_by: [0; 16],
        supersedes: [0; 16],
        chain_root: seeded_wire_id(0x20),
        tombstoned: false,
        tombstoned_at_unix_nanos: 0,
        tombstone_reason: 0,
        flags: 0,
        is_stateful: false,
        state: brain_db_sdk::wire::types::ClaimStateWire::Current,
    }
}

fn sample_traversal_step() -> TraversalStepWire {
    TraversalStepWire {
        identity: open_relation_identity(),
        from: seeded_wire_id(0x31),
        to: seeded_wire_id(0x32),
        direction: brain_db_sdk::wire::types::StepDirectionWire::Forward,
        polarity: Polarity::Positive,
        modality: Modality::Actual,
        recurrence: Recurrence::Recurring,
        depth: 1,
    }
}

const WIDE_SESSION_ID: u64 = 9_007_199_254_740_993;
const WIDE_SESSION_DECIMAL: &str = "9007199254740993";

fn sample_memory_list_item(
    lifecycle: MemoryLifecycleWire,
    pipeline: MemoryPipelineWire,
) -> MemoryListItem {
    MemoryListItem {
        memory_id: u128::MAX,
        space_id: [0; 16],
        session_id: WIDE_SESSION_ID,
        session_ordinal: Some(4),
        speaker: Some("Grace Hopper".into()),
        text: "row".into(),
        kind: 1,
        lifecycle,
        ingested_at: 10,
        created_at: None,
        salience_now: 0.5,
        salience_initial: 0.75,
        counts: Known::Exact {
            value: MemoryRowCounts {
                statements: 1,
                entities: 2,
                people: 1,
                relations: 3,
                links_in: 4,
                links_out: 5,
            },
        },
        pipeline,
        source: None,
    }
}

fn sample_plan_step(step_index: u32, text: &str, transition_kind: TransitionKind) -> PlanStep {
    PlanStep {
        step_index,
        memory_id: u128::from(step_index) + 1,
        text: text.into(),
        transition_kind,
        confidence: 0.9,
        estimated_distance_to_goal: 1.0,
    }
}

fn sample_inference_step(step_index: u32, claim: &str) -> InferenceStep {
    InferenceStep {
        step_index,
        claim: claim.into(),
        supporting_memories: vec![1, 2],
        contradicting_memories: vec![],
        confidence: 0.8,
        inference_kind: InferenceKind::CausalExplanation,
    }
}

fn request_body(frame: &Frame) -> &[u8] {
    let (_, consumed) =
        from_cbor_prefix::<RequestEnvelope>(&frame.payload).expect("decode request envelope");
    &frame.payload[consumed..]
}

fn answered_payload(op: u16, sid: u32, outcome: ReceiptOutcome, body: &[u8]) -> Vec<u8> {
    let server_request_id = ServerRequestId(u128::from(sid));
    let envelope = ResponseEnvelope {
        server_request_id,
        receipt: Receipt {
            op,
            namespace: Some([0x11; 16]),
            space: Some([0x22; 16]),
            server_request_id,
            replayed: false,
            stages_us: [(11, 4)].into(),
            total_us: 4,
            memories_read: None,
            memories_written: (op == Opcode::EncodeReq.as_u16() && outcome == ReceiptOutcome::Ok)
                .then_some(1),
            rows_scanned: None,
            bytes_read: None,
            bytes_written: None,
            provider_calls: None,
            embed_tokens: None,
            cache_hits: None,
            cache_misses: None,
            provider_usage: Vec::new(),
            schema_version: None,
            schema_decl: None,
            outcome,
        },
        trace_id: None,
    };
    let mut payload = to_cbor_bytes(&envelope);
    payload.extend_from_slice(body);
    payload
}

async fn send_refusal(sock: &mut TcpStream, request: &Frame, body: &[u8]) {
    let error: RawErrorResponse = from_cbor_bytes(body).expect("decode mock error");
    let outcome = if error.category == ErrorCategoryWire::Internal as u8 {
        ReceiptOutcome::Failed { code: error.code }
    } else {
        ReceiptOutcome::Refused { code: error.code }
    };
    let payload = answered_payload(request.opcode, request.stream_id, outcome, body);
    let frame = Frame::new(Opcode::Error.as_u16(), FLAG_EOS, request.stream_id, payload);
    write_frame(sock, &frame).await.expect("write error frame");
}

async fn send_frame<T: serde::Serialize + Sync>(
    sock: &mut TcpStream,
    op: Opcode,
    sid: u32,
    payload: &T,
) {
    send_stream_frame(sock, op, sid, payload, true).await;
}

/// Send one frame of a streamed response, setting the EOS flag only on the
/// final frame. Used by the multi-frame reads to prove the client flattens
/// across frames and stops at EOS.
async fn send_stream_frame<T: serde::Serialize + Sync>(
    sock: &mut TcpStream,
    op: Opcode,
    sid: u32,
    payload: &T,
    is_final: bool,
) {
    let flags = if is_final { FLAG_EOS } else { 0 };
    let body = to_cbor_bytes(payload);
    let payload = match op {
        Opcode::Welcome | Opcode::AuthOk | Opcode::Pong => body,
        _ => answered_payload(op.as_u16() & !0x80, sid, ReceiptOutcome::Ok, &body),
    };
    let frame = Frame::new(op.as_u16(), flags, sid, payload);
    write_frame(sock, &frame).await.expect("write frame");
}

/// Every ENCODE request the mock decoded off the wire.
///
/// What a test asserting on delegation needs is what actually reached Brain,
/// not what the handler meant to send.
type EncodeLog = Arc<Mutex<Vec<EncodeRequest>>>;

/// Every RECALL request the mock decoded off the wire.
type RecallLog = Arc<Mutex<Vec<RecallRequest>>>;

/// Run the handshake, then dispatch every op frame until the socket closes.
async fn serve(sock: TcpStream) {
    serve_logging(sock, None, None).await;
}

/// As [`serve`], recording each ENCODE request into `log` when one is given.
async fn serve_logging(mut sock: TcpStream, log: Option<EncodeLog>, recall_log: Option<RecallLog>) {
    let mut buf = Vec::new();
    if !handshake(&mut sock, &mut buf).await {
        return;
    }

    // Dispatch loop: one canned reply per op, keyed by opcode. The client
    // closes with BYE on drop, at which point the read errors and we return.
    while let Ok(f) = read_frame(&mut sock, &mut buf).await {
        if let Some(log) = log.as_ref() {
            if f.opcode == Opcode::EncodeReq.as_u16() {
                let req: EncodeRequest = from_cbor_bytes(request_body(&f)).expect("decode encode");
                log.lock().expect("encode log").push(req);
            }
        }
        if let Some(log) = recall_log.as_ref() {
            if f.opcode == Opcode::RecallReq.as_u16() {
                let req: RecallRequest = from_cbor_bytes(request_body(&f)).expect("decode recall");
                log.lock().expect("recall log").push(req);
            }
        }
        dispatch(&mut sock, &f).await;
        if f.opcode == Opcode::Bye.as_u16() {
            break;
        }
    }
}

/// The storage id every mock connection authenticates into: a key bound by id.
const MOCK_KEY_SPACE_ID: [u8; 16] = {
    let mut s = [0u8; 16];
    s[0] = 0x11;
    s[15] = 0x2a;
    s
};

/// The HELLO/WELCOME/AUTH/AUTH_OK exchange. `false` when the client said BYE
/// instead of authenticating.
async fn handshake(sock: &mut TcpStream, buf: &mut Vec<u8>) -> bool {
    handshake_into(sock, buf, MOCK_KEY_SPACE_ID, None).await
}

/// [`handshake`], authenticating the connection into `space_id`, which the
/// key binds by `space_name` when it has one.
async fn handshake_into(
    sock: &mut TcpStream,
    buf: &mut Vec<u8>,
    space_id: [u8; 16],
    space_name: Option<&str>,
) -> bool {
    let hello_frame = read_frame(sock, buf).await.expect("hello");
    let hello: HelloPayload = from_cbor_bytes(&hello_frame.payload).expect("decode hello");
    assert_eq!(hello.protocol_version, 1);
    let welcome = WelcomePayload {
        server_id: "mock-brain".into(),
        connection_id: [0xAB; 16],
        capabilities: hello.capabilities,
        server_features: ServerFeatures {
            max_payload_size: 1 << 20,
            max_concurrent_streams: 64,
            idle_timeout_seconds: 300,
            auth_methods: vec![],
        },
    };
    send_frame(sock, Opcode::Welcome, 0, &welcome).await;

    let auth_frame = read_frame(sock, buf).await.expect("auth");
    if auth_frame.opcode == Opcode::Bye.as_u16() {
        return false;
    }
    let _auth: AuthPayload = from_cbor_bytes(&auth_frame.payload).expect("decode auth");
    let auth_ok = AuthOkPayload {
        // whoami surfaces these handshake fields directly (no wire op).
        space_id,
        space_name: space_name.map(Into::into),
        bound_shard_id: 0,
        permissions: SpacePermissions {
            can_act_as: false,
            can_encode: true,
            can_recall: true,
            can_plan: true,
            can_reason: true,
            can_forget: true,
            can_admin: false,
            can_resolve: false,
        },
        namespace: "acme".into(),
        server_time_unix_nanos: 1,
    };
    send_frame(sock, Opcode::AuthOk, 0, &auth_ok).await;
    true
}

/// What a scripted mock Brain does with the op frames it is sent.
#[derive(Clone, Default)]
struct Script {
    /// The CBOR ERROR payload that answers every op, in place of its canned
    /// reply. Held encoded so a test can send a category no build knows.
    refusal: Option<Vec<u8>>,
    /// Every op frame received, in arrival order.
    frames: Arc<Mutex<Vec<Frame>>>,
    /// Whether this Brain already holds the caller's space: the first
    /// SPACE_CREATE creates it, every later one is an idempotent replay.
    provisioned: Arc<AtomicBool>,
    restored: Arc<AtomicBool>,
    reextract: Option<ReextractResponse>,
    detail_source: Option<MemorySourceWire>,
    subscription: Option<SettlementFeed>,
    credential: Option<brain_db_sdk::wire::types::LlmCredentialView>,
    verification: Option<brain_db_sdk::wire::types::VerifyOutcome>,
    space_status: Option<SpaceStatusResponse>,
    space_state: Option<SpaceStateResponse>,
}

#[derive(Clone, Copy)]
enum SettlementFeed {
    Finite,
    Idle,
    /// An edge event whose kind tag is outside the engine contract, then a
    /// journal frame the edge must never reach.
    UnrecognisedEdge,
}

impl Script {
    fn refusing(payload: &impl serde::Serialize) -> Self {
        Self {
            refusal: Some(to_cbor_bytes(payload)),
            ..Self::default()
        }
    }

    /// The opcodes of every op frame received, BYE excluded.
    fn opcodes(&self) -> Vec<u16> {
        self.frames()
            .iter()
            .map(|f| f.opcode)
            .filter(|op| *op != Opcode::Bye.as_u16())
            .collect()
    }

    /// Every op frame received for the routes under test: the SPACE_LIST the
    /// edge sends once per credential to learn its key's space is left out.
    fn frames(&self) -> Vec<Frame> {
        self.frames
            .lock()
            .expect("frame log")
            .iter()
            .filter(|f| f.opcode != Opcode::SpaceListReq.as_u16())
            .cloned()
            .collect()
    }
}

/// RESTORE restores the memory the first time and reports it already active
/// on every later request.
async fn reply_to_restore(sock: &mut TcpStream, f: &Frame, restored: &AtomicBool) {
    let request: RestoreRequest = from_cbor_bytes(request_body(f)).expect("decode restore");
    let outcome = if restored.swap(true, Ordering::SeqCst) {
        RestoreOutcome::AlreadyActive
    } else {
        RestoreOutcome::Restored
    };
    send_frame(
        sock,
        Opcode::RestoreResp,
        f.stream_id,
        &RestoreResponse {
            memory_id: request.memory_id,
            outcome,
        },
    )
    .await;
}

/// As [`serve`], answering per `script`; ops the script does not decide get
/// the canned dispatcher's reply.
async fn serve_scripted(mut sock: TcpStream, script: Script) {
    let mut buf = Vec::new();
    if !handshake(&mut sock, &mut buf).await {
        return;
    }
    while let Ok(f) = read_frame(&mut sock, &mut buf).await {
        script.frames.lock().expect("frame log").push(f.clone());
        if f.opcode == Opcode::Bye.as_u16() {
            break;
        }
        if let Some(payload) = script.refusal.as_ref() {
            send_refusal(&mut sock, &f, payload).await;
        } else if f.opcode == Opcode::RestoreReq.as_u16() {
            reply_to_restore(&mut sock, &f, &script.restored).await;
        } else if let Some(response) = script
            .reextract
            .as_ref()
            .filter(|_| f.opcode == Opcode::ReextractReq.as_u16())
        {
            send_frame(&mut sock, Opcode::ReextractResp, f.stream_id, response).await;
        } else if f.opcode == Opcode::MemoryGetReq.as_u16() {
            dispatch_memory_detail(&mut sock, &f, script.detail_source.clone()).await;
        } else if let Some(feed) = script.subscription.filter(|_| {
            f.opcode == Opcode::SubscribeReq.as_u16() || f.opcode == Opcode::UnsubscribeReq.as_u16()
        }) {
            reply_to_settlement_feed(&mut sock, &f, feed).await;
        } else if f.opcode == Opcode::LlmCredentialGetReq.as_u16() {
            send_frame(
                &mut sock,
                Opcode::LlmCredentialGetResp,
                f.stream_id,
                &brain_db_sdk::wire::types::LlmCredentialGetResponse {
                    credential: script.credential.clone(),
                },
            )
            .await;
        } else if let Some(outcome) = script
            .verification
            .filter(|_| f.opcode == Opcode::LlmCredentialVerifyReq.as_u16())
        {
            send_frame(
                &mut sock,
                Opcode::LlmCredentialVerifyResp,
                f.stream_id,
                &brain_db_sdk::wire::types::LlmCredentialVerifyResponse {
                    outcome,
                    provider: "openai".into(),
                    model: "test-model".into(),
                    detail: Some("upstream fixture detail".into()),
                },
            )
            .await;
        } else if let Some(snapshot) = script
            .space_state
            .as_ref()
            .filter(|_| f.opcode == Opcode::SpaceStateReq.as_u16())
        {
            send_frame(&mut sock, Opcode::SpaceStateResp, f.stream_id, snapshot).await;
        } else if f.opcode == Opcode::SpaceStatusReq.as_u16() {
            let status = script
                .space_status
                .clone()
                .unwrap_or_else(settlement_snapshot);
            let payload = answered_payload(
                f.opcode,
                f.stream_id,
                ReceiptOutcome::Ok,
                &to_cbor_bytes(&status),
            );
            let reply = Frame::new(
                Opcode::SpaceStatusResp.as_u16(),
                FLAG_EOS,
                f.stream_id,
                payload,
            );
            write_frame(&mut sock, &reply).await.expect("write status");
        } else if f.opcode == Opcode::SpaceCreateReq.as_u16() {
            let created = !script.provisioned.swap(true, Ordering::SeqCst);
            send_frame(
                &mut sock,
                Opcode::SpaceCreateResp,
                f.stream_id,
                &space_create_response(created),
            )
            .await;
        } else {
            dispatch(&mut sock, &f).await;
        }
    }
}

/// Echo a credential PUT back as stored, with a fixed fingerprint and time.
async fn answer_credential_put(sock: &mut TcpStream, f: &Frame, sid: u32) {
    use brain_db_sdk::wire::types::{LlmCredentialPutRequest, LlmCredentialPutResponse};

    let request: LlmCredentialPutRequest =
        from_cbor_bytes(request_body(f)).expect("credential PUT request");
    send_frame(
        sock,
        Opcode::LlmCredentialPutResp,
        sid,
        &LlmCredentialPutResponse {
            kind: request.kind,
            provider: request.provider,
            model: request.model,
            base_url: request.base_url,
            fingerprint: "…-key".into(),
            created_at_unix_nanos: 7_999_999_999,
            replaced: request.api_key.is_none(),
        },
    )
    .await;
}

fn statement_recall_hit() -> MemoryResult {
    MemoryResult {
        attachments: Vec::new(),
        speaker: Some("Ada".into()),
        similarity_score: 0.0,
        fused_score: 0.0635,
        rerank_score: Some(4.25),
        contributing_retrievers: vec![RetrieverNameWire::Statement],
        matched_question: Some(MatchedQuestion {
            ordinal: 2,
            source: MatchedQuestionSourceWire::Hyde,
            text: "How do I enable dark mode?".into(),
            answer_range: brain_db_sdk::wire::types::InspectTextRangeWire { start: 0, end: 9 },
        }),
        claims: sample_hit_claims(),
        exchange: vec![brain_db_sdk::wire::types::ExchangeMember {
            attachments: Vec::new(),
            memory_id: 170,
            text: "first hit".into(),
            created_at: None,
            promoted_assertion: None,
            ingested_at: 1,
            speaker: Some("Ada".into()),
            matched: true,
        }],
        session_id: WIDE_SESSION_ID,
        ..sample_memory_result(0xAA, "first hit")
    }
}

/// Two claims in Brain's native shape: Ada's dog, a resolved entity under a
/// one-valued property with the cited time of its supporting assertion; and
/// a denied literal with no resolved holder and no projected assertion,
/// cited by four memories of which three are listed.
fn sample_hit_claims() -> brain_db_sdk::wire::types::HitClaims {
    serde_json::from_value(json!([
        {
            "holder": {"id": vec![17_u8; 16], "name": "Ada", "kind": "person"},
            "subject_text": "Ada",
            "relation": {"label": "pet", "class": {"property": "one"}},
            "value": {"entity": {
                "entity": {"id": vec![34_u8; 16], "name": "Rex", "kind": null},
                "classes": ["dog"]
            }},
            "polarity": "positive", "modality": "actual", "kind": "state",
            "event_at_unix_nanos": 1_000_000_001_u64,
            "assertion_times": [{
                "assertion_id": {"memory_id": 170_u64 << 16, "generation": 1, "ordinal": 0},
                "citation": {"start": 0, "end": 12},
                "time": {"stated": {
                    "axis": "occurred",
                    "bounds": {
                        "start": {"known": {"Instant": 1_000_000_001_u64}},
                        "end": {"uncertain": {"Instant": 1_000_000_002_u64}}
                    },
                    "precision": "Second",
                    "approximate": false,
                    "anchor": {"assertion": {"ordinal": 2, "relation": "after"}}
                }},
                "recorded_at_unix_nanos": 5
            }],
            "currency": "current",
            "sources": {"count": 1, "first": [{"memory_id": 170, "session_ordinal": 4}]}
        },
        {
            "holder": null,
            "subject_text": "Dark mode",
            "relation": {"label": "reduces", "class": "sense"},
            "value": {"literal": {"text": "glare"}},
            "polarity": "negative", "modality": "possible", "kind": "event",
            "event_at_unix_nanos": null, "currency": "superseded",
            "sources": {"count": 4, "first": [
                {"memory_id": 170, "session_ordinal": null},
                {"memory_id": 171, "session_ordinal": null},
                {"memory_id": 172, "session_ordinal": 2}
            ]}
        }
    ]))
    .expect("hit claims fixture")
}

/// One budget-truncated set in Brain's native shape: Ada's pets, two found
/// and one listed, with one dated occurrence its quote cites.
fn sample_sets() -> brain_db_sdk::wire::types::Sets {
    serde_json::from_value(json!([{
        "holder": {"id": vec![17_u8; 16], "name": "Ada", "kind": "person"},
        "spans": [{
            "readings": [{"label": "pet", "kind": "relation"}],
            "relaxed": false
        }],
        "members": [{
            "claim": {
                "holder": {"id": vec![17_u8; 16], "name": "Ada", "kind": "person"},
                "subject_text": "Ada",
                "relation": {"label": "pet", "class": "holding"},
                "value": {"quantity": {"value": "2.5", "high": "3", "unit": "kg"}},
                "polarity": "positive", "modality": "actual", "kind": "state",
                "event_at_unix_nanos": null, "currency": "ended",
                "sources": {"count": 0, "first": []}
            },
            "role": "object",
            "occurrences": [{
                "memory_id": 171, "session_ordinal": 3,
                "at_unix_nanos": 1_700_000_000_000_000_000_u64
            }],
            "occurrence_total": 1,
            "evidence": {"quote": {"memory_id": 171, "text": "Ada adopted Rex"}}
        }],
        "total": 2,
        "truncation": "budget"
    }]))
    .expect("sets fixture")
}

/// Two graph paths in Brain's native shape from Ada: a complete one through
/// her vet to the clinic, and a partial one that found no live claim past
/// the vet. The first edge crosses a stored claim, the second a relation an
/// assertion projects.
fn sample_paths() -> brain_db_sdk::wire::types::Paths {
    let ada = json!({"id": vec![17_u8; 16], "name": "Ada", "kind": "person"});
    let vet = json!({"id": vec![34_u8; 16], "name": "Dr. Lee", "kind": "person"});
    let sees = json!({
        "evidence": {"claim": {"statement_id": vec![51_u8; 16]}},
        "relation": {"label": "sees", "class": "sense"},
        "direction": "forward",
        "from": ada,
        "to": {"entity": {"entity": vet, "classes": ["vet"]}},
        "memories": [{"memory_id": 170, "quote": "Ada sees Dr. Lee"}]
    });
    let works_at = json!({
        "evidence": {"assertion_relation": {
            "relation_id": vec![68_u8; 16],
            "from_role": {"slot": "subject"},
            "to_role": {"slot": "qualifier", "name": "workplace"},
            "time": {"unknown": {"axis": "valid"}}
        }},
        "relation": {"label": "works_at", "class": "declared"},
        "direction": "backward",
        "from": vet,
        "to": {"literal": {"text": "Northside Clinic"}},
        "memories": [{"memory_id": 171, "quote": null}]
    });
    serde_json::from_value(json!([
        {
            "anchor": {"entity": ada, "operand": 0, "ambiguous": false},
            "edges": [sees, works_at],
            "answer": {"literal": {"text": "Northside Clinic"}},
            "completion": "complete",
            "score": 0.5,
            "truncated_steps": 1
        },
        {
            "anchor": {"entity": ada, "operand": 0, "ambiguous": true},
            "edges": [sees],
            "completion": {"partial": {"reached": 1, "of": 2, "stop": "no_edge"}},
            "score": 0.25
        }
    ]))
    .expect("paths fixture")
}

fn asserted_event(memory_id: u128, ordinal: u32) -> brain_db_sdk::wire::types::PromotedAssertion {
    use brain_db_sdk::wire::types::{
        AnchorOffsetView, AnchorRelation, AssertionId, AssertionTimeAnchorView, AssertionTimeBound,
        PromotedAssertion, PromotedTime, Span,
    };

    let (day, start, end) = if ordinal == 0 {
        (8, 16, 23)
    } else {
        (10, 43, 51)
    };
    let midnight = |day| {
        AssertionTimeBound::Known(TimePoint::Civil(brain_db_sdk::wire::types::CivilDateTime {
            day,
            minute: 0,
            ..SOURCE_CIVIL
        }))
    };
    PromotedAssertion {
        assertion_id: AssertionId {
            memory_id,
            generation: DERIVATION_GENERATION,
            ordinal,
        },
        time: Some(PromotedTime {
            start: midnight(day),
            end: midnight(day + 1),
            precision: TimePrecision::Day,
            approximate: false,
            span: Some(Span { start, end }),
            anchor: (ordinal == 1).then(|| AssertionTimeAnchorView {
                target: AssertionId {
                    memory_id,
                    generation: DERIVATION_GENERATION,
                    ordinal: 0,
                },
                relation: AnchorRelation::After,
                offset: Some(AnchorOffsetView::Exact("P2D".into())),
            }),
            text: Some(ASSERTION_UTTERANCE[start as usize..end as usize].into()),
        }),
    }
}

fn cited_rack_quantity(
    predicate_end: u32,
    amount: &str,
    target: Option<AssertionId>,
) -> brain_db_sdk::wire::types::AssertionFillerView {
    use brain_db_sdk::wire::types::{
        AssertionFillerView, AssertionValueView, Citation, QuantityBoundView, QuantityRefView,
        QuantitySpans, QuantityUnit, QuantityValue, QuantityView, Span, StructuralSlot,
    };

    let amount_span = Span {
        start: predicate_end + 1,
        end: predicate_end + 2,
    };
    let unit_span = Span {
        start: amount_span.end + 1,
        end: amount_span.end + 6,
    };
    AssertionFillerView {
        slot: StructuralSlot::Quantity,
        value: AssertionValueView::Quantity(Box::new(QuantityView {
            value: QuantityValue::Value(amount.into()),
            unit: QuantityUnit {
                text: "racks".into(),
                code: None,
            },
            property: "count".into(),
            of: None,
            bound: QuantityBoundView::AtLeast,
            subset_of: target.map(|assertion| QuantityRefView {
                assertion,
                ordinal: 0,
            }),
            inferred: false,
            derived: false,
            spans: QuantitySpans {
                value: Some(amount_span),
                unit: Some(unit_span),
                of: None,
            },
        })),
        citation: Citation::Span(Span {
            start: amount_span.start,
            end: unit_span.end,
        }),
        schema_role: None,
        reference: None,
        label: None,
        question: None,
        purpose: None,
    }
}

/// The open predicate an assertion cites at `start..end` of the utterance.
fn cited_open_predicate(
    start: u32,
    end: u32,
    base_form: &str,
    definition: &str,
) -> brain_db_sdk::wire::types::AssertionPredicateView {
    brain_db_sdk::wire::types::AssertionPredicateView {
        base_form: base_form.into(),
        definition: definition.into(),
        text: Some(ASSERTION_UTTERANCE[start as usize..end as usize].into()),
        span: Some(brain_db_sdk::wire::types::Span { start, end }),
        lang: "en".into(),
        resolution: brain_db_sdk::wire::types::PredicateResolution::Open,
        symmetric: false,
    }
}

/// The property a recheck states: one rack count at a time.
fn rack_count_property() -> brain_db_sdk::wire::types::AssertionProperty {
    brain_db_sdk::wire::types::AssertionProperty {
        name: "rack count".into(),
        values: brain_db_sdk::wire::types::PropertyValues::One,
    }
}

fn asserted_event_row(
    event: brain_db_sdk::wire::types::PromotedAssertion,
) -> brain_db_sdk::wire::types::AssertionInspectRow {
    use brain_db_sdk::wire::types::{
        AssertionFallbackView, AssertionFillerView, AssertionId, AssertionKind, AssertionLinkView,
        AssertionPredicateView, AssertionProperty, AssertionTimeBound, AssertionTimeExplanation,
        AssertionTimeView, AssertionValueView, AttributionView, Citation, LinkKind, Recurrence,
        ReferenceBasis, Span, StructuralSlot,
    };

    #[derive(serde::Serialize)]
    struct WireRow<'a> {
        assertion_id: AssertionId,
        #[serde(with = "brain_db_sdk::wire::types::schema_generation_id")]
        schema_generation_id: [u8; 32],
        text: &'a str,
        span: Span,
        kind: AssertionKind,
        predicate: AssertionPredicateView,
        roles: [AssertionFillerView; 0],
        circumstances: [AssertionFillerView; 2],
        polarity: Polarity,
        modality: Modality,
        recurrence: Recurrence,
        #[serde(skip_serializing_if = "Option::is_none")]
        property: Option<AssertionProperty>,
        attribution: [AttributionView; 0],
        links: Vec<AssertionLinkView>,
        nested: bool,
        fallback: AssertionFallbackView,
    }

    let time = event.time.expect("dated event");
    let AssertionTimeBound::Known(TimePoint::Civil(date)) = time.start else {
        panic!("expected a civil event start");
    };
    let time_span = time.span.expect("source time span");
    let (start, predicate_end, base_form, definition, amount) = if event.assertion_id.ordinal == 0 {
        (0, 7, "check", "examine for faults", "5")
    } else {
        (25, 34, "recheck", "examine again for faults", "2")
    };
    let target = time.anchor.as_ref().map(|anchor| anchor.target);
    let quantity = cited_rack_quantity(predicate_end, amount, target);
    let row = WireRow {
        assertion_id: event.assertion_id,
        schema_generation_id: SCHEMA_GENERATION,
        text: &ASSERTION_UTTERANCE[start as usize..time_span.end as usize],
        span: Span {
            start,
            end: time_span.end,
        },
        kind: AssertionKind::Event,
        predicate: cited_open_predicate(start, predicate_end, base_form, definition),
        roles: [],
        circumstances: [
            quantity,
            AssertionFillerView {
                slot: StructuralSlot::Time,
                value: AssertionValueView::Time(Box::new(AssertionTimeView {
                    text: time.text.map(Into::into),
                    span: time.span,
                    value: Some(
                        format!("{:04}-{:02}-{:02}", date.year, date.month, date.day).into(),
                    ),
                    precision: time.precision,
                    zone: Zone::Floating,
                    approximate: time.approximate,
                    explanation: time.anchor.as_ref().map(|_| AssertionTimeExplanation {
                        precision: "Thursday identifies a day".into(),
                        anchor: Some("Two days after the first check".into()),
                        reference: Some(ReferenceBasis::SaidAt),
                    }),
                    anchor: time.anchor,
                    rule: None,
                })),
                citation: Citation::Span(time_span),
                schema_role: None,
                reference: None,
                label: None,
                question: None,
                purpose: None,
            },
        ],
        polarity: Polarity::Positive,
        modality: Modality::Actual,
        recurrence: Recurrence::Single,
        property: target.map(|_| rack_count_property()),
        attribution: [],
        links: target
            .map(|target| AssertionLinkView {
                kind: LinkKind::PartOf,
                target,
            })
            .into_iter()
            .collect(),
        nested: target.is_some(),
        fallback: AssertionFallbackView::Open,
    };
    from_cbor_bytes(&to_cbor_bytes(&row)).expect("valid assertion wire row")
}

use brain_db_sdk::wire::types::{InspectCollectionKey, InspectCursor};
const ASSERTIONS_CURSOR: InspectCursor = InspectCursor::new([1; 52]);

fn capped_assertions(
    request: &MemoryInspectRequest,
) -> brain_db_sdk::wire::types::AssertionInspectView {
    use brain_db_sdk::wire::types::{AssertionInspectView, InspectPage};

    let memory_id = request.memory_id;
    let prototype = asserted_event_row(asserted_event(memory_id, 0));
    let after = request
        .cursors
        .as_ref()
        .and_then(|cursors| cursors.get(&InspectCollectionKey::Assertions))
        .is_some();
    let start = u32::from(after) * 64;
    let end = start.saturating_add(request.limit.unwrap_or(64)).min(65);
    let rows = (start..end)
        .map(|ordinal| {
            let mut row = prototype.clone();
            row.assertion_id.ordinal = ordinal;
            row
        })
        .collect();
    AssertionInspectView {
        assertions: InspectPage::new(rows, 65, (end < 65).then_some(ASSERTIONS_CURSOR)).unwrap(),
        receipt: None,
    }
}

/// A completed compose stage: a quote refusal, a role and a link
/// `invalid_reference` refusal, and the referring roles decoded facts kept open.
fn traced_compose(
    empty: bool,
    returned: u32,
    total: u32,
) -> brain_db_sdk::wire::types::ComposeReceiptView<
    brain_db_sdk::wire::types::InspectPage<u32>,
    brain_db_sdk::wire::types::InspectPage<brain_db_sdk::wire::types::ComposeReceiptRowView>,
> {
    use brain_db_sdk::wire::types::{
        ComposeDisposition, ComposeReason, ComposeReceiptRowView, ComposeReceiptView,
        ComposeRefusal, DesignationFailure, InspectPage, LinkFailure, OpenedRoleView,
        PlacementFailure, ReceiptRows, ReferenceLabelView, ReferentKey, RefusalDetail,
        RefusalWords, StructuralSlot,
    };

    let words = |text: &str| RefusalWords::exact(text).expect("kept refusal words");
    ComposeReceiptView::Completed {
        used: empty_inspect_page(),
        unused: empty_inspect_page(),
        outcomes: InspectPage::new(
            (0..returned)
                .map(|ordinal| ComposeReceiptRowView {
                    ordinal,
                    outcome: match ordinal {
                        2 => ComposeDisposition::Rejected(
                            ComposeRefusal::new(
                                ComposeReason::NounPhraseDecomposition,
                                "facts[1].roles[0].quote".parse().unwrap(),
                            )
                            .unwrap(),
                        ),
                        4 => ComposeDisposition::Rejected(ComposeRefusal::unresolved(
                            "facts[3].roles[0]".parse().unwrap(),
                            RefusalDetail::Role {
                                relation: Some(words("object")),
                                slot: StructuralSlot::Subject,
                                label: ReferenceLabelView::Named,
                                words: None,
                                cause: DesignationFailure::Uncited,
                            },
                        )),
                        5 => ComposeDisposition::Rejected(ComposeRefusal::unresolved(
                            "facts[4].links".parse().unwrap(),
                            RefusalDetail::Link {
                                relation: None,
                                cause: LinkFailure::NoWindowFact,
                            },
                        )),
                        _ => ComposeDisposition::Decoded,
                    },
                })
                .collect(),
            total,
            (!empty).then_some(InspectCursor::new([2; 52])),
        )
        .expect("valid compose outcomes"),
        opened: if empty {
            ReceiptRows::new(Vec::new(), 0).expect("no opened roles")
        } else {
            ReceiptRows::new(
                vec![
                    OpenedRoleView::new(
                        0,
                        "facts[0].roles[0]".parse().unwrap(),
                        StructuralSlot::Subject,
                        ReferenceLabelView::Described,
                        Some(ReferentKey::Description),
                        Some(words("standby generator")),
                        PlacementFailure::NoIdentity,
                    )
                    .expect("a keyed opened role"),
                    OpenedRoleView::new(
                        1,
                        "facts[1].roles[0]".parse().unwrap(),
                        StructuralSlot::Subject,
                        ReferenceLabelView::ProForm,
                        None,
                        Some(words("They")),
                        PlacementFailure::NoReferent,
                    )
                    .expect("an unkeyed opened role"),
                ],
                3,
            )
            .expect("bounded opened roles")
        },
    }
}

fn traced_assertions(
    memory_id: u128,
    empty: bool,
    request: &MemoryInspectRequest,
) -> brain_db_sdk::wire::types::AssertionInspectView {
    use brain_db_sdk::wire::types::AdmissionDiagnosticKind::{
        AgentDesignationIgnored, ReplacedValueDenied, SameAsMalformed, SameAsNoEntity,
        StringifiedFieldRepaired, TimeInvalidEdtf, UnresolvedTimeAnchor,
    };
    use brain_db_sdk::wire::types::{
        AdmissionDiagnostic, AdmissionDisposition, AdmissionReason, AdmitReceiptRowView,
        AdmitReceiptView, AssertionInspectView, ComposeReason, DetectFailure, DetectReceiptView,
        InspectPage, InspectReceiptView,
    };

    if memory_id == CAPPED_INSPECT_MEMORY_ID {
        return capped_assertions(request);
    }

    let assertions = if empty {
        Vec::new()
    } else {
        [asserted_event(memory_id, 0), asserted_event(memory_id, 1)]
            .into_iter()
            .map(asserted_event_row)
            .collect::<Vec<_>>()
    };
    let total_assertions = u32::try_from(assertions.len()).expect("bounded fixture");
    let (total, returned) = if empty { (0, 0) } else { (65, 64) };
    let receipt = InspectReceiptView {
        schema_generation_id: SCHEMA_GENERATION,
        detect: DetectReceiptView::Failed(DetectFailure::Deferred),
        compose: traced_compose(empty, returned, total),
        admit: AdmitReceiptView::Completed {
            outcomes: InspectPage::new(
                (0..returned)
                    .map(|ordinal| AdmitReceiptRowView {
                        ordinal,
                        disposition: if ordinal == 2 {
                            AdmissionDisposition::Dropped(AdmissionReason::ComposeRejected(
                                ComposeReason::NounPhraseDecomposition,
                            ))
                        } else if matches!(ordinal, 4 | 5) {
                            AdmissionDisposition::Dropped(AdmissionReason::ComposeRejected(
                                ComposeReason::InvalidReference,
                            ))
                        } else if ordinal == 3 {
                            AdmissionDisposition::Dropped(AdmissionReason::SelfRelation)
                        } else {
                            assertions.get(ordinal as usize).map_or(
                                AdmissionDisposition::Dropped(AdmissionReason::InvalidRoleShape),
                                |row| AdmissionDisposition::Admitted(row.assertion_id),
                            )
                        },
                    })
                    .collect(),
                total,
                (!empty).then_some(InspectCursor::new([5; 52])),
            )
            .expect("valid admit outcomes"),
            downgrades: empty_inspect_page(),
            diagnostics: InspectPage::new(
                (0..returned)
                    .map(|ordinal| {
                        let (fact, kind, path) = match ordinal {
                            0 | 1 => (2, StringifiedFieldRepaired, Some("facts[1].time")),
                            2 => (2, TimeInvalidEdtf, Some("facts[1].time.value")),
                            3 => (3, ReplacedValueDenied, Some("facts[0].polarity")),
                            4 => (1, AgentDesignationIgnored, Some("facts[1].roles[0].name")),
                            5 => (1, SameAsMalformed, Some("facts[0].roles[1].same_as")),
                            6 => (2, SameAsNoEntity, Some("facts[1].roles[2].same_as")),
                            _ => (ordinal, UnresolvedTimeAnchor, None),
                        };
                        AdmissionDiagnostic::new(fact, kind, path.map(|p| p.parse().unwrap()))
                            .unwrap()
                    })
                    .collect(),
                total,
                (!empty).then_some(InspectCursor::new([7; 52])),
            )
            .expect("bounded admission diagnostics"),
        },
    };
    AssertionInspectView {
        assertions: InspectPage::new(assertions, total_assertions, None).unwrap(),
        receipt: Some(receipt),
    }
}

fn empty_inspect_page<T>() -> brain_db_sdk::wire::types::InspectPage<T> {
    brain_db_sdk::wire::types::InspectPage::new(Vec::new(), 0, None).unwrap()
}

fn assertion_recall_hit(include_text: bool) -> MemoryResult {
    use brain_db_sdk::wire::types::ExchangeMember;

    let mut assertion = asserted_event(INSPECT_MEMORY_ID, 1);
    if !include_text {
        assertion.time.as_mut().expect("dated event").text = None;
    }
    MemoryResult {
        attachments: Vec::new(),
        memory_id: INSPECT_MEMORY_ID,
        text: ASSERTION_UTTERANCE.into(),
        created_at: Some(SOURCE_MINUTE),
        ingested_at: ASSERTION_INGESTED_AT,
        promoted_assertion: Some(assertion.clone()),
        exchange: vec![
            ExchangeMember {
                attachments: Vec::new(),
                memory_id: INSPECT_MEMORY_ID,
                text: ASSERTION_UTTERANCE.into(),
                created_at: Some(SOURCE_MINUTE),
                promoted_assertion: Some(assertion),
                ingested_at: ASSERTION_INGESTED_AT,
                speaker: None,
                matched: true,
            },
            ExchangeMember {
                attachments: Vec::new(),
                memory_id: 171,
                text: "A later observation.".into(),
                created_at: None,
                promoted_assertion: None,
                ingested_at: 2,
                speaker: None,
                matched: false,
            },
        ],
        ..sample_memory_result(0xAA, ASSERTION_UTTERANCE)
    }
}

fn unresolved_assertion_hit() -> MemoryResult {
    use brain_db_sdk::wire::types::{
        AssertionId, AssertionTimeBound, PromotedAssertion, PromotedTime,
    };

    let assertion = PromotedAssertion {
        assertion_id: AssertionId {
            memory_id: UNRESOLVED_MEMORY_ID,
            generation: DERIVATION_GENERATION,
            ordinal: 0,
        },
        time: Some(PromotedTime {
            start: AssertionTimeBound::Unresolved,
            end: AssertionTimeBound::Unresolved,
            precision: TimePrecision::Day,
            approximate: false,
            span: None,
            anchor: None,
            text: None,
        }),
    };
    let text = "An earlier observation.";
    MemoryResult {
        attachments: Vec::new(),
        memory_id: UNRESOLVED_MEMORY_ID,
        promoted_assertion: Some(assertion.clone()),
        exchange: vec![brain_db_sdk::wire::types::ExchangeMember {
            attachments: Vec::new(),
            memory_id: UNRESOLVED_MEMORY_ID,
            text: text.into(),
            created_at: None,
            promoted_assertion: Some(assertion),
            ingested_at: 1,
            speaker: None,
            matched: true,
        }],
        ..sample_memory_result(0xBB, text)
    }
}

async fn dispatch(sock: &mut TcpStream, f: &Frame) {
    let sid = f.stream_id;
    let op = f.opcode;

    if answer_feedback_or_speakers(sock, f).await || answer_type_lists(sock, f).await {
        return;
    }
    if op == Opcode::LlmCredentialPutReq.as_u16() {
        answer_credential_put(sock, f, sid).await;
    } else if op == Opcode::Ping.as_u16() {
        let ping: PingRequest = from_cbor_bytes(&f.payload).expect("decode ping");
        send_frame(
            sock,
            Opcode::Pong,
            sid,
            &PongResponse {
                client_timestamp_unix_nanos: ping.client_timestamp_unix_nanos,
                server_timestamp_unix_nanos: 1,
            },
        )
        .await;
    } else if op == Opcode::EncodeReq.as_u16() || op == Opcode::EncodeVectorDirectReq.as_u16() {
        let (response, trace) = if op == Opcode::EncodeReq.as_u16() {
            let request: EncodeRequest = from_cbor_bytes(request_body(f)).expect("decode encode");
            (
                Opcode::EncodeResp,
                (!request.wait.is_ack()).then(sample_encode_trace),
            )
        } else {
            (Opcode::EncodeVectorDirectResp, None)
        };
        send_frame(
            sock,
            response,
            sid,
            &EncodeResponse {
                memory_id: 12345,
                was_deduplicated: false,
                salience: 0.42,
                auto_edges_added: 2,
                lsn: 1,
                space_id: seeded_wire_id(0x31),
                session_id: 17,
                kind: MemoryKindWire::Semantic,
                ingested_at: 1_700_000_000,
                edges_out_count: 2,
                embedding_model_fp: seeded_wire_id(0x42),
                pending_stages: vec![
                    brain_db_sdk::wire::types::StageKind::Embedding,
                    brain_db_sdk::wire::types::StageKind::Extractor,
                ],
                has_active_schema: true,
                trace,
                processing_lag: 5,
            },
        )
        .await;
    } else if op == Opcode::MemorySupersedeReq.as_u16() {
        send_frame(
            sock,
            Opcode::MemorySupersedeResp,
            sid,
            &MemorySupersedeResponse {
                memory_id: u128::MAX,
                superseded_id: LIFECYCLE_MEMORY_ID,
                lsn: u64::MAX,
                pending_stages: vec![brain_db_sdk::wire::types::StageKind::Extractor],
            },
        )
        .await;
    } else if op == Opcode::RecallReq.as_u16() {
        respond_to_recall(sock, f, sid).await;
    } else if op == Opcode::GetCapabilitiesReq.as_u16() {
        send_frame(
            sock,
            Opcode::GetCapabilitiesResp,
            sid,
            &GetCapabilitiesResponse {
                capabilities: Capabilities {
                    rerank: true,
                    llm_extractor: false,
                    classifier_extractor: true,
                    pattern_extractor: true,
                    schema_namespaces: vec!["brain".into()],
                    vector_dim: 384,
                },
            },
        )
        .await;
    } else {
        // Typed-graph ops (and BYE / anything unexpected: no reply).
        dispatch_graph(sock, f).await;
    }
}

fn checked_recall_answer(cue: &str) -> Option<Box<brain_db_sdk::wire::types::CheckedAnswerWire>> {
    use brain_db_sdk::wire::types::{
        CheckedAnswerWire, CheckedRowWire, CheckedRowsWire, CheckedSourcesWire, CheckedStopWire,
        CheckedValueWire, ClaimValueWire, StatementObjectWire, StatementValueWire,
    };

    let variant = cue.strip_prefix("checked relationship ")?;
    let sources = || CheckedSourcesWire::new(vec![u128::MAX, 42]).expect("two sources");
    let answer = match variant {
        "value" => CheckedAnswerWire::Value {
            row: CheckedRowWire {
                value: CheckedValueWire::Claim {
                    value: ClaimValueWire::Literal {
                        text: "blue".into(),
                    },
                },
                sources: sources(),
            },
        },
        "list" => CheckedAnswerWire::List {
            rows: CheckedRowsWire::new(vec![
                CheckedRowWire {
                    value: CheckedValueWire::Boolean { value: false },
                    sources: sources(),
                },
                CheckedRowWire {
                    value: CheckedValueWire::Statement {
                        value: StatementObjectWire::Value(StatementValueWire::UnixNanos(
                            1_700_000_000_000_000_001,
                        )),
                    },
                    sources: CheckedSourcesWire::new(vec![42]).expect("one source"),
                },
            ])
            .expect("two checked rows"),
        },
        "count" => CheckedAnswerWire::Count {
            count: u64::MAX,
            sources: sources(),
        },
        "absent" => CheckedAnswerWire::Absent,
        "ambiguous" => CheckedAnswerWire::Ambiguous,
        reason => CheckedAnswerWire::Incomplete {
            reason: match reason {
                "unbound" => CheckedStopWire::Unbound,
                "binding_budget" => CheckedStopWire::BindingBudget,
                "unavailable" => CheckedStopWire::Unavailable,
                "deadline" => CheckedStopWire::Deadline,
                "row_budget" => CheckedStopWire::RowBudget,
                "work_budget" => CheckedStopWire::WorkBudget,
                "frontier_budget" => CheckedStopWire::FrontierBudget,
                "page_budget" => CheckedStopWire::PageBudget,
                "source_unavailable" => CheckedStopWire::SourceUnavailable,
                "unsupported_projection" => CheckedStopWire::UnsupportedProjection,
                "premise_unproven" => CheckedStopWire::PremiseUnproven,
                "execution" => CheckedStopWire::Execution,
                _ => panic!("unknown checked relationship fixture {reason}"),
            },
        },
    };
    Some(Box::new(answer))
}

async fn respond_to_recall(sock: &mut TcpStream, f: &Frame, sid: u32) {
    let request: RecallRequest = from_cbor_bytes(request_body(f)).expect("decode recall");
    let (first_hit, second_hit) = if request.cue_text == ASSERTION_UTTERANCE {
        (
            assertion_recall_hit(request.include_text),
            unresolved_assertion_hit(),
        )
    } else {
        (
            statement_recall_hit(),
            MemoryResult {
                attachments: Vec::new(),
                similarity_score: 0.977,
                fused_score: 0.0312,
                ..sample_memory_result(0xBB, "second hit")
            },
        )
    };
    // Streamed verb: a single EOS frame carrying two hits.
    send_frame(
        sock,
        Opcode::RecallResp,
        sid,
        &RecallResponseFrame {
            shape: brain_db_sdk::wire::types::AnswerShapeWire::Passages,
            shape_disposition: brain_db_sdk::wire::types::ShapeDispositionWire::NotDeclared,
            empty_reason: None,
            emptied_by_state: None,
            cell: None,
            claims: Vec::new(),
            claims_next_cursor: Vec::new(),
            event_result: None,
            checked_answer: checked_recall_answer(&request.cue_text),
            evidence_complete: true,
            sets: sample_sets(),
            paths: sample_paths(),
            relevance: brain_db_sdk::wire::types::RecallRelevanceWire::Matched,
            premise: None,
            // Brain's ranking order: the first hit was found by the
            // statement lane only, so its semantic cosine is 0 while its
            // fused score leads.
            memories: vec![first_hit, second_hit],
            is_final: true,
            cumulative_count: 2,
            estimated_remaining: Some(0),
            trace: request.trace.then(|| {
                let mut trace = sample_recall_trace();
                if request.cue_text == DISK_IVF_TRACE_CUE {
                    trace.space_reads.push(interrupted_disk_ivf_read());
                }
                Box::new(trace)
            }),
            settled_through_lsn: 40,
            accepted_write_lsn: u64::MAX,
            degraded: (request.cue_text == SEMANTIC_UNAVAILABLE_CUE)
                .then_some(brain_db_sdk::wire::types::RecallDegradedWire::SemanticUnavailable),
        },
    )
    .await;
}

fn interrupted_disk_ivf_read() -> brain_db_sdk::wire::types::RecallTraceSpaceRead {
    use brain_db_sdk::wire::types::{
        RecallTraceCoverage, RecallTraceDiskIvf, RecallTraceIvfCacheTemperature,
        RecallTraceReadStrategy, RecallTraceSpaceRead, RecallTraceVectorPath,
        RecallTraceVectorPlan, RecallTraceVectorRegime,
    };
    RecallTraceSpaceRead {
        space: MOCK_KEY_SPACE_ID,
        tip: None,
        coverage: RecallTraceCoverage::Covered,
        strategy: RecallTraceReadStrategy::DiskIvf,
        frames_opened: None,
        rows_visited: Some(3),
        rows_scored: Some(2),
        rows_dropped_dead: None,
        hits: 2,
        latency_micros: 60,
        planned: Some(RecallTraceVectorPlan {
            path: RecallTraceVectorPath::Ivf,
            regime: RecallTraceVectorRegime::Unfiltered,
            ef: None,
            rows: Some(100),
            estimate_micros: Some(55),
            share_micros: Some(60),
            index_wanted: false,
        }),
        disk_ivf: Some(RecallTraceDiskIvf {
            planned_lists: 4,
            lists_read: 2,
            chunks_opened: 3,
            chunks_erased: 1,
            codes_scored: 9,
            rows_opened: 2,
            rows_reranked: 3,
            bytes_read: (1_u64 << 53) + 1,
            cache_hits: 1,
            cache_temperature: RecallTraceIvfCacheTemperature::Mixed,
            io_wait_us: 40,
            hop_us: 10,
            complete: false,
        }),
    }
}

/// The typed-graph half of the dispatcher, split out only to keep each function
/// under the line ceiling.
async fn dispatch_graph(sock: &mut TcpStream, f: &Frame) {
    let sid = f.stream_id;
    let op = f.opcode;

    if op == Opcode::EntityGetReq.as_u16() {
        send_frame(
            sock,
            Opcode::EntityGetResp,
            sid,
            &EntityGetResponse {
                entity: sample_entity_view(),
                resolved_from: Vec::new(),
                duplicate_candidates: vec![seeded_wire_id(0x09)],
            },
        )
        .await;
    } else if op == Opcode::EntityResolveReq.as_u16() {
        send_frame(
            sock,
            Opcode::EntityResolveResp,
            sid,
            &EntityResolveResponse {
                outcome: ResolutionOutcomeWire::Resolved,
                tier: 1,
                confidence: 1.0,
                resolved_entity: seeded_wire_id(0x07),
                candidate_ids: Vec::new(),
                audit_id: [0; 16],
            },
        )
        .await;
    } else if op == Opcode::SchemaGetReq.as_u16() {
        send_frame(
            sock,
            Opcode::SchemaGetResp,
            sid,
            &SchemaGetResponse {
                namespace: "people".into(),
                schema_version: 2,
                schema_document: "entity Person {}".into(),
                uploaded_at_unix_nanos: 99,
            },
        )
        .await;
    } else if op == Opcode::SchemaReplaceReq.as_u16() {
        let request: SchemaReplaceRequest =
            from_cbor_bytes(request_body(f)).expect("decode schema replace request");
        assert_eq!(request.scope, SchemaScope::Space);
        send_frame(
            sock,
            Opcode::SchemaReplaceResp,
            sid,
            &SchemaReplaceResponse {
                namespace: "people".into(),
                schema_version: 5,
                dropped_count: 12,
                validation_errors: vec![],
            },
        )
        .await;
    } else if op == Opcode::RelationListFromReq.as_u16() {
        send_frame(
            sock,
            Opcode::RelationListFromResp,
            sid,
            &RelationListFromResponseFrame {
                items: vec![
                    sample_relation_view(),
                    relation_view(projected_relation_identity()),
                ],
                next_cursor: Vec::new(),
                cumulative_count: 2,
                is_final: true,
            },
        )
        .await;
    } else if op == Opcode::RelationListToReq.as_u16() {
        send_frame(
            sock,
            Opcode::RelationListToResp,
            sid,
            &RelationListToResponseFrame {
                items: vec![sample_relation_view()],
                next_cursor: Vec::new(),
                cumulative_count: 1,
                is_final: true,
            },
        )
        .await;
    } else {
        dispatch_memory_ops(sock, f).await;
    }
}

/// Memory-verb ops beyond encode/recall.
/// The `MEMORY_LIST` arm of the mock engine: the page depends on the
/// pipeline filter and the requested IDs.
async fn dispatch_memory_list(sock: &mut TcpStream, f: &Frame) {
    let req: MemoryListRequest = from_cbor_bytes(request_body(f)).expect("decode list");
    let page = match req.pipeline {
        Some(MemoryListPipelineWire::Processing) => MemoryListResponseFrame {
            items: vec![],
            next_cursor: vec![0x2a, 0xff],
            total: MemoryListTotalWire::Unknown,
            scanned_through: Some(9),
        },
        Some(MemoryListPipelineWire::Failed) => MemoryListResponseFrame {
            items: vec![sample_memory_list_item(
                MemoryLifecycleWire::Current,
                MemoryPipelineWire::Failed {
                    stage: MemoryPipelineStageWire::StatementIndexing,
                    cause: MemoryPipelineCauseWire::PermanentProviderFailure,
                },
            )],
            next_cursor: vec![],
            total: MemoryListTotalWire::Estimate { value: 12 },
            scanned_through: None,
        },
        None if req.ids == [3] => {
            let mut dated =
                sample_memory_list_item(MemoryLifecycleWire::Current, MemoryPipelineWire::Settled);
            dated.memory_id = 3;
            dated.created_at = Some(SOURCE_MINUTE);
            MemoryListResponseFrame {
                items: vec![dated],
                next_cursor: vec![],
                total: MemoryListTotalWire::Exact { value: 1 },
                scanned_through: None,
            }
        }
        None if req.ids == [1, 2] => {
            let mut sourced =
                sample_memory_list_item(MemoryLifecycleWire::Current, MemoryPipelineWire::Settled);
            sourced.memory_id = 1;
            let mut unsourced = sourced.clone();
            unsourced.memory_id = 2;
            sourced.source = Some(MemorySourceWire {
                client_request_id: Some(
                    "list-row-request"
                        .to_owned()
                        .try_into()
                        .expect("valid client request ID"),
                ),
                key_id: Some([0x12; 16]),
            });
            MemoryListResponseFrame {
                items: vec![sourced, unsourced],
                next_cursor: vec![],
                total: MemoryListTotalWire::Exact { value: 2 },
                scanned_through: None,
            }
        }
        _ => MemoryListResponseFrame {
            items: vec![sample_memory_list_item(
                MemoryLifecycleWire::Superseded {
                    superseded_by: u128::MAX - 1,
                },
                MemoryPipelineWire::Settled,
            )],
            next_cursor: vec![],
            total: MemoryListTotalWire::Exact { value: 10 },
            scanned_through: None,
        },
    };
    send_frame(sock, Opcode::MemoryListResp, f.stream_id, &page).await;
}

async fn dispatch_memory_ops(sock: &mut TcpStream, f: &Frame) {
    let sid = f.stream_id;
    let op = f.opcode;

    if op == Opcode::MemoryGetReq.as_u16() {
        dispatch_memory_detail(sock, f, None).await;
        return;
    }
    if op == Opcode::MemoryListReq.as_u16() {
        dispatch_memory_list(sock, f).await;
    } else if op == Opcode::MemoryHistoryReq.as_u16() {
        dispatch_memory_history(sock, f).await;
    } else if op == Opcode::MemoryRelatedReq.as_u16() {
        dispatch_memory_related(sock, f).await;
    } else if op == Opcode::MemorySimilarReq.as_u16() {
        let items = [(u128::MAX - 1, 0.875), (u128::MAX - 2, 0.625)]
            .into_iter()
            .map(|(memory_id, score)| {
                let mut memory = sample_memory_list_item(
                    MemoryLifecycleWire::Current,
                    MemoryPipelineWire::Settled,
                );
                memory.memory_id = memory_id;
                memory.speaker = None;
                MemorySimilarItem { memory, score }
            })
            .collect();
        send_frame(
            sock,
            Opcode::MemorySimilarResp,
            sid,
            &MemorySimilarResponse {
                items,
                incomplete: true,
            },
        )
        .await;
    } else if op == Opcode::ForgetReq.as_u16() {
        let request: ForgetRequest = from_cbor_bytes(request_body(f)).expect("decode forget");
        send_frame(
            sock,
            Opcode::ForgetResp,
            sid,
            &ForgetResponse {
                memory_id: request.memory_id,
                was_already_forgotten: false,
                edges_removed: 3,
                restore_until: (request.mode == ForgetMode::Soft).then_some(123),
            },
        )
        .await;
    } else if op == Opcode::MemoryInspectReq.as_u16() {
        dispatch_memory_inspect(sock, f).await;
    } else {
        dispatch_reasoning_ops(sock, f).await;
    }
}

const MAX_LIFECYCLE_TEST_MEMORY_ID: u128 = !(u16::MAX as u128);

async fn dispatch_memory_related(sock: &mut TcpStream, frame: &Frame) {
    let req: MemoryRelatedRequest = from_cbor_bytes(request_body(frame)).expect("decode related");
    let item = |memory_id, via| {
        let mut memory =
            sample_memory_list_item(MemoryLifecycleWire::Current, MemoryPipelineWire::Settled);
        memory.memory_id = memory_id;
        MemoryRelatedItem { memory, via }
    };
    let groups = if req.cursor.is_empty() {
        vec![
            MemoryRelatedGroup {
                group: MemoryRelatedGroupKind::SharedEntity,
                count: 3,
                count_exact: false,
                items: vec![item(
                    MAX_LIFECYCLE_TEST_MEMORY_ID - (1 << 16),
                    vec![[0x12; 16], [0x34; 16]],
                )],
                next_cursor: vec![0xca, 0xfe],
            },
            MemoryRelatedGroup {
                group: MemoryRelatedGroupKind::SameExchange,
                count: 2,
                count_exact: true,
                items: vec![item(7 << 16, Vec::new())],
                next_cursor: vec![0x01, 0xff],
            },
        ]
    } else {
        vec![MemoryRelatedGroup {
            group: MemoryRelatedGroupKind::SharedEntity,
            count: 3,
            count_exact: false,
            items: vec![item(8 << 16, vec![[0x12; 16]])],
            next_cursor: vec![],
        }]
    };
    send_frame(
        sock,
        Opcode::MemoryRelatedResp,
        frame.stream_id,
        &MemoryRelatedResponse { groups },
    )
    .await;
}

async fn dispatch_memory_history(sock: &mut TcpStream, frame: &Frame) {
    let req: MemoryHistoryRequest = from_cbor_bytes(request_body(frame)).expect("decode history");
    let cutoff = u64::MAX - 3;
    let (items, next_cursor) = if req.cursor.is_empty() {
        (
            vec![
                MemoryHistoryEntry {
                    at: cutoff + 1,
                    change: MemoryHistoryKind::FactRetracted,
                    object_id: Some([0x12; 16]),
                    by_memory: Some(131_072),
                    actor: Some([0x34; 16]),
                    actor_kind: Some(MemoryHistoryActorKind::Subject),
                },
                MemoryHistoryEntry {
                    at: cutoff + 2,
                    change: MemoryHistoryKind::Linked,
                    object_id: None,
                    by_memory: None,
                    actor: None,
                    actor_kind: Some(MemoryHistoryActorKind::Extraction),
                },
            ],
            vec![0x0a, 0xff],
        )
    } else {
        assert_eq!(req.cursor, [0x0a, 0xff]);
        (
            vec![MemoryHistoryEntry {
                at: cutoff + 3,
                change: MemoryHistoryKind::Superseded,
                object_id: None,
                by_memory: Some(196_608),
                actor: None,
                actor_kind: None,
            }],
            Vec::new(),
        )
    };
    send_frame(
        sock,
        Opcode::MemoryHistoryResp,
        frame.stream_id,
        &MemoryHistoryResponse {
            items,
            next_cursor,
            truncated_before: Some(cutoff),
        },
    )
    .await;
}

async fn dispatch_memory_detail(sock: &mut TcpStream, f: &Frame, source: Option<MemorySourceWire>) {
    let req: MemoryGetRequest = from_cbor_bytes(request_body(f)).expect("decode detail");
    assert_eq!(req.memory_id, u128::MAX);
    let failed = MemoryPipelineCauseWire::PermanentProviderFailure;
    let mut memory = sample_memory_list_item(
        MemoryLifecycleWire::Forgotten {
            forgotten_at: 20,
            restore_until: Some(30),
        },
        MemoryPipelineWire::Failed {
            stage: MemoryPipelineStageWire::Extraction,
            cause: failed,
        },
    );
    memory.source = source;
    send_frame(
        sock,
        Opcode::MemoryGetResp,
        f.stream_id,
        &MemoryGetResponse {
            memory,
            text_len: 3,
            lsn: u64::MAX,
            stored_at: 10,
            supersedes: Some(u128::MAX - 1),
            superseded_by: None,
            pipeline: Known::Exact {
                value: MemoryPipelineDetailWire {
                    settled: false,
                    halted: true,
                    stages: vec![
                        MemoryPipelineStageRecordWire {
                            stage: MemoryPipelineStageWire::Extraction,
                            state: MemoryPipelineStageStateWire::Failed { cause: failed },
                            attempt: 2,
                            at: Some(12),
                            queued_at: Some(10),
                        },
                        MemoryPipelineStageRecordWire {
                            stage: MemoryPipelineStageWire::EntityResolution,
                            state: MemoryPipelineStageStateWire::Skipped,
                            attempt: 0,
                            at: None,
                            queued_at: None,
                        },
                    ],
                },
            },
        },
    )
    .await;
}

/// Failure cases each have their own addressed memory ID.
fn memory_inspect_refusal(memory_id: u128) -> Option<ErrorResponse> {
    Some(match memory_id {
        99 => ErrorResponse {
            code: ErrorCodeWire::MemoryNotFound,
            category: ErrorCategoryWire::NotFound,
            message: "memory 99 does not exist".into(),
            details: None,
            retry_after_ms: None,
        },
        98 => ErrorResponse {
            code: ErrorCodeWire::RateLimited,
            category: ErrorCategoryWire::ResourceExhausted,
            message: "memory inspection is rate limited".into(),
            details: None,
            retry_after_ms: Some(1500),
        },
        97 => ErrorResponse {
            code: ErrorCodeWire::InvalidArgument,
            category: ErrorCategoryWire::Validation,
            message: "text length does not match the memory schema".into(),
            details: Some(ErrorDetails {
                field: Some("text".into()),
                expected: Some("384".into()),
                actual: Some("768".into()),
                lifecycle_reason: None,
            }),
            retry_after_ms: None,
        },
        _ => return None,
    })
}

fn memory_inspect_cursor_refusal(request: &MemoryInspectRequest) -> Option<ErrorResponse> {
    let assertions_cursor = request
        .cursors
        .as_ref()
        .and_then(|cursors| cursors.get(&InspectCollectionKey::Assertions));
    assertions_cursor
        .filter(|cursor| **cursor != ASSERTIONS_CURSOR)
        .map(|cursor| {
            let malformed = cursor.as_bytes() == &[0; 52];
            ErrorResponse {
                code: if malformed {
                    ErrorCodeWire::MalformedPayload
                } else {
                    ErrorCodeWire::InvalidInspectCursor
                },
                category: if malformed {
                    ErrorCategoryWire::Protocol
                } else {
                    ErrorCategoryWire::Validation
                },
                message: "cursor does not match assertions".into(),
                details: (!malformed).then_some(brain_db_sdk::wire::types::ErrorDetails {
                    field: Some("cursors.assertions".into()),
                    expected: None,
                    actual: None,
                    lifecycle_reason: None,
                }),
                retry_after_ms: None,
            }
        })
}

/// The `MEMORY_INSPECT` arm of the mock engine. Memories 99, 98 and 97 are
/// refused (not found, rate limited, invalid argument); an assertions cursor
/// other than the one this mock issued is refused as invalid or malformed;
/// every other memory reads back with the anatomy fixture, and the assertion
/// fixtures add their source context and, on traced reads, their assertion
/// pages.
async fn dispatch_memory_inspect(sock: &mut TcpStream, f: &Frame) {
    let request: MemoryInspectRequest = from_cbor_bytes(request_body(f)).expect("decode inspect");
    if let Some(error) = memory_inspect_refusal(request.memory_id) {
        send_refusal(sock, f, &to_cbor_bytes(&error)).await;
        return;
    }

    if let Some(error) = memory_inspect_cursor_refusal(&request) {
        send_refusal(sock, f, &to_cbor_bytes(&error)).await;
        return;
    }

    let mut response = inspect_fixture(&request);
    let has_assertions = matches!(
        request.memory_id,
        INSPECT_MEMORY_ID
            | EMPTY_INSPECT_MEMORY_ID
            | CAPPED_INSPECT_MEMORY_ID
            | UNKNOWN_DROP_REASON_MEMORY_ID
    );
    if has_assertions {
        response.text = ASSERTION_UTTERANCE.into();
        response.source_context = Some(inspection_source());
        response.assertion_inspect = request.trace.then(|| {
            traced_assertions(
                request.memory_id,
                request.memory_id == EMPTY_INSPECT_MEMORY_ID,
                &request,
            )
        });
    }
    if request.memory_id == UNKNOWN_DROP_REASON_MEMORY_ID {
        // The fact refused as a self relation is renamed to a same-length
        // reason no engine names, so the reply stays well-formed CBOR.
        let mut body = to_cbor_bytes(&response);
        let known = b"self_relation";
        let at = body
            .windows(known.len())
            .position(|window| window == known)
            .expect("the fixture drops a self relation");
        body[at..at + known.len()].copy_from_slice(b"self_relatiox");
        let payload = answered_payload(f.opcode, f.stream_id, ReceiptOutcome::Ok, &body);
        let reply = Frame::new(
            Opcode::MemoryInspectResp.as_u16(),
            FLAG_EOS,
            f.stream_id,
            payload,
        );
        write_frame(sock, &reply).await.expect("write inspect");
        return;
    }
    send_frame(sock, Opcode::MemoryInspectResp, f.stream_id, &response).await;
}

#[allow(clippy::too_many_lines)]
fn inspect_fixture(request: &MemoryInspectRequest) -> MemoryInspectResponse {
    use brain_db_sdk::wire::types::{
        ExchangeMember, InspectEntityWire, InspectIndexNameWire, InspectIndexWire,
        InspectKeywordWire, InspectQuestionWire, InspectRelationStateWire, InspectRelationWire,
        InspectTextRangeWire, MemoryInspectSection, MemoryInspectSectionName,
    };

    fn section<T>(item: T) -> MemoryInspectSection<T> {
        MemoryInspectSection {
            rows: vec![item],
            total: Some(1),
            truncated: false,
        }
    }

    let range = InspectTextRangeWire { start: 0, end: 10 };
    MemoryInspectResponse {
        memory_id: request.memory_id,
        text: "remembered text".into(),
        artifact: EncodeStageArtifact {
            vector: vec![0.125, 0.25, 0.5],
            record: None,
            keyword_fields: Vec::new(),
            graph: None,
            receipt: None,
        },
        links: MemoryInspectSection {
            rows: vec![
                MemoryEdgeWire {
                    kind: EdgeKindWire::Caused,
                    direction: EdgeDirectionWire::Outgoing,
                    peer: 77,
                    weight: 0.5,
                    created_at_unix_nanos: 100,
                    annotation: Some("manually asserted".into()),
                },
                MemoryEdgeWire {
                    kind: EdgeKindWire::Supports,
                    direction: EdgeDirectionWire::Incoming,
                    peer: 78,
                    weight: 0.25,
                    created_at_unix_nanos: 101,
                    annotation: None,
                },
            ],
            total: Some(3),
            truncated: true,
        },
        statements: Some(section(inspect_statement_fixture(request.as_of))),
        entities: Some(section(InspectEntityWire {
            id: seeded_wire_id(2),
            name: Some("Ada".into()),
            type_qname: "brain:Person".into(),
            kind: Some("person".into()),
            aliases: vec!["Ada Lovelace".into()],
        })),
        relations: request.as_of.map(|_| {
            section(InspectRelationWire {
                id: seeded_wire_id(4),
                subject: seeded_wire_id(2),
                predicate: "visited".into(),
                object: seeded_wire_id(3),
                valid_from: None,
                valid_to: Some(150),
                assertion_times: Vec::new(),
                state: InspectRelationStateWire::Superseded,
                polarity: brain_db_sdk::wire::types::Polarity::Negative,
            })
        }),
        questions: Some(section(InspectQuestionWire {
            ordinal: 0,
            text: "Where did Ada go?".into(),
            source: MatchedQuestionSourceWire::Turn,
            answer_range: Some(range),
        })),
        keywords: Some(section(InspectKeywordWire {
            field: "text".into(),
            term: "remembered".into(),
            ranges: vec![range],
        })),
        indexing: Some(section(InspectIndexWire {
            index: InspectIndexNameWire::Graph,
            state: MemoryPipelineWire::Processing { stage: None },
            at: None,
            holds: None,
        })),
        exchange: Some(section(ExchangeMember {
            attachments: Vec::new(),
            memory_id: request.memory_id,
            text: "remembered text".into(),
            created_at: None,
            promoted_assertion: None,
            ingested_at: 100,
            speaker: Some("Ada".into()),
            matched: true,
        })),
        pending: if request.as_of.is_none() {
            vec![MemoryInspectSectionName::Relations]
        } else {
            Vec::new()
        },
        source_context: None,
        assertion_inspect: None,
        diagnostics: None,
    }
}

fn inspect_statement_fixture(
    as_of: Option<u64>,
) -> brain_db_sdk::wire::types::InspectStatementWire {
    use brain_db_sdk::wire::types::{
        ClaimStateWire, InspectStatementWire, StatementKindWire, StatementObjectWire,
    };

    InspectStatementWire {
        id: seeded_wire_id(1),
        subject: seeded_wire_id(2),
        predicate: "visited".into(),
        object: StatementObjectWire::EntityRef(seeded_wire_id(3)),
        polarity: brain_db_sdk::wire::types::Polarity::Negative,
        kind: StatementKindWire::Event,
        confidence: 0.75,
        state: if as_of.is_some() {
            ClaimStateWire::Superseded
        } else {
            ClaimStateWire::Current
        },
        valid_from: Some(100),
        valid_to: None,
        assertion_times: vec![cited_assertion_time(INSPECT_MEMORY_ID, 1)],
        superseded_by: None,
        templated_questions: vec!["Where did Ada go?".into()],
    }
}

async fn dispatch_reasoning_ops(sock: &mut TcpStream, f: &Frame) {
    let sid = f.stream_id;
    let op = f.opcode;

    if op == Opcode::PlanReq.as_u16() {
        // Two frames of plan steps; the client flattens both into one path.
        send_stream_frame(
            sock,
            Opcode::PlanResp,
            sid,
            &PlanResponseFrame {
                steps: vec![sample_plan_step(0, "start", TransitionKind::Initial)],
                is_final: false,
                plan_status: None,
                trace: None,
            },
            false,
        )
        .await;
        send_stream_frame(
            sock,
            Opcode::PlanResp,
            sid,
            &PlanResponseFrame {
                steps: vec![sample_plan_step(1, "goal", TransitionKind::Causal)],
                is_final: true,
                plan_status: Some(PlanStatus::GoalReached),
                trace: None,
            },
            true,
        )
        .await;
    } else if op == Opcode::ReasonReq.as_u16() {
        send_stream_frame(
            sock,
            Opcode::ReasonResp,
            sid,
            &ReasonResponseFrame {
                inferences: vec![sample_inference_step(0, "it rained")],
                is_final: false,
                reason_status: None,
                trace: None,
            },
            false,
        )
        .await;
        send_stream_frame(
            sock,
            Opcode::ReasonResp,
            sid,
            &ReasonResponseFrame {
                inferences: vec![sample_inference_step(1, "the ground is wet")],
                is_final: true,
                reason_status: Some(ReasonStatus::Complete),
                trace: None,
            },
            true,
        )
        .await;
    } else if op == Opcode::LinkReq.as_u16() {
        let link: brain_db_sdk::wire::types::LinkRequest =
            from_cbor_bytes(request_body(f)).expect("decode link");
        send_frame(
            sock,
            Opcode::LinkResp,
            sid,
            &LinkResponse {
                source: 100,
                target: 200,
                kind: link.kind,
                weight: 1.0,
                created_at_unix_nanos: 1_700_000_000,
                already_existed: false,
            },
        )
        .await;
    } else if op == Opcode::UnlinkReq.as_u16() {
        send_frame(
            sock,
            Opcode::UnlinkResp,
            sid,
            &UnlinkResponse {
                source: 100,
                target: 200,
                kind: EdgeKindWire::Caused,
                removed: true,
            },
        )
        .await;
    } else {
        dispatch_typed_ops(sock, f).await;
    }
}

async fn respond_to_graph_fetch(sock: &mut TcpStream, sid: u32) {
    // Two frames: node in the first, edge in the tail (EOS + cursor).
    send_stream_frame(
        sock,
        Opcode::GraphFetchResp,
        sid,
        &GraphFetchResponseFrame {
            nodes: vec![GraphNode {
                id: seeded_wire_id(0x07),
                kind: GraphNodeKindWire::Entity,
                label: "Alice".into(),
                type_qname: None,
                entity_kind: Some("person".into()),
                state: None,
            }],
            edges: Vec::new(),
            next_cursor: Vec::new(),
            is_final: false,
        },
        false,
    )
    .await;
    send_stream_frame(
        sock,
        Opcode::GraphFetchResp,
        sid,
        &GraphFetchResponseFrame {
            nodes: Vec::new(),
            edges: vec![
                GraphEdge {
                    from_id: seeded_wire_id(0x07),
                    to_id: seeded_wire_id(0x08),
                    kind: GraphEdgeKindWire::Relation,
                    label: "tenant:knows".into(),
                    statement: None,
                    relation: Some(declared_relation_identity()),
                    polarity: Some(Polarity::Positive),
                    modality: Some(Modality::Permitted),
                    recurrence: Some(Recurrence::Single),
                },
                GraphEdge {
                    from_id: seeded_wire_id(0x07),
                    to_id: seeded_wire_id(0x08),
                    kind: GraphEdgeKindWire::Relation,
                    label: "brain:related_to".into(),
                    statement: None,
                    relation: Some(open_relation_identity()),
                    polarity: Some(Polarity::Positive),
                    modality: Some(Modality::Actual),
                    recurrence: Some(Recurrence::Recurring),
                },
            ],
            next_cursor: vec![0x2a, 0xff],
            is_final: true,
        },
        true,
    )
    .await;
}

/// Typed-graph reads/writes: graph fetch (streamed), entity create, entity list
/// (streamed), relation traverse (streamed).
async fn dispatch_typed_ops(sock: &mut TcpStream, f: &Frame) {
    let sid = f.stream_id;
    let op = f.opcode;

    if op == Opcode::GraphFetchReq.as_u16() {
        respond_to_graph_fetch(sock, sid).await;
    } else if op == Opcode::EntityCreateReq.as_u16() {
        send_frame(
            sock,
            Opcode::EntityCreateResp,
            sid,
            &EntityCreateResponse {
                entity_id: seeded_wire_id(0x07),
            },
        )
        .await;
    } else if op == Opcode::StatementCreateReq.as_u16() {
        send_frame(
            sock,
            Opcode::StatementCreateResp,
            sid,
            &StatementCreateResponse {
                statement_id: seeded_wire_id(0x20),
                auto_superseded: [0; 16],
                chain_root: seeded_wire_id(0x20),
            },
        )
        .await;
    } else if op == Opcode::EntityListReq.as_u16() {
        send_frame(
            sock,
            Opcode::EntityListResp,
            sid,
            &EntityListResponseFrame {
                items: vec![EntityListItem {
                    entity: sample_entity_view(),
                }],
                next_cursor: Vec::new(),
                cumulative_count: 1,
                is_final: true,
            },
        )
        .await;
    } else if op == Opcode::RelationTraverseReq.as_u16() {
        send_frame(
            sock,
            Opcode::RelationTraverseResp,
            sid,
            &RelationTraverseResponseFrame {
                paths: vec![TraversalPathWire {
                    steps: vec![sample_traversal_step()],
                }],
                nodes: vec![brain_db_sdk::wire::types::TraversalNodeWire {
                    entity_id: seeded_wire_id(0x31),
                    name: Some("Ada".into()),
                    kind: Some("person".into()),
                }],
                total_paths: 1,
                truncated: false,
                is_final: true,
            },
        )
        .await;
    } else {
        dispatch_statement_schema_ops(sock, f).await;
    }
}

const INVALID_ROLE_SCHEMA: &str = r"namespace observatory
define entity_type Instrument {
    attributes {}
}
define predicate calibrated {
    kind: Event
    subject: Entity<Instrument>
    object: Value<text>
    roles: [subject: required Entity<Instrument>, object: optional text]
}";

const INVALID_ROLE_MESSAGE: &str = "predicate calibrated: projection role object must be required";

fn schema_issues(document: &str) -> Vec<SchemaValidationErrorWire> {
    if document == INVALID_ROLE_SCHEMA {
        vec![SchemaValidationErrorWire {
            code: "InvalidRoleShape".into(),
            message: INVALID_ROLE_MESSAGE.into(),
            line: 9,
            column: 59,
            length: 8,
            severity: 2,
        }]
    } else {
        Vec::new()
    }
}

/// Statement + relation reads and schema writes: statement list (streamed),
/// statement get, relation get, schema upload, schema validate.
async fn dispatch_statement_schema_ops(sock: &mut TcpStream, f: &Frame) {
    let sid = f.stream_id;
    let op = f.opcode;

    if op == Opcode::StatementListReq.as_u16() {
        send_frame(
            sock,
            Opcode::StatementListResp,
            sid,
            &StatementListResponseFrame {
                items: vec![sample_statement_view()],
                next_cursor: Vec::new(),
                cumulative_count: 1,
                is_final: true,
            },
        )
        .await;
    } else if op == Opcode::StatementGetReq.as_u16() {
        send_frame(
            sock,
            Opcode::StatementGetResp,
            sid,
            &StatementGetResponse {
                statement: sample_statement_view(),
                returned_via_supersession: false,
            },
        )
        .await;
    } else if op == Opcode::RelationGetReq.as_u16() {
        send_frame(
            sock,
            Opcode::RelationGetResp,
            sid,
            &RelationGetResponse {
                relation: sample_relation_view(),
                returned_via_supersession: false,
            },
        )
        .await;
    } else if op == Opcode::SchemaUploadReq.as_u16() {
        let request: SchemaUploadRequest =
            from_cbor_bytes(request_body(f)).expect("decode schema upload request");
        assert_eq!(request.scope, SchemaScope::Space);
        let validation_errors = schema_issues(&request.schema_document);
        send_frame(
            sock,
            Opcode::SchemaUploadResp,
            sid,
            &SchemaUploadResponse {
                namespace: "people".into(),
                schema_version: if validation_errors.is_empty() { 3 } else { 0 },
                validation_errors,
            },
        )
        .await;
    } else if op == Opcode::SchemaValidateReq.as_u16() {
        let request: SchemaValidateRequest =
            from_cbor_bytes(request_body(f)).expect("decode schema validation request");
        assert_eq!(request.scope, None);
        let validation_errors = schema_issues(&request.schema_document);
        send_frame(
            sock,
            Opcode::SchemaValidateResp,
            sid,
            &SchemaValidateResponse {
                namespace: "people".into(),
                would_be_version: if validation_errors.is_empty() { 4 } else { 0 },
                validation_errors,
            },
        )
        .await;
    } else {
        dispatch_space_ops(sock, f).await;
    }
}

/// The SPACE_CREATE answer for the caller's space; `created` is `false` on an
/// idempotent replay of a space that already exists.
fn space_create_response(created: bool) -> SpaceCreateResponse {
    SpaceCreateResponse {
        space: "acme:prod".into(),
        created,
        created_at_unix_nanos: 1_700_000_000,
        last_active_unix_nanos: 1_700_000_001,
        memory_count: 0,
        session_count: 0,
    }
}

/// The name a key bound by name gives its space in the mock namespace.
const NAMED_KEY_SPACE: &str = "01a26961-64f5-7c00-bb01-0def32cfc36b";

/// The SPACE_LIST page for the `acme` namespace, whose two spaces are one
/// named by the control-plane id a key bound by name carries, and one by a
/// slug. A non-empty `spaces` keeps only the named ones, as Brain does.
/// Paged as [`page_of`] pages.
fn space_list_response(request: &SpaceListRequest) -> SpaceListResponse {
    let view = |space: &str| SpaceView {
        space: space.into(),
        created_at_unix_nanos: 1_700_000_000,
        last_active_unix_nanos: 1_700_000_001,
        memory_count: 3,
        session_count: 1,
    };
    let listed: Vec<SpaceView> = ["acme:prod", NAMED_KEY_SPACE]
        .into_iter()
        .filter(|space| request.spaces.is_empty() || request.spaces.iter().any(|s| s == space))
        .map(view)
        .collect();
    let (spaces, next_cursor) = page_of(&listed, request.limit, &request.cursor);
    SpaceListResponse {
        spaces,
        next_cursor,
        cross_shard_complete: true,
    }
}

/// The caller's space state, and its namespace's space listing.
async fn answer_space_read(sock: &mut TcpStream, f: &Frame) {
    if f.opcode == Opcode::SpaceStateReq.as_u16() {
        send_frame(
            sock,
            Opcode::SpaceStateResp,
            f.stream_id,
            &brain_db_sdk::wire::types::SpaceStateResponse {
                extraction: ExtractionMode::Enabled,
                counts: brain_db_sdk::wire::types::Known::Unknown {
                    reason: brain_db_sdk::wire::types::UnknownReason::Rebuilding,
                },
                stored_bytes: brain_db_sdk::wire::types::Known::Unknown {
                    reason: brain_db_sdk::wire::types::UnknownReason::Rebuilding,
                },
                by_kind: Known::Unknown {
                    reason: brain_db_sdk::wire::types::UnknownReason::Rebuilding,
                },
                stats_epoch: 4,
            },
        )
        .await;
    } else {
        send_frame(
            sock,
            Opcode::SpaceListResp,
            f.stream_id,
            &space_list_response(&from_cbor_bytes(request_body(f)).expect("decode space list")),
        )
        .await;
    }
}

async fn answer_session_get(sock: &mut TcpStream, f: &Frame) {
    let req: SessionGetRequest = from_cbor_bytes(request_body(f)).expect("decode session get");
    if req.session_id == u64::MAX
        && req
            .act_as
            .is_some_and(|actor| actor.namespace == "acme" && actor.space == "support-bot")
    {
        send_frame(
            sock,
            Opcode::SessionGetResp,
            f.stream_id,
            &SessionView {
                session_id: req.session_id,
                title: Some("Planning".into()),
                memory_count: 17,
                created_at_unix_nanos: 100,
                last_active_unix_nanos: 200,
            },
        )
        .await;
    } else {
        let error = ErrorResponse {
            code: ErrorCodeWire::MemoryNotFound,
            category: ErrorCategoryWire::NotFound,
            message: format!(
                "session not found: session {} does not exist",
                req.session_id
            ),
            details: None,
            retry_after_ms: None,
        };
        send_refusal(sock, f, &to_cbor_bytes(&error)).await;
    }
}

/// Space lifecycle: provisioning and erasure of the caller's own space.
async fn dispatch_space_ops(sock: &mut TcpStream, f: &Frame) {
    if f.opcode == Opcode::SpaceCreateReq.as_u16() {
        send_frame(
            sock,
            Opcode::SpaceCreateResp,
            f.stream_id,
            &space_create_response(true),
        )
        .await;
    } else if f.opcode == Opcode::SpaceStateReq.as_u16()
        || f.opcode == Opcode::SpaceListReq.as_u16()
    {
        answer_space_read(sock, f).await;
    } else if f.opcode == Opcode::SpaceDeleteReq.as_u16() {
        send_frame(
            sock,
            Opcode::SpaceDeleteResp,
            f.stream_id,
            &SpaceDeleteResponse {
                space: "acme:prod".into(),
                existed: true,
                memories_forgotten: 7,
            },
        )
        .await;
    } else if f.opcode == Opcode::SessionCreateReq.as_u16() {
        let (envelope, _) = from_cbor_prefix::<RequestEnvelope>(&f.payload).unwrap();
        assert_ne!(
            envelope.idempotency_key.unwrap(),
            brain_db_sdk::idempotency::native_key(
                "acme",
                "11000000-0000-0000-0000-00000000002a",
                "caller-key",
            ),
        );
        send_frame(
            sock,
            Opcode::SessionCreateResp,
            f.stream_id,
            &SessionCreateResponse {
                space_id: SESSION_BRAIN_SPACE,
                session_id: 9,
                created: true,
                created_at_unix_nanos: 1,
                last_active_unix_nanos: 2,
                memory_count: 0,
            },
        )
        .await;
    } else if f.opcode == Opcode::SessionGetReq.as_u16() {
        answer_session_get(sock, f).await;
    } else if f.opcode == Opcode::SessionListReq.as_u16() {
        let request: SessionListRequest =
            from_cbor_bytes(request_body(f)).expect("decode session list");
        let view = |session_id| SessionView {
            session_id,
            created_at_unix_nanos: 1,
            last_active_unix_nanos: 2,
            title: None,
            memory_count: 0,
        };
        let (sessions, next_cursor) =
            page_of(&[view(9), view(8), view(7)], request.limit, &request.cursor);
        send_frame(
            sock,
            Opcode::SessionListResp,
            f.stream_id,
            &SessionListResponse {
                space_id: SESSION_BRAIN_SPACE,
                sessions,
                next_cursor,
            },
        )
        .await;
    } else if f.opcode == Opcode::SessionDeleteReq.as_u16() {
        let (envelope, _) = from_cbor_prefix::<RequestEnvelope>(&f.payload).unwrap();
        assert_ne!(
            envelope.idempotency_key.unwrap(),
            brain_db_sdk::idempotency::native_key(
                "acme",
                "11000000-0000-0000-0000-00000000002a",
                "caller-key",
            ),
        );
        send_frame(
            sock,
            Opcode::SessionDeleteResp,
            f.stream_id,
            &SessionDeleteResponse {
                space_id: SESSION_BRAIN_SPACE,
                session_id: 9,
                existed: true,
                memories_forgotten: 3,
            },
        )
        .await;
    }
    // Bye and anything unexpected: nothing to reply.
}

/// The storage id the mock Brain reports for the space a session lives in.
const SESSION_BRAIN_SPACE: [u8; 16] = [0x5e; 16];
/// [`SESSION_BRAIN_SPACE`] as a response renders it.
const SESSION_BRAIN_SPACE_UUID: &str = "5e5e5e5e-5e5e-5e5e-5e5e-5e5e5e5e5e5e";

/// Spawn a mock Brain server on the test's own runtime and return its address.
/// The listener is bound before returning, so a pool that connects immediately
/// afterwards always finds it. Each accepted connection is served
/// independently, so a pool of any width is handled.
async fn spawn_mock() -> std::net::SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    tokio::spawn(async move {
        loop {
            let Ok((sock, _peer)) = listener.accept().await else {
                break;
            };
            tokio::spawn(serve(sock));
        }
    });
    addr
}

/// Spawn a mock Brain that records every ENCODE request it is sent.
async fn spawn_logging_mock() -> (std::net::SocketAddr, EncodeLog) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    let log: EncodeLog = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&log);
    tokio::spawn(async move {
        loop {
            let Ok((sock, _peer)) = listener.accept().await else {
                break;
            };
            tokio::spawn(serve_logging(sock, Some(Arc::clone(&sink)), None));
        }
    });
    (addr, log)
}

/// Spawn a mock Brain that records every recall request it is sent.
async fn spawn_recall_mock() -> (std::net::SocketAddr, RecallLog) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    let log: RecallLog = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&log);
    tokio::spawn(async move {
        loop {
            let Ok((sock, _peer)) = listener.accept().await else {
                break;
            };
            tokio::spawn(serve_logging(sock, None, Some(Arc::clone(&sink))));
        }
    });
    (addr, log)
}

/// Spawn a mock Brain that answers per `script`; the returned handle shares
/// the script's frame log and provisioning state.
async fn spawn_scripted_mock(script: Script) -> (std::net::SocketAddr, Script) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    let handle = script.clone();
    tokio::spawn(async move {
        loop {
            let Ok((sock, _peer)) = listener.accept().await else {
                break;
            };
            tokio::spawn(serve_scripted(sock, script.clone()));
        }
    });
    (addr, handle)
}

/// Spawn a mock Brain whose connections authenticate into the space a key
/// bound by [`NAMED_KEY_SPACE`] reaches, counting the SPACE_LIST requests.
async fn spawn_named_key_mock() -> (std::net::SocketAddr, Arc<AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    let listed = Arc::new(AtomicUsize::new(0));
    let count = Arc::clone(&listed);
    tokio::spawn(async move {
        loop {
            let Ok((mut sock, _peer)) = listener.accept().await else {
                break;
            };
            let count = Arc::clone(&count);
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let bound = brain_db_sdk::derive_space_id("acme", NAMED_KEY_SPACE);
                if !handshake_into(&mut sock, &mut buf, bound, Some(NAMED_KEY_SPACE)).await {
                    return;
                }
                while let Ok(f) = read_frame(&mut sock, &mut buf).await {
                    if f.opcode == Opcode::SpaceListReq.as_u16() {
                        count.fetch_add(1, Ordering::Relaxed);
                    }
                    dispatch(&mut sock, &f).await;
                    if f.opcode == Opcode::Bye.as_u16() {
                        break;
                    }
                }
            });
        }
    });
    (addr, listed)
}

/// Spawn a mock Brain and count accepted sockets for pool and readiness tests.
async fn spawn_counting_mock() -> (std::net::SocketAddr, Arc<AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    let accepted = Arc::new(AtomicUsize::new(0));
    let count = Arc::clone(&accepted);
    tokio::spawn(async move {
        loop {
            let Ok((sock, _peer)) = listener.accept().await else {
                break;
            };
            count.fetch_add(1, Ordering::Relaxed);
            tokio::spawn(serve(sock));
        }
    });
    (addr, accepted)
}

// --- harness ---------------------------------------------------------------

fn config(brain_addr: std::net::SocketAddr) -> EdgeConfig {
    EdgeConfig {
        listen_addr: "127.0.0.1:0".parse().expect("listen addr"),
        brain_addr,
        // One connection per credential keeps the mock's bookkeeping trivial.
        pool_size: 1,
        max_credentials: 16,
        idle_ttl_secs: 900,
        request_timeout_secs: 30,
        max_body_bytes: 1 << 20,
        wire_listen_addr: None,
        wire_rate_capacity: 0,
        wire_rate_refill_per_sec: 0,
        provider_default_models: brain_edge::config::ProviderDefaultModels::default(),
        provider_base_url_policy: brain_edge::provider::BaseUrlPolicy::Hosted,
        // The mock Brain speaks the plain wire protocol.
        brain_tls: None,
    }
}

/// Spawn a mock Brain and build accepting state pointed at it.
async fn mock_state() -> EdgeState {
    mock_state_for(spawn_mock().await)
}

fn mock_state_for(brain_addr: std::net::SocketAddr) -> EdgeState {
    EdgeState::with_resolver(config(brain_addr), Arc::new(AcceptingResolver))
}

async fn send(
    state: EdgeState,
    method: &str,
    path: &str,
    body: Option<&str>,
) -> (StatusCode, serde_json::Value) {
    let mut req = Request::builder().method(method).uri(path);
    if body.is_some() {
        req = req.header("content-type", "application/json");
    }
    let req = req
        .body(body.map_or_else(Body::empty, |b| Body::from(b.to_owned())))
        .expect("build request");
    let resp = brain_edge::app::router(state)
        .oneshot(req)
        .await
        .expect("router response");
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), 1 << 20)
        .await
        .expect("read body");
    let json = if bytes.is_empty() {
        serde_json::Value::Null
    } else {
        serde_json::from_slice(&bytes).expect("body is json")
    };
    (status, json)
}

async fn send_with_headers(
    state: EdgeState,
    method: &str,
    path: &str,
    body: Option<&str>,
) -> (StatusCode, HeaderMap, serde_json::Value) {
    let mut req = Request::builder().method(method).uri(path);
    if body.is_some() {
        req = req.header("content-type", "application/json");
    }
    let req = req
        .body(body.map_or_else(Body::empty, |b| Body::from(b.to_owned())))
        .expect("build request");
    let resp = brain_edge::app::router(state)
        .oneshot(req)
        .await
        .expect("router response");
    let status = resp.status();
    let headers = resp.headers().clone();
    let bytes = axum::body::to_bytes(resp.into_body(), 1 << 20)
        .await
        .expect("read body");
    let json = serde_json::from_slice(&bytes).expect("body is json");
    (status, headers, json)
}

#[tokio::test]
async fn metrics_router_exposes_all_families() {
    // The registry is process-global and integration tests run in parallel, so this checks
    // family presence rather than a counter value that another test may change concurrently.
    let response = brain_edge::metrics::metrics_router()
        .oneshot(
            Request::builder()
                .uri("/metrics")
                .body(Body::empty())
                .expect("request"),
        )
        .await
        .expect("metrics response");
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response.headers()["content-type"],
        "text/plain; version=0.0.4; charset=utf-8"
    );
    let body = axum::body::to_bytes(response.into_body(), 1 << 20)
        .await
        .expect("body");
    let body = String::from_utf8(body.into()).expect("prometheus text");
    for family in [
        "brain_edge_build_info",
        "brain_edge_up",
        "brain_edge_requests_in_flight",
        "brain_edge_requests_total",
        "brain_edge_request_duration_seconds",
        "brain_edge_engine_calls_total",
        "brain_edge_engine_call_duration_seconds",
        "brain_edge_pool_acquisitions_total",
        "brain_edge_pool_acquire_duration_seconds",
        "brain_edge_pool_init_collapsed_total",
        "brain_edge_credential_cache_size",
        "brain_edge_credential_cache_evictions_total",
    ] {
        assert!(body.contains(family), "missing {family}");
    }
}

#[tokio::test]
async fn data_plane_request_publishes_route_metrics() {
    let state = mock_state().await;
    let before = brain_edge::metrics::global().snapshot();
    let (status, _) = send(state, "GET", "/v1/whoami", None).await;
    assert_eq!(status, StatusCode::OK);
    let after = brain_edge::metrics::global().snapshot();
    let route = brain_edge::metrics::request::route_index("/v1/whoami");
    let status_index = brain_edge::metrics::StatusClass::Success.idx();
    let cell = route * brain_edge::metrics::request::STATUS_CLASS_LABELS.len() + status_index;
    assert!(after.request.totals[cell] > before.request.totals[cell]);
    assert!(after.request.durations[route].count > before.request.durations[route].count);
}

#[tokio::test]
async fn readiness_probe_publishes_engine_probe_metric() {
    let state = mock_state().await;
    let before = brain_edge::metrics::global().snapshot();
    assert!(state.pool().probe(Duration::from_secs(2)).await);
    let after = brain_edge::metrics::global().snapshot();
    let index = brain_edge::metrics::EngineCallKind::Probe.idx()
        * brain_edge::metrics::ENGINE_CALL_OUTCOME_LABELS.len()
        + brain_edge::metrics::EngineCallOutcome::Ok.idx();
    assert!(after.engine.calls[index] > before.engine.calls[index]);
}

// --- the tests -------------------------------------------------------------

#[tokio::test]
async fn per_credential_cold_start_collapses_to_one_pool() {
    // Without the per-key latch, N concurrent first requests open N * pool_size
    // sockets and handshakes against Brain in one burst on a cold deploy.
    let (brain_addr, accepted) = spawn_counting_mock().await;
    let pool = Arc::new(brain_edge::BrainPool::new(brain_edge::BrainPoolConfig {
        brain_addr,
        pool_size: 1,
        max_credentials: 16,
        idle_ttl: Duration::from_secs(900),
        // The mocks speak the plain wire protocol.
        brain_tls: None,
    }));
    let mut tasks = Vec::new();
    for _ in 0..8 {
        let pool = Arc::clone(&pool);
        tasks.push(tokio::spawn(
            async move { pool.client_for("same-key").await },
        ));
    }
    for task in tasks {
        assert!(task.await.expect("join").is_ok());
    }
    assert_eq!(accepted.load(Ordering::Relaxed), 1);
}

#[tokio::test]
async fn readiness_proves_serving_not_accepting() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let bare_addr = listener.local_addr().expect("addr");
    tokio::spawn(async move {
        // Held, never read: keeping each accepted socket alive is the point —
        // this listener accepts and then says nothing, which is the state the
        // old TCP-only probe called ready. Dropping them would close the
        // connections and dissolve the scenario.
        #[allow(clippy::collection_is_never_read)]
        let mut sockets = Vec::new();
        loop {
            let Ok((sock, _peer)) = listener.accept().await else {
                break;
            };
            sockets.push(sock);
        }
    });
    // The old TCP-only probe returned true for exactly this listener.
    let bare_pool = brain_edge::BrainPool::new(brain_edge::BrainPoolConfig {
        brain_addr: bare_addr,
        pool_size: 1,
        max_credentials: 16,
        idle_ttl: Duration::from_secs(900),
        // The mocks speak the plain wire protocol.
        brain_tls: None,
    });
    assert!(!bare_pool.probe(Duration::from_millis(100)).await);

    let brain_addr = spawn_mock().await;
    let mock_pool = brain_edge::BrainPool::new(brain_edge::BrainPoolConfig {
        brain_addr,
        pool_size: 1,
        max_credentials: 16,
        idle_ttl: Duration::from_secs(900),
        // The mocks speak the plain wire protocol.
        brain_tls: None,
    });
    assert!(mock_pool.probe(Duration::from_secs(1)).await);
}

#[tokio::test]
async fn readiness_reuses_a_live_connection() {
    let (brain_addr, accepted) = spawn_counting_mock().await;
    let pool = brain_edge::BrainPool::new(brain_edge::BrainPoolConfig {
        brain_addr,
        pool_size: 1,
        max_credentials: 16,
        idle_ttl: Duration::from_secs(900),
        // The mocks speak the plain wire protocol.
        brain_tls: None,
    });
    assert!(pool.client_for("same-key").await.is_ok());
    let before = accepted.load(Ordering::Relaxed);
    assert!(pool.probe(Duration::from_secs(1)).await);
    assert_eq!(accepted.load(Ordering::Relaxed), before);
}

#[tokio::test]
async fn whoami_reflects_handshake_metadata() {
    // No wire op: the handler reads the connection's AUTH_OK fields.
    let state = mock_state().await;
    let (status, body) = send(state, "GET", "/v1/whoami", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["namespace"], "acme");
    assert_eq!(body["space_id"], "11000000-0000-0000-0000-00000000002a");
    // A key bound by storage id alone is named by that id, and a self-host
    // deployment has no slugs, so `space` is the same name.
    assert_eq!(body["space"], body["space_id"]);
    assert!(body.get("brain_space_id").is_none(), "{body}");
    assert_eq!(body["permissions"]["can_encode"], true);
    assert_eq!(body["permissions"]["can_admin"], false);
}

/// A key bound by name — as the control plane mints a hosted key — is the
/// tenant on its own connection, and still names its space as delegation
/// does: by the name Brain derives the storage id from, never by that id.
/// The name comes with the connection's AUTH_OK; the edge never lists the
/// namespace's spaces to find it.
#[tokio::test]
async fn whoami_names_a_key_bound_space_by_its_name() {
    let (addr, listed) = spawn_named_key_mock().await;
    let state = mock_state_for(addr);
    let storage = brain_db_sdk::derive_space_id("acme", NAMED_KEY_SPACE);
    for _ in 0..2 {
        let (status, body) = send(state.clone(), "GET", "/v1/whoami", None).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["space_id"], NAMED_KEY_SPACE);
        let hex = storage.iter().fold(String::new(), |mut hex, b| {
            use std::fmt::Write as _;
            let _ = write!(hex, "{b:02x}");
            hex
        });
        assert_eq!(body["space"], NAMED_KEY_SPACE);
        assert!(body.get("brain_space_id").is_none(), "{body}");
        assert!(
            !body.to_string().replace('-', "").contains(&hex),
            "Brain's storage id leaked: {body}"
        );
        assert_eq!(body["permissions"]["can_admin"], false);
    }
    assert_eq!(
        listed.load(Ordering::Relaxed),
        0,
        "the name comes from AUTH_OK, not a listing"
    );
}

/// Brain's storage id for [`NAMED_KEY_SPACE`] in `acme`, hyphenated.
fn named_storage_id() -> String {
    let b = brain_db_sdk::derive_space_id("acme", NAMED_KEY_SPACE);
    let hex = b.iter().fold(String::new(), |mut hex, b| {
        use std::fmt::Write as _;
        let _ = write!(hex, "{b:02x}");
        hex
    });
    format!(
        "{}-{}-{}-{}-{}",
        &hex[..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..]
    )
}

/// The state route addresses the caller's space exactly as whoami names it —
/// `space_id`, or the slug where the deployment has one — the same through a
/// key bound by name and through delegation. Brain's storage id is no address.
#[tokio::test]
async fn space_state_is_addressed_as_whoami_names_the_space() {
    let (addr, _) = spawn_named_key_mock().await;
    let direct = mock_state_for(addr);
    let hosted = EdgeState::with_resolver(config(spawn_mock().await), Arc::new(SluggedResolver));
    for (state, slug_known) in [(direct, false), (hosted, true)] {
        let (_, whoami) = send(state.clone(), "GET", "/v1/whoami", None).await;
        assert_eq!(whoami["space_id"], NAMED_KEY_SPACE);
        for (space, expected) in [
            (NAMED_KEY_SPACE.to_owned(), StatusCode::OK),
            (named_storage_id(), StatusCode::NOT_FOUND),
            ("other".to_owned(), StatusCode::NOT_FOUND),
            (
                "notes".to_owned(),
                if slug_known {
                    StatusCode::OK
                } else {
                    StatusCode::NOT_FOUND
                },
            ),
        ] {
            let path = format!("/v1/spaces/{space}/state");
            let (status, body) = send(state.clone(), "GET", &path, None).await;
            assert_eq!(status, expected, "{path}: {body}");
            if status == StatusCode::OK {
                assert_eq!(body["stats_epoch"], 4, "{body}");
                assert_eq!(body["extraction"], "enabled", "{body}");
            }
        }
    }
}

#[tokio::test]
async fn memories_census_projects_cardinality_and_exactness() {
    let wide = 9_007_199_254_740_993_u64;
    let exact = |value| Count::Exact { value };
    let (addr, script) = spawn_scripted_mock(Script {
        space_state: Some(SpaceStateResponse {
            extraction: ExtractionMode::Enabled,
            counts: Known::Exact {
                value: SpaceCounts {
                    memories: exact(12),
                    entities: exact(3),
                    relations: Count::Unindexed,
                    sessions: exact(0),
                    statements: exact(wide),
                    forgotten: exact(2),
                },
            },
            by_kind: Known::Exact {
                value: MemoryKindCounts {
                    episodic: exact(4),
                    semantic: exact(8),
                    consolidated: Count::Unindexed,
                },
            },
            stored_bytes: Known::Exact {
                value: StoreClassBytes {
                    records: wide,
                    vectors: 32,
                    lexical: 16,
                    graph: 0,
                },
            },
            stats_epoch: wide,
        }),
        ..Script::default()
    })
    .await;
    let state = EdgeState::with_resolver(config(addr), Arc::new(SluggedResolver));
    let path = format!("/v1/spaces/{NAMED_KEY_SPACE}/state");
    let (status, body) = send(state, "GET", &path, None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        body["counts"],
        json!({"state": "exact", "value": {
            "memories": {"exactness": "exact", "value": 12},
            "entities": {"exactness": "exact", "value": 3},
            "relations": {"exactness": "unindexed"},
            "sessions": {"exactness": "exact", "value": 0},
            "statements": {"exactness": "exact", "value": wide},
            "forgotten": {"exactness": "exact", "value": 2}
        }})
    );
    assert_eq!(
        body["by_kind"],
        json!({"state": "exact", "value": {
            "episodic": {"exactness": "exact", "value": 4},
            "semantic": {"exactness": "exact", "value": 8},
            "consolidated": {"exactness": "unindexed"}
        }})
    );
    assert_eq!(
        body["stored_bytes"],
        json!({"state": "exact", "value": {
            "records": wide, "vectors": 32, "lexical": 16, "graph": 0
        }})
    );
    assert_eq!(body["stats_epoch"], wide);
    assert_eq!(body["extraction"], "enabled");

    assert_eq!(script.opcodes(), [Opcode::SpaceStateReq.as_u16()]);
    let frames = script.frames();
    let request: SpaceStateRequest =
        from_cbor_bytes(request_body(&frames[0])).expect("state request");
    let actor = request.act_as.expect("delegated actor");
    assert_eq!(actor.namespace, "acme");
    assert_eq!(actor.space, NAMED_KEY_SPACE);
}

#[tokio::test]
async fn memories_census_preserves_unavailable_and_scope_refusal() {
    let (addr, script) = spawn_scripted_mock(Script {
        space_state: Some(SpaceStateResponse {
            extraction: ExtractionMode::Enabled,
            counts: Known::Unknown {
                reason: UnknownReason::Unavailable,
            },
            by_kind: Known::Unknown {
                reason: UnknownReason::Rebuilding,
            },
            stored_bytes: Known::Unknown {
                reason: UnknownReason::Unavailable,
            },
            stats_epoch: 4,
        }),
        ..Script::default()
    })
    .await;
    let state = EdgeState::with_resolver(config(addr), Arc::new(SluggedResolver));
    let (status, body) = send(state.clone(), "GET", "/v1/spaces/notes/state", None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        body["counts"],
        json!({"state": "unknown", "reason": "unavailable"})
    );
    assert_eq!(
        body["by_kind"],
        json!({"state": "unknown", "reason": "rebuilding"})
    );
    assert_eq!(
        body["stored_bytes"],
        json!({"state": "unknown", "reason": "unavailable"})
    );
    assert_eq!(body["stats_epoch"], 4);
    assert_eq!(body["extraction"], "enabled");

    let path = "/v1/spaces/other/state";
    let (status, headers, body) = send_with_headers(state, "GET", path, None).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(headers["content-type"], "application/problem+json");
    assert!(!headers["x-request-id"].is_empty());
    assert_eq!(body["code"], "resource.not_found");
    assert_eq!(body["status"], 404);
    assert_eq!(body["detail"], "space not found");
    for key in ["type", "title", "instance", "trace_id"] {
        assert!(
            body[key].as_str().is_some_and(|value| !value.is_empty()),
            "{key}: {body}"
        );
    }
    for key in [
        "counts",
        "by_kind",
        "stored_bytes",
        "stats_epoch",
        "extraction",
    ] {
        assert!(body.get(key).is_none(), "{key}: {body}");
    }
    assert_eq!(script.opcodes(), [Opcode::SpaceStateReq.as_u16()]);
}

/// Every session response from `state`, as `(status, body)`, in the order
/// provision, list, erase.
async fn session_responses(state: EdgeState) -> Vec<(StatusCode, serde_json::Value)> {
    let provision = send(
        state.clone(),
        "POST",
        "/v1/sessions",
        Some(r#"{"session_id":"9"}"#),
    )
    .await;
    let (list_status, list) = send(state.clone(), "GET", "/v1/sessions", None).await;
    let erase = send(state, "DELETE", "/v1/sessions/9", None).await;
    assert_eq!(provision.1["session_id"], "9", "{}", provision.1);
    assert_eq!(list["data"][0]["session_id"], "9", "{list}");
    assert_eq!(erase.1["session_id"], "9", "{}", erase.1);
    // A page names its space in `meta`.
    vec![provision, (list_status, list["meta"].clone()), erase]
}

#[tokio::test]
async fn memories_session_projects_bare_resource() {
    let (addr, script) = spawn_scripted_mock(Script::default()).await;
    let state = EdgeState::with_resolver(config(addr), Arc::new(DelegatingResolver));
    let path = format!("/v1/sessions/{}", u64::MAX);
    let (status, headers, body) = send_with_headers(state, "GET", &path, None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(!headers["x-request-id"].is_empty());
    assert_eq!(
        body,
        serde_json::json!({
            "session_id": u64::MAX.to_string(),
            "title": "Planning",
            "memory_count": 17,
            "created_at": 100,
            "last_active": 200,
        })
    );
    assert_eq!(script.opcodes(), [Opcode::SessionGetReq.as_u16()]);
    let request = sent::<SessionGetRequest>(&script, Opcode::SessionGetReq);
    assert_eq!(request.session_id, u64::MAX);
    let actor = request.act_as.expect("delegated session read");
    assert_eq!(actor.namespace, "acme");
    assert_eq!(actor.space, "support-bot");
}

#[tokio::test]
async fn list_pages_outside_brains_ceiling_are_refused_before_dispatch() {
    let (addr, script) = spawn_scripted_mock(Script::default()).await;
    let state = mock_state_for(addr);
    for (route, ceiling) in [
        ("/v1/sessions", "1..=1000"),
        ("/v1/spaces", "1..=1000"),
        ("/v1/schemas", "1..=1000"),
    ] {
        for limit in ["0", "1001", "4294967295"] {
            let path = format!("{route}?limit={limit}");
            let (status, headers, body) =
                send_with_headers(state.clone(), "GET", &path, None).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{path}: {body}");
            assert_eq!(headers["content-type"], "application/problem+json");
            assert!(
                body["detail"].as_str().unwrap().contains(ceiling),
                "{path}: {body}"
            );
        }
    }
    assert_eq!(script.opcodes(), Vec::<u16>::new());
}

#[tokio::test]
async fn memories_session_refuses_invalid_and_foreign_ids() {
    let (addr, script) = spawn_scripted_mock(Script::default()).await;
    let state = mock_state_for(addr);
    for raw in ["abc", "+42", "-1", "08", "18446744073709551616", "%FF"] {
        let path = format!("/v1/sessions/{raw}");
        let (status, headers, body) = send_with_headers(state.clone(), "GET", &path, None).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{raw}: {body}");
        assert_eq!(headers["content-type"], "application/problem+json");
        assert_eq!(body["code"], "request.invalid");
        assert!(
            body["detail"].as_str().unwrap().starts_with("id:"),
            "{body}"
        );
        assert_eq!(body["trace_id"], headers["x-request-id"].to_str().unwrap());
    }
    assert_eq!(script.opcodes(), Vec::<u16>::new());

    for session in [91, u64::MAX] {
        let path = format!("/v1/sessions/{session}");
        let (status, headers, body) = send_with_headers(state.clone(), "GET", &path, None).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{session}: {body}");
        assert_eq!(headers["content-type"], "application/problem+json");
        assert_eq!(body["code"], "resource.not_found");
        assert_eq!(body["instance"], "/v1/sessions/{id}");
        assert_eq!(body["trace_id"], headers["x-request-id"].to_str().unwrap());
        assert_eq!(
            body["detail"],
            format!("session not found: session {session} does not exist")
        );
        assert!(body.get("session_id").is_none(), "{body}");
    }
    assert_eq!(script.opcodes(), [Opcode::SessionGetReq.as_u16(); 2]);
}

#[tokio::test]
async fn session_mutations_use_fresh_native_request_identity() {
    let state = mock_state().await;
    for (method, path, body, expected) in [
        (
            "POST",
            "/v1/sessions",
            r#"{"session_id":"9"}"#,
            StatusCode::CREATED,
        ),
        ("DELETE", "/v1/sessions/9", "", StatusCode::OK),
    ] {
        let request = Request::builder()
            .method(method)
            .uri(path)
            .header("content-type", "application/json")
            .header("idempotency-key", "caller-key")
            .body(Body::from(body))
            .unwrap();
        let response = brain_edge::app::router(state.clone())
            .oneshot(request)
            .await
            .unwrap();
        assert_eq!(response.status(), expected);
        let bytes = axum::body::to_bytes(response.into_body(), 1 << 20)
            .await
            .unwrap();
        let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["session_id"], "9");
    }
}

/// A self-host key bound by storage id alone has no other name for its space,
/// so sessions name it by that id.
#[tokio::test]
async fn session_responses_name_a_self_hosted_space_by_brain_s_id() {
    let state = mock_state().await;
    for (status, body) in session_responses(state).await {
        assert!(status.is_success(), "{status} {body}");
        assert_eq!(body["space_id"], SESSION_BRAIN_SPACE_UUID, "{body}");
        assert!(body.get("brain_space_id").is_none(), "{body}");
    }
}

/// Under delegation a session's space is named by the id the deployment gave
/// it, as whoami names it; Brain's storage id never appears.
#[tokio::test]
async fn session_responses_name_a_delegated_space_as_whoami_does() {
    let state = EdgeState::with_resolver(config(spawn_mock().await), Arc::new(DelegatingResolver));
    let (status, whoami) = send(state.clone(), "GET", "/v1/whoami", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(whoami["space_id"], "support-bot");
    for (status, body) in session_responses(state).await {
        assert!(status.is_success(), "{status} {body}");
        assert_eq!(body["space_id"], whoami["space_id"], "{body}");
        assert!(
            !body.to_string().contains(SESSION_BRAIN_SPACE_UUID),
            "{body}"
        );
    }
}

#[tokio::test]
async fn capabilities_maps_shard_flags() {
    let state = mock_state().await;
    let (status, body) = send(state, "GET", "/v1/capabilities", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["rerank"], true);
    assert_eq!(body["llm_extractor"], false);
    assert_eq!(body["vector_dim"], 384);
}

#[tokio::test]
async fn passthrough_receipt_in_body_and_header() {
    let state = mock_state().await;
    let (status, headers, body) = send_with_headers(
        state,
        "POST",
        "/v1/memories",
        Some(r#"{"text":"remember this"}"#),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["memory_id"], "12345");
    assert_eq!(body["was_deduplicated"], false);
    assert_eq!(body["auto_edges_added"], 2);
    let receipt = &body["receipt"];
    let id = headers["brain-server-request-id"].to_str().unwrap();
    assert_eq!(id.len(), 32);
    assert!(
        id.bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    );
    assert_eq!(receipt["server_request_id"], id);
    assert_eq!(receipt["op"], "encode");
    assert!(receipt.get("namespace").is_none(), "{receipt}");
    assert!(receipt.get("space").is_none(), "{receipt}");
    assert_eq!(receipt["memories_written"], 1);
    assert_eq!(receipt["stages_us"], serde_json::json!({"respond": 4}));
    assert_eq!(receipt["outcome"], serde_json::json!({"kind": "ok"}));
    assert!(receipt.get("rows_scanned").is_none(), "{receipt}");

    let (status, headers, body) =
        send_with_headers(mock_state().await, "POST", "/v1/recall", Some(RECALL_BODY)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let id = headers["brain-server-request-id"].to_str().unwrap();
    assert_eq!(id.len(), 32);
    assert_eq!(body["receipt"]["server_request_id"], id);
    assert_eq!(body["receipt"]["op"], "recall");
    assert_eq!(body["receipt"]["outcome"], json!({"kind": "ok"}));
}

/// Drive a recall through the real router and return what Brain was sent.
///
/// The mock's reply is canned, so the answer cannot show whether the caller's
/// bound survived the trip. The request can.
async fn recall_sent(body: &str) -> (StatusCode, Vec<RecallRequest>) {
    let (brain_addr, log) = spawn_recall_mock().await;
    let state = EdgeState::with_resolver(config(brain_addr), Arc::new(DelegatingResolver));
    let resp = brain_edge::app::router(state)
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/recall")
                .header("content-type", "application/json")
                .body(Body::from(body.to_owned()))
                .expect("build request"),
        )
        .await
        .expect("router response");
    let status = resp.status();
    let sent = log.lock().expect("recall log").clone();
    (status, sent)
}

/// A bound within the engine maximum reaches Brain unchanged.
#[tokio::test]
async fn recall_forwards_max_results_within_engine_limit() {
    let (status, sent) = recall_sent(r#"{"query":"dark mode","max_results":25}"#).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(sent.len(), 1, "exactly one recall reached Brain");
    assert_eq!(
        sent[0].max_results, 25,
        "the bound is within the engine maximum",
    );
}

/// An omitted `max_results` sends the SDK builder's own default, not zero.
///
/// The edge sets the field only when the body carries one, so the number on the
/// wire is `RecallBuilder`'s default of 10. That it is 10 rather than 0 matters:
/// the engine reads 0 as "use the server default" and would resolve it to a
/// much larger page, so a caller omitting the field is NOT asking for that.
#[tokio::test]
async fn recall_omitted_max_results_sends_the_builder_default() {
    let (status, sent) = recall_sent(r#"{"query":"dark mode"}"#).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(sent.len(), 1, "exactly one recall reached Brain");
    assert!(sent[0].include_graph);
    assert_eq!(
        sent[0].max_results, 10,
        "an omitted bound travels as the builder's default, never as 0",
    );
}

/// A said-at window reaches Brain with exactly the bounds the body names, as
/// signed nanoseconds; a body without one sends none.
#[tokio::test]
async fn recall_forwards_the_said_at_window_it_names() {
    let (status, sent) = recall_sent(
        r#"{"query":"what did we decide","time_window":{"from_unix_nanos":-1,"until_unix_nanos":1700000000000000000}}"#,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        sent[0].time_window,
        Some(RecallTimeWindowWire::range(
            Some(-1),
            Some(1_700_000_000_000_000_000)
        ))
    );
    let (status, sent) = recall_sent(
        r#"{"query":"what did we decide on 3/14","time_window":{"reference_unix_nanos":1700000000000000000}}"#,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        sent[0].time_window,
        Some(RecallTimeWindowWire::reference(1_700_000_000_000_000_000))
    );
    let (status, sent) = recall_sent(r#"{"query":"what did we decide"}"#).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(sent[0].time_window, None);
}

/// A window key the API does not define is refused before Brain is called.
#[tokio::test]
async fn recall_refuses_an_unknown_said_at_window_key() {
    let (status, sent) = recall_sent(r#"{"query":"q","time_window":{"at_unix_nanos":1}}"#).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(sent.is_empty(), "nothing reached Brain");
}

#[tokio::test]
async fn memories_recall_forwards_filters_and_projects_question() {
    let (addr, script) = spawn_scripted_mock(Script::default()).await;
    let state = EdgeState::with_resolver(config(addr), Arc::new(DelegatingResolver));
    let (status, headers, problem) = send_with_headers(
        state.clone(),
        "POST",
        "/v1/recall",
        Some(r#"{"query":"dark mode","session_filter":[8]}"#),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{problem}");
    assert_eq!(headers["content-type"], "application/problem+json");
    assert_eq!(problem["code"], "validation.failed");
    assert_eq!(script.opcodes(), Vec::<u16>::new());
    let (status, body) = send(
        state,
        "POST",
        "/v1/recall",
        Some(
            r#"{
            "query": "dark mode", "kinds": ["semantic", "episodic"], "speaker": "Ada",
            "entity": "12121212-1212-1212-1212-121212121212", "state": "superseded",
            "session_filter": ["8"], "max_results": 4294967295, "include_text": false, "include_trace": true
        }"#,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let request: RecallRequest = sent(&script, Opcode::RecallReq);
    assert_eq!(request.session_filter, Some(vec![8]));
    assert_eq!(
        request.kinds,
        [MemoryKindWire::Semantic, MemoryKindWire::Episodic]
    );
    assert_eq!(request.speaker.as_deref(), Some("Ada"));
    assert_eq!(request.entity, Some([0x12; 16]));
    assert_eq!(request.state, MemoryListStateWire::Superseded);
    assert_eq!(request.max_results, 1_000);
    assert_eq!(
        request.scope,
        brain_db_sdk::wire::types::RecallScopeWire::Space
    );
    let act_as = request.act_as.expect("delegated identity reaches Brain");
    assert_eq!(act_as.namespace, "acme");
    assert_eq!(act_as.space, "support-bot");
    assert!(!request.include_text);
    assert!(request.trace);
    assert_eq!(
        script
            .frames
            .lock()
            .expect("frame log")
            .iter()
            .filter(|frame| frame.opcode != Opcode::Bye.as_u16())
            .map(|frame| frame.opcode)
            .collect::<Vec<_>>(),
        [Opcode::RecallReq.as_u16()]
    );

    let first = &body["memories"][0];
    let second = &body["memories"][1];
    let question = json!({
        "ordinal": 2, "source": "hyde", "text": "How do I enable dark mode?",
        "answer_range": {"start": 0, "end": 9}
    });
    assert_eq!(first["memory_id"], "170");
    assert_eq!(first["session_id"], WIDE_SESSION_DECIMAL);
    assert_eq!(first.get("session_ordinal"), Some(&serde_json::Value::Null));
    assert_eq!(
        second["session_id"],
        serde_json::Value::Null,
        "a sessionless hit has no session"
    );
    assert_eq!(first["score"], 4.25);
    assert_eq!(second["score"], second["fused_score"]);
    assert_eq!(first["creator"], "Ada");
    assert_eq!(first["lifecycle"]["state"], "current");
    assert_eq!(first["pipeline"]["state"], "settled");
    assert_eq!(first["counts"]["state"], "unknown");
    assert_eq!(first["salience_now"], 0.5);
    assert_eq!(first["exchange"][0]["memory_id"], "170");
    assert!(first["exchange"][0]["text"].is_null());
    assert_eq!(first["matched_question"], question);
    assert_eq!(
        second.get("matched_question"),
        Some(&serde_json::Value::Null)
    );
    assert_eq!(
        body["trace"]["matched_questions"],
        json!([{"memory_id": "170", "question": question}])
    );
}

#[tokio::test]
async fn memories_recall_refuses_bad_filter_and_preserves_problem() {
    for (category, engine_code, expected_status, expected_code) in [
        (
            ErrorCategoryWire::ResourceExhausted,
            ErrorCodeWire::RateLimited,
            StatusCode::TOO_MANY_REQUESTS,
            "rate_limited",
        ),
        (
            ErrorCategoryWire::Unavailable,
            ErrorCodeWire::ShardUnavailable,
            StatusCode::SERVICE_UNAVAILABLE,
            "engine.unavailable",
        ),
    ] {
        let (addr, script) = spawn_scripted_mock(Script::refusing(&ErrorResponse {
            code: engine_code,
            category,
            message: "private engine detail".into(),
            details: None,
            retry_after_ms: Some(1500),
        }))
        .await;
        let state = mock_state_for(addr);
        for (payload, expected) in [
            (r#"{"query":"q","entity":"bad"}"#, "entity"),
            (r#"{"query":"q","state":"active"}"#, "state"),
            (r#"{"query":"q","kinds":["unknown"]}"#, "kinds"),
        ] {
            let (status, headers, body) =
                send_with_headers(state.clone(), "POST", "/v1/recall", Some(payload)).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
            assert_eq!(body["code"], "request.invalid");
            assert!(
                body["detail"]
                    .as_str()
                    .expect("detail")
                    .starts_with(expected)
            );
            assert_eq!(headers["content-type"], "application/problem+json");
            assert_eq!(
                body["trace_id"],
                headers["x-request-id"].to_str().expect("request ID")
            );
            assert!(headers.get("retry-after").is_none());
        }
        for payload in [
            r#"{"query":"q","scope":"namespace"}"#,
            r#"{"query":"q","space":"other"}"#,
        ] {
            let (status, headers, body) =
                send_with_headers(state.clone(), "POST", "/v1/recall", Some(payload)).await;
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
            assert_eq!(body["code"], "validation.failed");
            assert_eq!(headers["content-type"], "application/problem+json");
            assert_eq!(
                body["trace_id"],
                headers["x-request-id"].to_str().expect("request ID")
            );
        }
        assert!(script.frames.lock().expect("frame log").is_empty());

        let (status, headers, body) =
            send_with_headers(state, "POST", "/v1/recall", Some(RECALL_BODY)).await;
        assert_eq!(status, expected_status, "{body}");
        assert_eq!(headers["content-type"], "application/problem+json");
        assert_eq!(headers["retry-after"], "2");
        assert_eq!(body["status"], expected_status.as_u16());
        assert_eq!(body["code"], expected_code);
        assert_eq!(body["instance"], "/v1/recall");
        let id = headers["x-request-id"].to_str().expect("request ID");
        assert_ne!(id, "");
        assert_eq!(body["trace_id"], id);
        assert!(body.get("retry_after").is_none(), "{body}");
        assert_eq!(script.opcodes(), [Opcode::RecallReq.as_u16()]);
    }
}

#[tokio::test]
async fn recall_checked_answer_preserves_every_variant() {
    let state = mock_state().await;
    let ids = json!([u128::MAX.to_string(), "42"]);
    let mut cases = vec![
        (
            "value",
            json!({"state":"value","row":{
                "value":{"type":"claim","value":{"type":"literal","text":"blue"}},"sources":ids
            }}),
        ),
        (
            "list",
            json!({"state":"list","rows":[
                {"value":{"type":"boolean","value":false},"sources":ids},
                {"value":{"type":"statement","value":{"kind":"value",
                    "value":{"type":"unix_nanos","value":1_700_000_000_000_000_001_u64}}},"sources":["42"]}
            ]}),
        ),
        (
            "count",
            json!({"state":"count","count":u64::MAX.to_string(),"sources":ids}),
        ),
        ("absent", json!({"state":"absent"})),
        ("ambiguous", json!({"state":"ambiguous"})),
    ];
    cases.extend(
        [
            "unbound",
            "binding_budget",
            "unavailable",
            "deadline",
            "row_budget",
            "work_budget",
            "frontier_budget",
            "page_budget",
            "source_unavailable",
            "unsupported_projection",
            "premise_unproven",
            "execution",
        ]
        .into_iter()
        .map(|reason| (reason, json!({"state":"incomplete","reason":reason}))),
    );
    for (variant, expected) in cases {
        let request = json!({"query":format!("checked relationship {variant}")}).to_string();
        let (status, response) = send(state.clone(), "POST", "/v1/recall", Some(&request)).await;
        assert_eq!(status, StatusCode::OK, "{variant}: {response}");
        assert_eq!(response.get("checked_answer"), Some(&expected), "{variant}");
    }
}

#[tokio::test]
async fn recall_checked_answer_is_explicitly_null_when_missing() {
    let (status, body) = send(mock_state().await, "POST", "/v1/recall", Some(RECALL_BODY)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body.get("checked_answer"), Some(&serde_json::Value::Null));
}

#[tokio::test]
async fn recall_flattens_streamed_hits() {
    let state = mock_state().await;
    let (status, body) = send(
        state,
        "POST",
        "/v1/recall",
        Some(r#"{"query":"dark mode"}"#),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    // A cue with no declared cell can only be answered as passages: the
    // claim shapes are reachable only when the caller names the cell, and
    // this body has no way to.
    assert_eq!(body["shape"], "passages");
    assert_eq!(body["evidence_complete"], true);
    let mems = body["memories"].as_array().expect("memories array");
    assert_eq!(mems.len(), 2);
    assert_eq!(mems[0]["text"], "first hit");
    assert_eq!(mems[1]["text"], "second hit");
}

#[tokio::test]
async fn recall_hits_carry_ranking_scores_in_brains_order() {
    let state = mock_state().await;
    let (status, body) = send(
        state,
        "POST",
        "/v1/recall",
        Some(r#"{"query":"dark mode"}"#),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let mems = body["memories"].as_array().expect("memories array");
    assert_eq!(mems.len(), 2);

    assert_eq!(mems[0]["text"], "first hit");
    assert_eq!(mems[0]["similarity_score"].as_f64(), Some(0.0));
    assert_eq!(mems[0]["fused_score"].as_f64(), Some(0.0635));
    assert_eq!(mems[0]["rerank_score"].as_f64(), Some(4.25));

    assert_eq!(mems[1]["text"], "second hit");
    assert_eq!(mems[1]["similarity_score"].as_f64(), Some(0.977));
    assert_eq!(mems[1]["fused_score"].as_f64(), Some(0.0312));
    assert!(
        mems[1]
            .get("rerank_score")
            .is_some_and(serde_json::Value::is_null),
        "a hit the reranker did not score carries rerank_score: null: {}",
        mems[1]
    );

    let fused: Vec<f64> = mems
        .iter()
        .map(|m| m["fused_score"].as_f64().expect("fused_score is a number"))
        .collect();
    assert!(
        fused.windows(2).all(|w| w[0] >= w[1]),
        "hits stay in Brain's fused order: {fused:?}"
    );
    let similarity: Vec<f64> = mems
        .iter()
        .map(|m| {
            m["similarity_score"]
                .as_f64()
                .expect("similarity_score is a number")
        })
        .collect();
    assert!(
        similarity[0] < similarity[1],
        "the edge must not re-sort by semantic cosine: {similarity:?}"
    );
}

#[tokio::test]
async fn entity_get_returns_detail() {
    let state = mock_state().await;
    let (status, body) = send(
        state,
        "GET",
        "/v1/entities/07070707-0707-0707-0707-070707070707",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["canonical_name"], "Alice");
    assert_eq!(body["entity_type_id"], 1);
    assert_eq!(body["entity_id"], "07070707-0707-0707-0707-070707070707");
    assert_eq!(body["resolved_from"], serde_json::json!([]));
    assert_eq!(
        body["duplicate_candidates"],
        serde_json::json!(["09090909-0909-0909-0909-090909090909"])
    );
}

#[tokio::test]
async fn entity_resolve_binds_id() {
    let state = mock_state().await;
    let (status, body) = send(
        state,
        "POST",
        "/v1/entities/resolve",
        Some(r#"{"candidate_name":"Alice"}"#),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["outcome"], "resolved");
    assert_eq!(body["tier"], "exact");
    assert_eq!(body["entity_id"], "07070707-0707-0707-0707-070707070707");
}

#[tokio::test]
async fn schema_get_returns_active_version() {
    let state = mock_state().await;
    let (status, body) = send(state, "GET", "/v1/schema", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["namespace"], "people");
    assert_eq!(body["schema_version"], 2);
    assert_eq!(body["schema_document"], "entity Person {}");
}

#[tokio::test]
async fn schema_replace_surfaces_dropped_count() {
    let state = mock_state().await;
    let (status, body) = send(
        state,
        "PUT",
        "/v1/schema",
        Some(r#"{"schema_document":"entity P {}","force_drop_existing":true,"scope":"space"}"#),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["schema_version"], 5);
    assert_eq!(body["dropped_count"], 12);
}

#[tokio::test]
async fn relation_list_rows_carry_identity_direction_rule_and_evidence() {
    let state = mock_state().await;
    let (status, body) = send(
        state,
        "GET",
        "/v1/entities/11111111-1111-1111-1111-111111111111/relations?direction=from",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["count"], 2);
    let rels = body["relations"].as_array().expect("relations array");
    assert_eq!(rels[0]["relation_type"], "tenant:knows");
    assert!(rels[0]["open_label"].is_null());
    assert_eq!(rels[0]["symmetric"], false);
    assert_eq!(
        rels[0]["evidence"],
        json!({"count": 1, "sources": [
            {"memory_id": INSPECT_MEMORY_ID.to_string(), "assertion_id": null}
        ], "assertion_times": []})
    );
    assert_eq!(rels[1]["relation_type"], "brain:related_to");
    assert_eq!(
        rels[1]["open_label"],
        json!({
            "text": "works there with",
            "definition": "collaborate with on assigned work",
            "role": {"slot": "participant"},
            "source_role": {"slot": "subject"},
            "predicate_id": 17
        })
    );
    assert_eq!(rels[1]["symmetric"], true);
    assert_eq!(rels[1]["evidence"]["count"], 2);
    assert_eq!(
        rels[1]["evidence"]["assertion_times"],
        json!([cited_assertion_time_json(9 << 16, 0)])
    );
    assert_eq!(
        rels[1]["evidence"]["sources"][0],
        json!({
            "memory_id": INSPECT_MEMORY_ID.to_string(),
            "assertion_id": {
                "memory_id": INSPECT_MEMORY_ID.to_string(),
                "generation": DERIVATION_GENERATION.to_string(),
                "ordinal": 1
            }
        })
    );
    assert_eq!(
        rels[1]["relation_id"],
        "2e2e2e2e-2e2e-2e2e-2e2e-2e2e2e2e2e2e"
    );
    for row in rels {
        assert!(row["record"]["chain_root"].is_string());
        for gone in ["label", "assertion_id", "ordinal"] {
            assert!(row.get(gone).is_none(), "{gone}");
        }
    }
    let keys = |row: &serde_json::Value| {
        row.as_object()
            .expect("relation row")
            .keys()
            .cloned()
            .collect::<Vec<_>>()
    };
    assert_eq!(keys(&rels[0]), keys(&rels[1]), "one row shape");
    assert_eq!(rels[0]["polarity"], "negative");
    assert_eq!(rels[0]["modality"], "scheduled");
    assert_eq!(
        rels[0]["from_entity"],
        "11111111-1111-1111-1111-111111111111"
    );
}

#[tokio::test]
async fn enumerated_request_values_accept_only_their_names() {
    // A number, a capitalised name or an alternate spelling is refused before
    // Brain is asked.
    for path in [
        "/v1/relations/11111111-1111-1111-1111-111111111111?reason=2",
        "/v1/relations/11111111-1111-1111-1111-111111111111?reason=UserRequest",
        "/v1/statements/20202020-2020-2020-2020-202020202020?reason=4",
    ] {
        let (status, _) = send(mock_state().await, "DELETE", path, None).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{path}");
    }
    let (status, _) = send(
        mock_state().await,
        "GET",
        "/v1/entities/11111111-1111-1111-1111-111111111111/relations?direction=outgoing",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn relation_list_to_returns_incoming_edge_qualifiers() {
    // The `to`/incoming branch (RelationListToReq) — the one ports.rs never
    // reaches. Same shape as `from`, dispatched through the other wire op.
    let state = mock_state().await;
    let (status, body) = send(
        state,
        "GET",
        "/v1/entities/12121212-1212-1212-1212-121212121212/relations?direction=to",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["count"], 1);
    let rels = body["relations"].as_array().expect("relations array");
    assert_eq!(rels[0]["to_entity"], "12121212-1212-1212-1212-121212121212");
    assert_eq!(rels[0]["polarity"], "negative");
    assert_eq!(rels[0]["modality"], "scheduled");
}

#[tokio::test]
async fn memory_http_contract_list_preserves_both_clocks() {
    let state = mock_state().await;
    let (status, body) = send(state, "GET", "/v1/memories?ids=3", None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let row = &body["data"][0];
    assert_eq!(row["memory_id"], "3");
    assert_eq!(row["ingested_at"], "10");
    assert_eq!(row["created_at"], source_minute_json());
    assert!(row.get("created_at_unix_nanos").is_none(), "{row}");
    assert!(row.get("occurred_at_unix_nanos").is_none(), "{row}");
}

#[tokio::test]
async fn memories_history_projects_order_cursor_and_truncation() {
    let (addr, script) = spawn_scripted_mock(Script::default()).await;
    let state = EdgeState::with_resolver(config(addr), Arc::new(DelegatingResolver));
    let memory_id = !u128::from(u16::MAX);
    let path = format!("/v1/memories/{memory_id}/history");
    let cutoff = u64::MAX - 3;
    let (status, headers, first) = send_with_headers(state.clone(), "GET", &path, None).await;
    assert_eq!(status, StatusCode::OK, "{first}");
    assert!(!headers["x-request-id"].is_empty());
    assert_eq!(headers["brain-server-request-id"].as_bytes().len(), 32);
    assert_eq!(
        first,
        json!({
            "data": [
                {
                    "at": cutoff + 1,
                    "change": "fact_retracted",
                    "object_id": "12121212-1212-1212-1212-121212121212",
                    "by_memory": "131072",
                    "actor": "34343434-3434-3434-3434-343434343434",
                    "actor_kind": "subject"
                },
                {"at": cutoff + 2, "change": "linked", "actor_kind": "extraction"}
            ],
            "meta": {
                "next_cursor": "0aff",
                "truncated_before": cutoff
            }
        })
    );
    let cursor = first["meta"]["next_cursor"]
        .as_str()
        .expect("history cursor");
    let path = format!("{path}?limit=100&cursor={cursor}");
    let (status, _, next) = send_with_headers(state, "GET", &path, None).await;
    assert_eq!(status, StatusCode::OK, "{next}");
    assert_eq!(
        next,
        json!({
            "data": [{
                "at": cutoff + 3,
                "change": "superseded",
                "by_memory": "196608"
            }],
            "meta": { "truncated_before": cutoff }
        })
    );
    assert_eq!(script.opcodes(), [Opcode::MemoryHistoryReq.as_u16(); 2]);
    for (frame, (limit, cursor)) in script
        .frames()
        .iter()
        .zip([(50, vec![]), (100, vec![10, 255])])
    {
        assert_eq!(
            from_cbor_bytes::<MemoryHistoryRequest>(request_body(frame)).expect("decode history"),
            MemoryHistoryRequest {
                memory_id,
                limit,
                cursor,
                act_as: Some(ActAs {
                    namespace: "acme".into(),
                    space: "support-bot".into(),
                    subject: String::new(),
                    grant: 0,
                }),
            }
        );
    }
}

#[tokio::test]
async fn memories_history_refuses_limit_cursor_and_foreign_id() {
    let refusal = ErrorResponse {
        code: ErrorCodeWire::MemoryNotFound,
        category: ErrorCategoryWire::NotFound,
        message: "memory is unavailable".into(),
        details: None,
        retry_after_ms: None,
    };
    let (addr, script) = spawn_scripted_mock(Script::refusing(&refusal)).await;
    let state = mock_state_for(addr);
    for (suffix, field) in [
        ("?limit=0", "limit"),
        ("?limit=101", "limit"),
        ("?limit=-1", "limit"),
        ("?cursor=", "cursor"),
        ("?cursor=f", "cursor"),
        ("?cursor=zz", "cursor"),
    ] {
        let path = format!("/v1/memories/65536/history{suffix}");
        let (status, headers, body) = send_with_headers(state.clone(), "GET", &path, None).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{path}: {body}");
        assert_eq!(headers["content-type"], "application/problem+json");
        assert_eq!(body["code"], "request.invalid");
        assert!(body.get("data").is_none());
        assert!(body.get("meta").is_none());
        let request_id = headers["x-request-id"].to_str().expect("request ID");
        assert_ne!(request_id, "");
        assert_eq!(body["trace_id"], request_id);
        assert!(
            body["detail"].as_str().expect("detail").starts_with(field),
            "{body}"
        );
    }
    assert_eq!(script.opcodes(), Vec::<u16>::new());

    for memory in [65_536, 131_072] {
        let path = format!("/v1/memories/{memory}/history?limit=1");
        let (status, headers, body) = send_with_headers(state.clone(), "GET", &path, None).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{path}: {body}");
        assert_eq!(headers["content-type"], "application/problem+json");
        assert_eq!(body["code"], "resource.not_found");
        assert_eq!(body["instance"], "/v1/memories/{id}/history");
        assert!(body.get("data").is_none());
        assert!(body.get("meta").is_none());
        let request_id = headers["x-request-id"].to_str().expect("request ID");
        assert_ne!(request_id, "");
        assert_eq!(body["trace_id"], request_id);
        assert_eq!(body["engine_code"], "memory_not_found");
    }
    assert_eq!(script.opcodes(), [Opcode::MemoryHistoryReq.as_u16(); 2]);

    let invalid_cursor = ErrorResponse {
        code: ErrorCodeWire::InvalidArgument,
        category: ErrorCategoryWire::Validation,
        message: "cursor is invalid for this memory and operation".into(),
        details: None,
        retry_after_ms: None,
    };
    let (addr, script) = spawn_scripted_mock(Script::refusing(&invalid_cursor)).await;
    let (status, headers, body) = send_with_headers(
        mock_state_for(addr),
        "GET",
        "/v1/memories/65536/history?cursor=cafe",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(headers["content-type"], "application/problem+json");
    assert_eq!(body["code"], "request.invalid");
    let request_id = headers["x-request-id"].to_str().expect("request ID");
    assert_ne!(request_id, "");
    assert_eq!(body["trace_id"], request_id);
    assert_eq!(
        sent::<MemoryHistoryRequest>(&script, Opcode::MemoryHistoryReq).cursor,
        [0xca, 0xfe]
    );
}

#[tokio::test]
async fn memories_similar_forwards_rank_and_nullable_speaker_filter() {
    for (query, limit, min_score, same_speaker) in [
        (
            "?limit=100&min_score=0.5&same_speaker=true",
            100,
            Some(0.5),
            true,
        ),
        ("", 10, None, false),
    ] {
        let (addr, script) = spawn_scripted_mock(Script::default()).await;
        let state = EdgeState::with_resolver(config(addr), Arc::new(DelegatingResolver));
        let path = format!("/v1/memories/{}/similar{query}", u128::MAX);
        let (status, headers, body) = send_with_headers(state, "GET", &path, None).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert!(!headers["x-request-id"].is_empty());
        assert_eq!(headers["brain-server-request-id"].as_bytes().len(), 32);
        assert_eq!(script.opcodes(), [Opcode::MemorySimilarReq.as_u16()]);
        assert_eq!(
            sent::<MemorySimilarRequest>(&script, Opcode::MemorySimilarReq),
            MemorySimilarRequest {
                memory_id: u128::MAX,
                limit: Some(limit),
                min_score,
                same_speaker,
                act_as: Some(ActAs {
                    namespace: "acme".into(),
                    space: "support-bot".into(),
                    subject: String::new(),
                    grant: 0,
                }),
            }
        );
        assert_eq!(body.as_object().expect("similar page").len(), 2);
        assert_eq!(body["meta"], json!({ "incomplete": true }));
        let rows = body["data"].as_array().expect("similar rows");
        assert_eq!(rows.len(), 2);
        for (row, (id, score)) in rows
            .iter()
            .zip([(u128::MAX - 1, 0.875), (u128::MAX - 2, 0.625)])
        {
            assert_eq!(row["memory_id"], id.to_string());
            assert_eq!(row["score"], score);
            assert_eq!(row["space_id"], "support-bot");
            assert_eq!(row.get("speaker"), Some(&serde_json::Value::Null));
            assert_eq!(row["text"], "row");
            assert_eq!(row["session_id"], WIDE_SESSION_DECIMAL);
            assert_eq!(row["session_ordinal"], 4);
            assert!(row.get("memory").is_none(), "{row}");
        }
    }
}

#[tokio::test]
async fn memories_similar_refuses_invalid_score_limit_and_foreign_id() {
    const SIMILAR_ROUTE: &str = "/v1/memories/{id}/similar";

    let refusal = ErrorResponse {
        code: ErrorCodeWire::MemoryNotFound,
        category: ErrorCategoryWire::NotFound,
        message: "memory is unavailable".into(),
        details: None,
        retry_after_ms: None,
    };
    let (addr, script) = spawn_scripted_mock(Script::refusing(&refusal)).await;
    let state = mock_state_for(addr);
    for (id, query, field) in [
        ("1", "?limit=0", "limit"),
        ("1", "?limit=101", "limit"),
        ("1", "?limit=-1", "limit"),
        ("1", "?min_score=-0.01", "min_score"),
        ("1", "?min_score=1.00000001", "min_score"),
        ("1", "?min_score=NaN", "min_score"),
        ("1", "?min_score=inf", "min_score"),
        ("+1", "", "id"),
        ("340282366920938463463374607431768211456", "", "id"),
    ] {
        let path = format!("/v1/memories/{id}/similar{query}");
        let (status, headers, body) = send_with_headers(state.clone(), "GET", &path, None).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{path}: {body}");
        assert_eq!(headers["content-type"], "application/problem+json");
        assert_eq!(body["code"], "request.invalid");
        assert!(
            body["detail"].as_str().expect("detail").starts_with(field),
            "{body}"
        );
    }
    assert_eq!(script.opcodes().len(), 0);

    for (id, case) in [(91, "missing"), (94, "foreign")] {
        let path = format!("/v1/memories/{id}/similar?limit=1&min_score=1");
        let (status, headers, body) = send_with_headers(state.clone(), "GET", &path, None).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{case}: {body}");
        assert_eq!(headers["content-type"], "application/problem+json");
        let request_id = headers["x-request-id"].to_str().expect("request ID");
        assert_ne!(request_id, "");
        assert_eq!(
            body["type"],
            "https://errors.arc-labs.ai/resource/not-found"
        );
        assert_eq!(body["title"], "Not Found");
        assert_eq!(body["status"], 404);
        assert_eq!(body["code"], "resource.not_found");
        assert_eq!(body["detail"], "memory is unavailable");
        assert_eq!(body["instance"], SIMILAR_ROUTE);
        assert_eq!(body["trace_id"], request_id);
        assert_eq!(body["engine_code"], "memory_not_found");
        assert!(body.get("errors").is_none(), "{body}");
        assert_eq!(
            body["receipt"]["outcome"],
            json!({"kind": "refused", "code": "memory_not_found"})
        );
    }
    assert_eq!(script.opcodes(), [Opcode::MemorySimilarReq.as_u16(); 2]);
    let ids: Vec<_> = script
        .frames()
        .iter()
        .map(|frame| {
            from_cbor_bytes::<MemorySimilarRequest>(request_body(frame))
                .expect("decode similar")
                .memory_id
        })
        .collect();
    assert_eq!(ids, [91, 94]);
}

#[tokio::test]
async fn memories_related_lists_each_memory_once_with_its_shared_ids_and_count_exactness() {
    let (addr, script) = spawn_scripted_mock(Script::default()).await;
    let state = EdgeState::with_resolver(config(addr), Arc::new(DelegatingResolver));
    let path = format!("/v1/memories/{MAX_LIFECYCLE_TEST_MEMORY_ID}/related");
    let (status, headers, body) = send_with_headers(state.clone(), "GET", &path, None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(!headers["x-request-id"].is_empty());
    assert_eq!(headers["brain-server-request-id"].as_bytes().len(), 32);
    assert_eq!(body["meta"], json!({}));
    let groups = body["data"].as_array().expect("related groups");
    assert_eq!(groups.len(), 2);
    let entity = &groups[0];
    assert_eq!(entity["group"], "shared_entity");
    assert_eq!(entity["count"], 3);
    assert_eq!(entity["count_exact"], false);
    let items = entity["items"].as_array().expect("entity items");
    assert_eq!(items.len(), 1, "a related memory is listed once per group");
    let item = &items[0];
    assert_eq!(
        item["memory_id"],
        (MAX_LIFECYCLE_TEST_MEMORY_ID - (1 << 16)).to_string()
    );
    assert_eq!(item["space_id"], "support-bot");
    assert_eq!(
        item["via"],
        json!([
            "12121212-1212-1212-1212-121212121212",
            "34343434-3434-3434-3434-343434343434",
        ])
    );
    assert_eq!(item["session_id"], WIDE_SESSION_DECIMAL);
    assert_eq!(item["session_ordinal"], 4);
    assert_eq!(entity["next_cursor"], "cafe");
    assert_eq!(groups[1]["group"], "same_exchange");
    assert_eq!(groups[1]["count"], 2);
    assert_eq!(groups[1]["next_cursor"], "01ff");
    assert_eq!(
        groups[1]["items"][0]["memory_id"],
        (7_u128 << 16).to_string()
    );
    assert_eq!(groups[1]["count_exact"], true);
    assert_eq!(groups[1]["items"][0]["via"], json!([]));

    let cursor = entity["next_cursor"].as_str().expect("entity cursor");
    let path = format!("{path}?group=shared_entity&limit=1&cursor={cursor}");
    let (status, _, body) = send_with_headers(state, "GET", &path, None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["meta"], json!({}));
    let groups = body["data"].as_array().expect("continued groups");
    assert_eq!(groups.len(), 1);
    assert_eq!(groups[0]["group"], "shared_entity");
    assert_eq!(groups[0]["count"], 3);
    assert_eq!(
        groups[0]["items"][0]["memory_id"],
        (8_u128 << 16).to_string()
    );
    assert!(groups[0].get("next_cursor").is_none());

    assert_eq!(script.opcodes(), [Opcode::MemoryRelatedReq.as_u16(); 2]);
    for (frame, (limit, group, cursor)) in script.frames().iter().zip([
        (5, None, vec![]),
        (
            1,
            Some(MemoryRelatedGroupKind::SharedEntity),
            vec![0xca, 0xfe],
        ),
    ]) {
        assert_eq!(
            from_cbor_bytes::<MemoryRelatedRequest>(request_body(frame)).expect("decode related"),
            MemoryRelatedRequest {
                memory_id: MAX_LIFECYCLE_TEST_MEMORY_ID,
                limit,
                group,
                cursor,
                act_as: Some(ActAs {
                    namespace: "acme".into(),
                    space: "support-bot".into(),
                    subject: String::new(),
                    grant: 0,
                }),
            }
        );
    }
}

#[tokio::test]
async fn memories_related_refuses_ungrouped_cursor_and_foreign_id() {
    let refusal = ErrorResponse {
        code: ErrorCodeWire::MemoryNotFound,
        category: ErrorCategoryWire::NotFound,
        message: "memory is unavailable".into(),
        details: None,
        retry_after_ms: None,
    };
    let (addr, script) = spawn_scripted_mock(Script::refusing(&refusal)).await;
    let state = mock_state_for(addr);
    for suffix in [
        "?cursor=cafe",
        "?limit=0",
        "?limit=101",
        "?group=unknown",
        "?group=shared_entity&cursor=zz",
    ] {
        let path = format!("/v1/memories/65536/related{suffix}");
        let (status, headers, body) = send_with_headers(state.clone(), "GET", &path, None).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{path}: {body}");
        assert_eq!(headers["content-type"], "application/problem+json");
        assert_eq!(body["code"], "request.invalid");
        if suffix == "?cursor=cafe" {
            assert_eq!(body["detail"], "cursor: requires group");
        }
    }
    assert_eq!(script.opcodes(), Vec::<u16>::new());

    let (status, headers, body) =
        send_with_headers(state, "GET", "/v1/memories/65536/related", None).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(headers["content-type"], "application/problem+json");
    assert_eq!(body["code"], "resource.not_found");
    assert_eq!(
        body["trace_id"],
        headers["x-request-id"].to_str().expect("request ID")
    );
    assert_eq!(script.opcodes(), [Opcode::MemoryRelatedReq.as_u16()]);
}

#[tokio::test]
async fn memory_http_contract_inspect_and_recall_preserve_linked_assertions() {
    let (addr, mock) = spawn_scripted_mock(Script::default()).await;
    let state = EdgeState::with_resolver(config(addr), Arc::new(SluggedResolver));
    let memory_id = INSPECT_MEMORY_ID.to_string();
    let path = format!("/v1/memories/{memory_id}/inspect?trace=true");
    let (status, inspected) = send(state.clone(), "GET", &path, None).await;
    assert_eq!(status, StatusCode::OK, "{inspected}");
    assert_eq!(inspected["memory_id"], memory_id);
    assert_eq!(inspected["text"], ASSERTION_UTTERANCE);
    let mut source = inspection_source_json();
    source["segments"] = json!([]);
    assert_eq!(inspected["source_context"], source);
    assert!(
        inspected["sections"]["links"]["items"].is_array(),
        "{inspected}"
    );
    let request: MemoryInspectRequest = sent(&mock, Opcode::MemoryInspectReq);
    assert_eq!(request.memory_id, INSPECT_MEMORY_ID);
    assert!(request.trace);
    assert_eq!(
        request.act_as.expect("delegated inspect").space,
        NAMED_KEY_SPACE
    );

    let (status, progress) = send(state.clone(), "GET", "/v1/spaces/notes/status", None).await;
    assert_eq!(status, StatusCode::OK, "{progress}");
    let schema_generation = &progress["schema_rederivation"]["schema_generation_id"];
    assert_eq!(*schema_generation, "ab".repeat(32));
    let view = &inspected["assertion_inspect"];
    assert_inspected_assertions(view, schema_generation, &memory_id);
    assert_recalled_assertions(&state, &mock, &memory_id, &view["assertions"]["rows"][1]).await;
}

fn assert_inspected_assertions(
    view: &serde_json::Value,
    schema_generation: &serde_json::Value,
    memory_id: &str,
) {
    assert_eq!(view["assertions"]["total"], 2);
    assert!(view["assertions"].get("next").is_none());
    let assertions = view["assertions"]["rows"].as_array().expect("assertions");
    assert_eq!(assertions.len(), 2);
    let receipt = &view["receipt"];
    assert_eq!(&receipt["schema_generation_id"], schema_generation);
    assert_eq!(receipt["detect"], json!({"failed": "deferred"}));
    let compose = &receipt["compose"]["completed"]["outcomes"];
    let admit = &receipt["admit"]["completed"]["outcomes"];
    for stage in [compose, admit] {
        assert_eq!(stage["total"], 65);
        assert!(stage["next"].is_string());
        assert_eq!(stage["rows"].as_array().expect("receipt rows").len(), 64);
    }
    assert_eq!(
        compose["rows"][63],
        json!({"ordinal": 63, "outcome": "decoded"})
    );
    assert_eq!(
        admit["rows"][63],
        json!({"ordinal": 63, "disposition": {"dropped": "invalid_role_shape"}})
    );
    for (ordinal, row) in assertions.iter().enumerate() {
        let id =
            json!({"memory_id": memory_id, "generation": "9007199254740993", "ordinal": ordinal});
        assert_eq!(row["assertion_id"], id);
        assert_eq!(&row["schema_generation_id"], schema_generation);
        assert_eq!(admit["rows"][ordinal]["disposition"]["admitted"], id);
    }
    let earlier = &assertions[0];
    let promoted = &assertions[1];
    let target = &earlier["assertion_id"];
    let anchor = json!({"target": target, "relation": "after", "offset": {"exact": "P2D"}});
    let time = json!({
        "text": "Thursday", "span": {"start": 43, "end": 51}, "value": "2022-11-10",
        "precision": "day", "zone": "floating", "approximate": false, "anchor": anchor,
        "explanation": {
            "precision": "Thursday identifies a day", "anchor": "Two days after the first check",
            "reference": "said_at"
        }
    });
    let quantity = json!({
        "value": {"value": "2"}, "unit": {"text": "racks", "code": null},
        "property": "count", "of": null, "bound": "at_least",
        "subset_of": {"assertion": target, "ordinal": 0}, "inferred": false, "derived": false,
        "spans": {"value": {"start": 35, "end": 36}, "unit": {"start": 37, "end": 42}, "of": null}
    });
    assert_eq!(earlier["time"]["value"], "2022-11-08");
    assert!(
        earlier
            .get("property")
            .is_some_and(serde_json::Value::is_null),
        "{earlier}"
    );
    let total = &earlier["circumstances"][0]["value"]["quantity"];
    assert_eq!(total["value"], json!({"value": "5"}));
    assert!(total["subset_of"].is_null(), "{total}");
    assert_eq!(
        *promoted,
        json!({
            "assertion_id": {"memory_id": memory_id, "generation": "9007199254740993", "ordinal": 1},
            "schema_generation_id": schema_generation,
            "text": "rechecked 2 racks Thursday",
            "span": {"start": 25, "end": 51},
            "kind": "event",
            "predicate": {
                "base_form": "recheck", "definition": "examine again for faults", "text": "rechecked",
                "span": {"start": 25, "end": 34}, "lang": "en", "resolution": "open",
                "symmetric": false
            },
            "roles": [],
            "circumstances": [
                {"slot": "quantity", "value": {"quantity": quantity}, "citation": {"span": {"start": 35, "end": 42}}, "reference": null},
                {"slot": "time", "value": {"time": time}, "citation": {"span": {"start": 43, "end": 51}}, "reference": null}
            ],
            "polarity": "positive", "modality": "actual", "recurrence": "single",
            "property": {"name": "rack count", "values": "one"},
            "attribution": [], "links": [{"kind": "part_of", "target": target}],
            "nested": true, "fallback": "open", "time": time
        })
    );
}

async fn assert_recalled_assertions(
    state: &EdgeState,
    mock: &Script,
    memory_id: &str,
    promoted: &serde_json::Value,
) {
    let anchor = &promoted["time"]["anchor"];
    for (include_trace, include_text) in [(false, true), (true, true), (true, false)] {
        let mut query = json!({"query": ASSERTION_UTTERANCE, "include_text": include_text});
        if include_trace {
            query["include_trace"] = json!(true);
        }
        let query = query.to_string();
        let (status, recalled) = send(state.clone(), "POST", "/v1/recall", Some(&query)).await;
        assert_eq!(status, StatusCode::OK, "{recalled}");
        assert_eq!(recalled.get("trace").is_some(), include_trace, "{recalled}");
        let frames = mock.frames();
        let last_recall = frames
            .iter()
            .rfind(|frame| frame.opcode == Opcode::RecallReq.as_u16())
            .expect("recall reached Brain");
        let request: RecallRequest =
            from_cbor_bytes(request_body(last_recall)).expect("decode recall");
        assert_eq!(request.trace, include_trace);
        assert_eq!(request.include_text, include_text);
        assert_eq!(
            request.act_as.expect("scoped recall").space,
            NAMED_KEY_SPACE
        );
        let hit = &recalled["memories"][0];
        let member = &hit["exchange"][0];
        for row in [hit, member] {
            assert_eq!(row["memory_id"], memory_id);
            assert_eq!(row["created_at"], source_minute_json());
            assert_eq!(row["ingested_at"], "9007199254740995");
            let assertion = &row["assertion"];
            assert_eq!(assertion["id"], promoted["assertion_id"]);
            let time = &assertion["time"];
            for (bound, day) in [("start", 10), ("end", 11)] {
                let civil = brain_db_sdk::wire::types::CivilDateTime {
                    day,
                    minute: 0,
                    ..SOURCE_CIVIL
                };
                assert_eq!(time[bound], json!({"known": {"civil": civil}}));
            }
            assert_eq!(time["precision"], promoted["time"]["precision"]);
            assert_eq!(time["span"], promoted["time"]["span"]);
            assert_eq!(&time["anchor"], anchor);
            if include_text {
                assert_eq!(time["text"], "Thursday");
            } else {
                assert!(time.get("text").is_none(), "{time}");
            }
        }
        assert_eq!(member["matched"], true);
        let neighbour = &hit["exchange"][1];
        assert_eq!(neighbour["memory_id"], "171");
        assert_eq!(neighbour["matched"], false);
        assert_eq!(neighbour["ingested_at"], "2");
        assert!(neighbour.get("created_at").is_none(), "{neighbour}");
        assert!(neighbour.get("assertion").is_none(), "{neighbour}");

        let unresolved = &recalled["memories"][1];
        for row in [unresolved, &unresolved["exchange"][0]] {
            let id = UNRESOLVED_MEMORY_ID.to_string();
            assert_eq!(row["memory_id"], id);
            assert_eq!(
                row["assertion"]["id"],
                json!({
                    "memory_id": id, "generation": "9007199254740993", "ordinal": 0
                })
            );
            assert_eq!(row["assertion"]["time"]["start"], "unresolved");
            assert_eq!(row["assertion"]["time"]["end"], "unresolved");
            assert!(row.get("created_at").is_none(), "{row}");
        }
    }
}

#[tokio::test]
async fn inspect_receipt_keeps_refusal_details_opened_roles_repeated_repairs_and_total() {
    let (addr, _) = spawn_scripted_mock(Script::default()).await;
    let (status, inspected) = send(
        mock_state_for(addr),
        "GET",
        &format!("/v1/memories/{INSPECT_MEMORY_ID}/inspect?trace=true"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{inspected}");
    let receipt = &inspected["assertion_inspect"]["receipt"];
    assert_eq!(
        receipt["compose"]["completed"]["outcomes"]["rows"][2],
        json!({"ordinal": 2, "outcome": {"rejected": {
            "reason": "noun_phrase_decomposition", "path": "facts[1].roles[0].quote",
            "detail": null
        }}})
    );
    assert_eq!(
        receipt["compose"]["completed"]["outcomes"]["rows"][4],
        json!({"ordinal": 4, "outcome": {"rejected": {
            "reason": "invalid_reference", "path": "facts[3].roles[0]",
            "detail": {
                "kind": "role", "relation": "object", "slot": "subject", "label": "named",
                "words": null, "cause": "uncited"
            }
        }}})
    );
    assert_eq!(
        receipt["compose"]["completed"]["outcomes"]["rows"][5],
        json!({"ordinal": 5, "outcome": {"rejected": {
            "reason": "invalid_reference", "path": "facts[4].links",
            "detail": {"kind": "link", "relation": null, "cause": "no_window_fact"}
        }}})
    );
    assert_eq!(
        receipt["compose"]["completed"]["opened"],
        json!({
            "rows": [
                {"ordinal": 0, "path": "facts[0].roles[0]", "slot": "subject",
                 "label": "described", "key": "description", "words": "standby generator",
                 "cause": "no_identity"},
                {"ordinal": 1, "path": "facts[1].roles[0]", "slot": "subject",
                 "label": "pro_form", "key": null, "words": "They", "cause": "no_referent"}
            ],
            "total": 3,
            "returned": 2
        }),
        "opened roles are one bounded slice, never paged"
    );
    assert_eq!(
        receipt["admit"]["completed"]["outcomes"]["rows"][4],
        json!({"ordinal": 4, "disposition": {"dropped": {"compose_rejected": "invalid_reference"}}})
    );
    assert_eq!(
        receipt["admit"]["completed"]["outcomes"]["rows"][2],
        json!({"ordinal": 2, "disposition": {"dropped": {"compose_rejected": "noun_phrase_decomposition"}}})
    );
    assert_eq!(
        receipt["admit"]["completed"]["outcomes"]["rows"][3],
        json!({"ordinal": 3, "disposition": {"dropped": "self_relation"}}),
        "a fact relating a mention to itself is dropped as a self relation"
    );
    let diagnostics = &receipt["admit"]["completed"]["diagnostics"];
    let repaired =
        json!({"ordinal": 2, "kind": "stringified_field_repaired", "path": "facts[1].time"});
    assert_eq!(diagnostics["rows"][0], repaired);
    assert_eq!(diagnostics["rows"][1], repaired);
    assert_eq!(
        diagnostics["rows"][2],
        json!({"ordinal": 2, "kind": "time_invalid_edtf", "path": "facts[1].time.value"})
    );
    assert_eq!(
        diagnostics["rows"][3],
        json!({"ordinal": 3, "kind": "replaced_value_denied", "path": "facts[0].polarity"})
    );
    assert_eq!(
        diagnostics["rows"][4],
        json!({"ordinal": 1, "kind": "agent_designation_ignored", "path": "facts[1].roles[0].name"})
    );
    assert_eq!(
        diagnostics["rows"][5],
        json!({"ordinal": 1, "kind": "same_as_malformed", "path": "facts[0].roles[1].same_as"})
    );
    assert_eq!(
        diagnostics["rows"][6],
        json!({"ordinal": 2, "kind": "same_as_no_entity", "path": "facts[1].roles[2].same_as"})
    );
    assert_eq!(diagnostics["total"], 65);
    assert!(diagnostics["next"].is_string());
    assert_eq!(
        diagnostics["rows"]
            .as_array()
            .expect("diagnostic rows")
            .len(),
        64
    );
    assert_eq!(
        diagnostics["rows"][63],
        json!({"ordinal": 63, "kind": "unresolved_time_anchor", "path": null})
    );
}

#[tokio::test]
async fn inspect_refuses_an_engine_reply_naming_an_unknown_admission_drop_reason() {
    let (addr, _) = spawn_scripted_mock(Script::default()).await;
    let (status, body) = send(
        mock_state_for(addr),
        "GET",
        &format!("/v1/memories/{UNKNOWN_DROP_REASON_MEMORY_ID}/inspect?trace=true"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_GATEWAY, "{body}");
    assert_eq!(body["code"], "engine.error", "{body}");
    assert!(
        !body.to_string().contains("self_relatiox"),
        "the undecodable reply never reaches the caller: {body}"
    );
}

#[tokio::test]
async fn memory_http_contract_inspect_distinguishes_omitted_empty_and_capped_sets() {
    let (addr, mock) = spawn_scripted_mock(Script::default()).await;
    let state = mock_state_for(addr);
    for (path, trace) in [
        (format!("/v1/memories/{INSPECT_MEMORY_ID}/inspect"), false),
        ("/v1/memories/42/inspect?trace=true".into(), true),
    ] {
        let (status, body) = send(state.clone(), "GET", &path, None).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert!(body.get("assertion_inspect").is_none(), "{body}");
        let frame = mock.frames().pop().expect("MEMORY_INSPECT frame");
        let request: MemoryInspectRequest =
            from_cbor_bytes(request_body(&frame)).expect("decode inspect");
        assert_eq!(request.trace, trace);
    }
    let path = format!("/v1/memories/{EMPTY_INSPECT_MEMORY_ID}/inspect?trace=true");
    let (status, body) = send(state.clone(), "GET", &path, None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let view = &body["assertion_inspect"];
    assert_eq!(view["assertions"], json!({"rows": [], "total": 0}));
    assert_eq!(view["receipt"]["schema_generation_id"], "ab".repeat(32));
    assert_eq!(
        view["receipt"]["admit"]["completed"]["outcomes"],
        json!({"rows": [], "total": 0})
    );
    let path = format!("/v1/memories/{CAPPED_INSPECT_MEMORY_ID}/inspect?trace=true");
    let (status, body) = send(state, "GET", &path, None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let view = &body["assertion_inspect"];
    assert_eq!(view["assertions"]["total"], 65);
    assert!(view["assertions"]["next"].is_string());
    let assertions = view["assertions"]["rows"]
        .as_array()
        .expect("bounded assertions");
    assert_eq!(assertions.len(), 64);
    assert_eq!(
        assertions[63]["assertion_id"],
        json!({
            "memory_id": CAPPED_INSPECT_MEMORY_ID.to_string(),
            "generation": "9007199254740993",
            "ordinal": 63
        })
    );
}

#[tokio::test]
async fn memory_inspect_passes_limits_and_cursors_and_maps_invalid_cursor_problems() {
    use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};

    let (addr, mock) = spawn_scripted_mock(Script::default()).await;
    let state = mock_state_for(addr);
    let path = format!("/v1/memories/{CAPPED_INSPECT_MEMORY_ID}/inspect?trace=true&limit=64");
    let (status, first) = send(state.clone(), "GET", &path, None).await;
    assert_eq!(status, StatusCode::OK, "{first}");
    let page = &first["assertion_inspect"]["assertions"];
    assert_eq!(page["rows"].as_array().unwrap().len(), 64);
    let cursor = page["next"].as_str().unwrap();
    assert_eq!(cursor, URL_SAFE_NO_PAD.encode(ASSERTIONS_CURSOR.as_bytes()));
    let receipt_cursor = URL_SAFE_NO_PAD.encode([7; 52]);
    let resumed = format!("{path}&assertions={cursor}&admit_diagnostics={receipt_cursor}");
    let (status, second) = send(state.clone(), "GET", &resumed, None).await;
    assert_eq!(status, StatusCode::OK, "{second}");
    assert_eq!(
        second["assertion_inspect"]["assertions"]["rows"][0]["assertion_id"]["ordinal"],
        64
    );
    assert!(
        second["assertion_inspect"]["assertions"]
            .get("next")
            .is_none()
    );
    let frame = mock
        .frames()
        .into_iter()
        .rfind(|f| f.opcode == Opcode::MemoryInspectReq.as_u16())
        .unwrap();
    let request: MemoryInspectRequest = from_cbor_bytes(request_body(&frame)).unwrap();
    assert_eq!(request.limit, Some(64));
    let cursors = request.cursors.unwrap();
    assert_eq!(
        cursors[&InspectCollectionKey::Assertions],
        ASSERTIONS_CURSOR
    );
    assert_eq!(
        cursors[&InspectCollectionKey::AdmitDiagnostics],
        InspectCursor::new([7; 52])
    );

    let wrong = URL_SAFE_NO_PAD.encode([9; 52]);
    let (status, problem) = send(
        state.clone(),
        "GET",
        &format!("{path}&assertions={wrong}"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(problem["code"], "request.invalid_inspect_cursor");
    assert_eq!(problem["engine_code"], "invalid_inspect_cursor");
    assert_eq!(problem["errors"][0]["field"], "cursors.assertions");

    let (status, problem) = send(
        state.clone(),
        "GET",
        &format!("{path}&assertions=short"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(problem["code"], "request.invalid_inspect_cursor");

    let malformed = URL_SAFE_NO_PAD.encode([0; 52]);
    let (status, problem) = send(
        state.clone(),
        "GET",
        &format!("{path}&assertions={malformed}"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(problem["code"], "request.invalid_inspect_cursor");
    assert_eq!(problem["engine_code"], "malformed_payload");

    for query in ["limit=1", "trace=true&limit=0"] {
        let path = format!("/v1/memories/{CAPPED_INSPECT_MEMORY_ID}/inspect?{query}");
        let (status, _) = send(state.clone(), "GET", &path, None).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }
}

#[tokio::test]
async fn memories_list_forwards_filters_and_projects_partial_page() {
    let (addr, script) = spawn_scripted_mock(Script::default()).await;
    let state = EdgeState::with_resolver(config(addr), Arc::new(DelegatingResolver));
    let uri = format!(
        "/v1/memories?q=%20Grace%2B%20&kinds=semantic%2Cepisodic&state=superseded&pipeline=processing&speaker=Grace+Hopper&entity=12121212-1212-1212-1212-121212121212&session=7&ids=1,{}&ingested_from=3&ingested_to=10&sort=created&dir=asc&cursor=0102&limit=100",
        u128::MAX,
    );
    let (status, headers, body) = send_with_headers(state, "GET", &uri, None).await;
    assert_eq!(headers["brain-server-request-id"].as_bytes().len(), 32);
    assert!(!headers["x-request-id"].is_empty());
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(script.opcodes(), [Opcode::MemoryListReq.as_u16()]);
    assert_eq!(
        sent::<MemoryListRequest>(&script, Opcode::MemoryListReq),
        MemoryListRequest {
            sort: MemoryListSortWire::Created,
            dir: MemoryListDirWire::Asc,
            limit: 100,
            cursor: vec![1, 2],
            kinds: vec![MemoryKindWire::Semantic, MemoryKindWire::Episodic],
            q: Some(" Grace+ ".into()),
            state: MemoryListStateWire::Superseded,
            pipeline: Some(MemoryListPipelineWire::Processing),
            speaker: Some("Grace Hopper".into()),
            entity: Some([0x12; 16]),
            session: Some(7),
            ids: vec![1, u128::MAX],
            ingested_from: Some(3),
            ingested_to: Some(10),
            act_as: Some(ActAs {
                namespace: "acme".into(),
                space: "support-bot".into(),
                subject: String::new(),
                grant: 0,
            }),
        }
    );
    assert_eq!(
        body,
        json!({
            "data": [],
            "meta": {
                "next_cursor": "2aff",
                "scanned_through": 9,
                "total": {"exactness": "unknown"}
            }
        })
    );
}

#[tokio::test]
async fn memories_list_row_projects_source() {
    let (status, body, script) =
        scripted(Script::default(), "GET", "/v1/memories?ids=1,2", None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(script.opcodes(), [Opcode::MemoryListReq.as_u16()]);
    let rows = body["data"].as_array().expect("memory rows");
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0]["memory_id"], "1");
    assert_eq!(rows[0]["session_id"], WIDE_SESSION_DECIMAL);
    assert_eq!(rows[0]["session_ordinal"], 4);
    assert_eq!(rows[0]["source"]["client_request_id"], "list-row-request");
    assert_eq!(
        rows[0]["source"]["key_id"],
        "12121212-1212-1212-1212-121212121212"
    );
    assert_eq!(rows[1]["memory_id"], "2");
    assert!(rows[1].get("source").is_none());
}

#[tokio::test]
async fn memories_list_reports_total_exactness_and_failed_pipeline() {
    for (query, state, pipeline_filter, total, lifecycle, pipeline) in [
        (
            "?state=superseded",
            MemoryListStateWire::Superseded,
            None,
            json!({"value": 10, "exactness": "exact"}),
            json!({"state": "superseded", "superseded_by": (u128::MAX - 1).to_string()}),
            json!({"state": "settled"}),
        ),
        (
            "?pipeline=failed",
            MemoryListStateWire::Current,
            Some(MemoryListPipelineWire::Failed),
            json!({"value": 12, "exactness": "estimate"}),
            json!({"state": "current"}),
            json!({
                "state": "failed",
                "stage": "statement_indexing",
                "cause": "permanent_provider_failure"
            }),
        ),
    ] {
        let (status, body, script) = scripted(
            Script::default(),
            "GET",
            &format!("/v1/memories{query}"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(script.opcodes(), [Opcode::MemoryListReq.as_u16()]);
        let req = sent::<MemoryListRequest>(&script, Opcode::MemoryListReq);
        assert_eq!(req.limit, 50);
        assert_eq!(req.dir, MemoryListDirWire::Desc);
        assert_eq!(req.sort, MemoryListSortWire::Created);
        assert_eq!(req.state, state);
        assert_eq!(req.pipeline, pipeline_filter);
        assert_eq!(
            body,
            json!({
                "data": [{
                    "memory_id": u128::MAX.to_string(),
                    "space_id": "11000000-0000-0000-0000-00000000002a",
                    "session_id": WIDE_SESSION_DECIMAL,
                    "session_ordinal": 4,
                    "speaker": "Grace Hopper",
                    "text": "row",
                    "kind": "semantic",
                    "lifecycle": lifecycle,
                    "ingested_at": "10",
                    "salience_now": 0.5,
                    "salience_initial": 0.75,
                    "counts": {"state": "exact", "value": {
                        "statements": 1, "entities": 2, "people": 1, "relations": 3, "links_in": 4, "links_out": 5
                    }},
                    "pipeline": pipeline
                }],
                "meta": {"total": total}
            })
        );
    }
}

#[tokio::test]
async fn memories_list_refuses_invalid_inputs_and_mismatched_cursor() {
    let (addr, script) = spawn_scripted_mock(Script::refusing(&invalid_argument(
        "cursor does not belong to the caller's tenant",
    )))
    .await;
    let state = mock_state_for(addr);
    let too_many = (1..=101)
        .map(|id| id.to_string())
        .collect::<Vec<_>>()
        .join(",");
    let too_many = format!("ids={too_many}");
    for (query, field) in [
        ("ids=1,abc", "ids"),
        ("ids=1,,2", "ids"),
        ("ids=340282366920938463463374607431768211456", "ids"),
        (too_many.as_str(), "ids"),
        ("state=active", "state"),
        ("pipeline=busy", "pipeline"),
        ("sort=last_accessed", "sort"),
        ("dir=sideways", "dir"),
        ("kinds=semantic,unknown", "kinds"),
        ("entity=bad", "entity"),
        ("session=-1", "session"),
        ("session=08", "session"),
        ("session=+8", "session"),
        ("session=%2B8", "session"),
        ("ingested_from=2&ingested_to=1", "ingested_to"),
        ("limit=0", "limit"),
        ("limit=101", "limit"),
        ("limit=wat", "limit"),
        ("cursor=1%E2%82%AC", "cursor"),
    ] {
        let uri = format!("/v1/memories?{query}");
        let (status, headers, body) = send_with_headers(state.clone(), "GET", &uri, None).await;
        assert_list_invalid(status, &headers, &body);
        assert!(
            body["detail"]
                .as_str()
                .expect("detail")
                .starts_with(&format!("{field}:")),
            "{body}"
        );
    }
    assert_eq!(script.opcodes(), Vec::<u16>::new());

    let (status, headers, body) =
        send_with_headers(state, "GET", "/v1/memories?cursor=2aff", None).await;
    assert_list_invalid(status, &headers, &body);
    assert_eq!(body["engine_code"], "invalid_argument");
    assert_eq!(
        body["detail"],
        "cursor does not belong to the caller's tenant"
    );
    assert_eq!(script.opcodes(), [Opcode::MemoryListReq.as_u16()]);
    assert_eq!(
        sent::<MemoryListRequest>(&script, Opcode::MemoryListReq).cursor,
        [0x2a, 0xff]
    );

    let mut stale_cursor = invalid_argument("stale_cursor: filters changed between pages");
    stale_cursor.details = Some(ErrorDetails {
        field: Some("cursor".into()),
        expected: None,
        actual: None,
        lifecycle_reason: None,
    });
    let (addr, script) = spawn_scripted_mock(Script::refusing(&stale_cursor)).await;
    let (status, headers, body) = send_with_headers(
        mock_state_for(addr),
        "GET",
        "/v1/memories?q=changed&cursor=2aff",
        None,
    )
    .await;
    assert_list_invalid(status, &headers, &body);
    assert_eq!(body["detail"], stale_cursor.message);
    assert_eq!(script.opcodes(), [Opcode::MemoryListReq.as_u16()]);
}

fn assert_list_invalid(status: StatusCode, headers: &HeaderMap, body: &serde_json::Value) {
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(headers["content-type"], "application/problem+json");
    assert_eq!(body["type"], "https://errors.arc-labs.ai/request/invalid");
    assert_eq!(body["code"], "request.invalid");
    assert_eq!(body["status"], 400);
    assert_eq!(body["title"], "Bad Request");
    assert_eq!(body["instance"], "/v1/memories");
    assert!(body.get("errors").is_none(), "{body}");
    let id = headers["x-request-id"].to_str().expect("request ID");
    assert_ne!(id, "");
    assert_eq!(body["trace_id"], id);
}

#[tokio::test]
async fn forget_reports_edges_removed() {
    let state = mock_state().await;
    let (status, body) = send(
        state,
        "DELETE",
        "/v1/memories",
        Some(r#"{"memory_id":"12345","hard":true}"#),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["memory_id"], "12345");
    assert_eq!(body["was_already_forgotten"], false);
    assert_eq!(body["edges_removed"], 3);
    assert_eq!(body["restore_until"], serde_json::Value::Null);
}

#[tokio::test]
async fn memories_detail_projects_restore_window_and_pipeline() {
    let (addr, script) = spawn_scripted_mock(Script::default()).await;
    let state = EdgeState::with_resolver(config(addr), Arc::new(DelegatingResolver));
    let path = format!("/v1/memories/{}", u128::MAX);
    let (status, headers, body) = send_with_headers(state, "GET", &path, None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(!headers["x-request-id"].is_empty());
    assert_eq!(script.opcodes(), [Opcode::MemoryGetReq.as_u16()]);
    let request = sent::<MemoryGetRequest>(&script, Opcode::MemoryGetReq);
    assert_eq!(request.memory_id, u128::MAX);
    let actor = request.act_as.expect("delegated detail");
    assert_eq!(actor.namespace, "acme");
    assert_eq!(actor.space, "support-bot");
    assert_eq!(body["memory_id"], u128::MAX.to_string());
    assert_eq!(body["kind"], "semantic");
    assert_eq!(body["speaker"], "Grace Hopper");
    assert_eq!(body["session_id"], WIDE_SESSION_DECIMAL);
    assert_eq!(body["session_ordinal"], 4);
    assert_eq!(body["salience_now"], 0.5);
    assert_eq!(body["salience_initial"], 0.75);
    assert_eq!(body["counts"]["value"]["links_out"], 5);
    assert_eq!(body["counts"]["value"]["people"], 1);
    assert_eq!(body["text"], "row");
    assert_eq!(body["text_len"], 3);
    assert_eq!(body["lsn"], u64::MAX.to_string());
    assert_eq!(body["ingested_at"], "10");
    assert!(body.get("occurred_at").is_none(), "{body}");
    assert_eq!(body["stored_at"], 10);
    assert_eq!(body["supersedes"], (u128::MAX - 1).to_string());
    assert_eq!(body["restore_until"], 30);
    assert_eq!(
        body["lifecycle"],
        serde_json::json!({"state":"forgotten","forgotten_at":20,"restore_until":30}),
    );
    assert_eq!(
        body["pipeline"],
        serde_json::json!({
            "settled": false,
            "halted": true,
            "stages": [
                {"stage":"extraction","state":"failed","cause":"permanent_provider_failure","attempt":2,"at":12,"queued_at":10},
                {"stage":"entity_resolution","state":"skipped","attempt":0,"at":null},
            ],
        }),
    );
    for key in ["data", "usage", "dedup", "superseded_by"] {
        assert!(body.get(key).is_none(), "{key}: {body}");
    }
}

#[tokio::test]
async fn memories_detail_masks_missing_expired_hard_and_foreign_ids() {
    const DETAIL_ROUTE: &str = "/v1/memories/{id}";

    let refusal = ErrorResponse {
        code: ErrorCodeWire::MemoryNotFound,
        category: ErrorCategoryWire::NotFound,
        message: "memory not found".into(),
        details: None,
        retry_after_ms: None,
    };
    let (addr, script) = spawn_scripted_mock(Script::refusing(&refusal)).await;
    let state = mock_state_for(addr);
    for (id, case) in [
        (91, "missing"),
        (92, "expired"),
        (93, "hard"),
        (94, "foreign"),
    ] {
        let path = format!("/v1/memories/{id}");
        let (status, headers, body) = send_with_headers(state.clone(), "GET", &path, None).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{case}: {body}");
        assert_eq!(headers["content-type"], "application/problem+json");
        assert!(!headers["x-request-id"].is_empty());
        assert_eq!(body["code"], "resource.not_found");
        assert_eq!(body["detail"], "memory not found");
        assert_eq!(body["instance"], DETAIL_ROUTE, "{case}: {body}");
        assert!(body.get("memory_id").is_none(), "{case}: {body}");
        assert!(body.get("lifecycle").is_none(), "{case}: {body}");
    }
    for id in ["abc", "+42", "340282366920938463463374607431768211456"] {
        let path = format!("/v1/memories/{id}");
        let (status, body) = send(state.clone(), "GET", &path, None).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(body["code"], "request.invalid");
    }
    assert_eq!(script.opcodes(), [Opcode::MemoryGetReq.as_u16(); 4]);
    let ids: Vec<_> = script
        .frames()
        .iter()
        .filter(|frame| frame.opcode == Opcode::MemoryGetReq.as_u16())
        .map(|frame| {
            from_cbor_bytes::<MemoryGetRequest>(request_body(frame))
                .expect("decode detail")
                .memory_id
        })
        .collect();
    assert_eq!(ids, [91, 92, 93, 94]);
}

#[tokio::test]
async fn memory_inspect_404s_an_id_the_engine_does_not_have() {
    // The engine answers an absent — or another tenant's — id with
    // `MemoryNotFound` in the `NotFound` category, which the ordinary
    // category mapping turns into a 404. Nothing route-specific does this;
    // the point of the test is that `inspect` now goes through the same path
    // as every other single-resource read instead of its own.
    let state = mock_state().await;
    let (status, body) = send(state, "GET", "/v1/memories/99/inspect", None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body["code"], "resource.not_found");
    assert_eq!(
        body["type"],
        "https://errors.arc-labs.ai/resource/not-found"
    );
    assert_eq!(body["instance"], "/v1/memories/{id}/inspect");
    assert!(
        body["trace_id"].as_str().is_some_and(|id| !id.is_empty()),
        "{body}"
    );
    assert_eq!(body["engine_code"], "memory_not_found");
    assert_eq!(
        body["receipt"]["outcome"],
        serde_json::json!({"kind": "refused", "code": "memory_not_found"})
    );
}

#[tokio::test]
async fn memories_inspect_projects_sections_vector_and_pending() {
    let (addr, script) = spawn_scripted_mock(Script::default()).await;
    let state = mock_state_for(addr);
    let (status, body) = send(state.clone(), "GET", "/v1/memories/42/inspect", None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["memory_id"], "42");
    assert_eq!(body["text"], "remembered text");
    for retired in [
        "artifact",
        "edges",
        "edges_truncated",
        "edge_total_count",
        "vector",
        "source_context",
        "assertion_inspect",
    ] {
        assert!(body.get(retired).is_none(), "{retired}: {body}");
    }
    assert_eq!(body["pending"], serde_json::json!(["relations"]));

    let sections = &body["sections"];
    assert!(sections.get("relations").is_none());
    for name in [
        "statements",
        "entities",
        "questions",
        "keywords",
        "indexing",
        "exchange",
    ] {
        assert_eq!(sections[name]["total"], 1, "{name}");
        assert_eq!(sections[name]["truncated"], false, "{name}");
        assert_eq!(sections[name]["items"].as_array().expect(name).len(), 1);
    }
    let statement = &sections["statements"]["items"][0];
    assert_eq!(statement["id"], "01010101-0101-0101-0101-010101010101");
    assert_eq!(statement["kind"], "event");
    assert_eq!(statement["polarity"], "negative");
    assert_eq!(statement["state"], "current");
    assert_eq!(statement["templated_questions"][0], "Where did Ada go?");
    assert_eq!(statement["valid_from"], 100);
    assert!(statement["valid_to"].is_null(), "{statement}");
    assert_eq!(
        statement["assertion_times"],
        json!([cited_assertion_time_json(INSPECT_MEMORY_ID, 1)])
    );
    assert!(statement.get("occurrence").is_none(), "{statement}");
    assert_eq!(
        sections["entities"]["items"][0]["aliases"][0],
        "Ada Lovelace"
    );
    let question = &sections["questions"]["items"][0];
    assert_eq!(question["source"], "turn");
    assert_eq!(
        question["answer_range"],
        serde_json::json!({"start": 0, "end": 10})
    );
    assert_eq!(sections["keywords"]["items"][0]["ranges"][0]["end"], 10);
    assert_eq!(sections["indexing"]["items"][0]["state"], "processing");
    assert_eq!(sections["exchange"]["items"][0]["memory_id"], "42");
    assert_eq!(sections["exchange"]["items"][0]["matched"], true);

    let links = &sections["links"];
    assert_eq!(links["total"], 3);
    assert_eq!(links["truncated"], true);
    assert_eq!(links["items"].as_array().expect("links").len(), 2);
    assert_eq!(links["items"][0]["kind"], "caused");
    assert_eq!(links["items"][0]["direction"], "outgoing");
    assert_eq!(links["items"][0]["peer"], "77");
    assert_eq!(links["items"][0]["annotation"], "manually asserted");
    assert_eq!(links["items"][1]["direction"], "incoming");
    assert_eq!(links["items"][1]["peer"], "78");
    assert!(links["items"][1].get("annotation").is_none());

    let request = sent::<MemoryInspectRequest>(&script, Opcode::MemoryInspectReq);
    assert_eq!(request.section_limit, Some(50));
    assert_eq!(
        request.include,
        Vec::<brain_db_sdk::wire::types::MemoryInspectInclude>::new()
    );

    let (status, body) = send(state, "GET", "/v1/memories/42/inspect?include=vector", None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["vector"], serde_json::json!([0.125, 0.25, 0.5]));
}

#[tokio::test]
async fn memories_inspect_refuses_bounds_and_forwards_as_of() {
    use brain_db_sdk::wire::types::MemoryInspectInclude;

    let (addr, script) = spawn_scripted_mock(Script::default()).await;
    let state = EdgeState::with_resolver(config(addr), Arc::new(DelegatingResolver));
    for (query, code) in [
        ("section_limit=-1", "request.invalid"),
        ("section_limit=0", "request.invalid"),
        ("section_limit=201", "request.invalid"),
        ("include=graph", "request.invalid"),
        ("as_of=tomorrow", "request.malformed"),
    ] {
        let path = format!("/v1/memories/42/inspect?{query}");
        let (status, headers, body) = send_with_headers(state.clone(), "GET", &path, None).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{query}: {body}");
        assert_eq!(headers["content-type"], "application/problem+json");
        assert_eq!(body["code"], code, "{query}: {body}");
    }
    assert_eq!(script.opcodes(), Vec::<u16>::new());

    let path = "/v1/memories/42/inspect?section_limit=1&as_of=125&include=vector";
    let (status, body) = send(state.clone(), "GET", path, None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        body["sections"]["statements"]["items"][0]["state"],
        "superseded"
    );
    assert_eq!(
        body["sections"]["links"]["items"][0]["created_at_unix_nanos"],
        100
    );
    let relation = &body["sections"]["relations"]["items"][0];
    assert!(relation["valid_from"].is_null(), "{relation}");
    assert_eq!(relation["valid_to"], 150);
    assert_eq!(relation["assertion_times"], json!([]));
    assert_eq!(
        body["sections"]["relations"]["items"][0]["polarity"],
        "negative"
    );
    assert_eq!(script.opcodes(), [Opcode::MemoryInspectReq.as_u16()]);
    let request = sent::<MemoryInspectRequest>(&script, Opcode::MemoryInspectReq);
    assert_eq!(request.memory_id, 42);
    assert_eq!(request.section_limit, Some(1));
    assert_eq!(request.as_of, Some(125));
    assert_eq!(request.include, [MemoryInspectInclude::Vector]);
    let actor = request.act_as.expect("delegated inspect");
    assert_eq!(actor.namespace, "acme");
    assert_eq!(actor.space, "support-bot");

    let (status, body) = send(state, "GET", "/v1/memories/99/inspect", None).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(body["code"], "resource.not_found");

    let (addr, script) = spawn_scripted_mock(Script::refusing(&ErrorResponse {
        code: ErrorCodeWire::InvalidArgument,
        category: ErrorCategoryWire::Validation,
        message: "as_of precedes memory creation".into(),
        details: Some(ErrorDetails {
            field: Some("as_of".into()),
            expected: None,
            actual: None,
            lifecycle_reason: None,
        }),
        retry_after_ms: None,
    }))
    .await;
    let (status, body) = send(
        mock_state_for(addr),
        "GET",
        "/v1/memories/42/inspect?section_limit=200&as_of=1",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(body["code"], "request.invalid");
    let request = sent::<MemoryInspectRequest>(&script, Opcode::MemoryInspectReq);
    assert_eq!(request.as_of, Some(1));
    assert_eq!(request.section_limit, Some(200));
}

#[tokio::test]
async fn memory_inspect_rate_limit_returns_retry_hint() {
    let state = mock_state().await;
    let (status, headers, body) =
        send_with_headers(state, "GET", "/v1/memories/98/inspect", None).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(body["code"], "rate_limited");
    assert_eq!(headers["retry-after"], "2");
}

#[tokio::test]
async fn memory_inspect_invalid_argument_returns_expected_and_actual() {
    let state = mock_state().await;
    let (status, _headers, body) =
        send_with_headers(state, "GET", "/v1/memories/97/inspect", None).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["expected"], "384");
    assert_eq!(body["actual"], "768");
    assert_eq!(body["engine_code"], "invalid_argument");
}

#[tokio::test]
async fn plan_flattens_streamed_steps() {
    let state = mock_state().await;
    let (status, body) = send(
        state,
        "POST",
        "/v1/plan",
        Some(r#"{"start":{"text":"at home"},"goal":{"text":"at work"}}"#),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["status"], "goal_reached");
    let steps = body["steps"].as_array().expect("steps array");
    assert_eq!(steps.len(), 2);
    assert_eq!(steps[0]["transition_kind"], "initial");
    assert_eq!(steps[1]["transition_kind"], "causal");
}

#[tokio::test]
async fn reason_flattens_streamed_inferences() {
    let state = mock_state().await;
    let (status, body) = send(
        state,
        "POST",
        "/v1/reason",
        Some(r#"{"observation":{"text":"the ground is wet"}}"#),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["status"], "complete");
    let inferences = body["inferences"].as_array().expect("inferences array");
    assert_eq!(inferences.len(), 2);
    assert_eq!(inferences[0]["claim"], "it rained");
    assert_eq!(inferences[0]["inference_kind"], "causal_explanation");
}

#[tokio::test]
async fn link_creates_directed_edge() {
    let state = mock_state().await;
    let (status, body) = send(
        state,
        "POST",
        "/v1/links",
        Some(r#"{"source":"100","target":"200","kind":"caused"}"#),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["source"], "100");
    assert_eq!(body["target"], "200");
    assert_eq!(body["kind"], "caused");
    assert_eq!(body["already_existed"], false);
}

#[tokio::test]
async fn link_create_accepts_continued_by_and_refuses_other_spellings() {
    let state = mock_state().await;
    let (status, body) = send(
        state,
        "POST",
        "/v1/links",
        Some(r#"{"source":"100","target":"200","kind":"continued_by"}"#),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        body["kind"], "continued_by",
        "Brain was asked for ContinuedBy"
    );

    for spelling in [
        "ContinuedBy",
        "continuedBy",
        "continued-by",
        "continues",
        "CONTINUED_BY",
    ] {
        let state = mock_state().await;
        let request = format!(r#"{{"source":"100","target":"200","kind":"{spelling}"}}"#);
        let (status, body) = send(state, "POST", "/v1/links", Some(&request)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{spelling}: {body}");
        assert_eq!(body["code"], "request.malformed", "{spelling}: {body}");
        assert_eq!(
            body["detail"],
            format!("unknown edge kind `{spelling}`"),
            "{spelling}: {body}"
        );
    }
}

#[tokio::test]
async fn a_session_filter_past_1024_sessions_is_refused_over_http() {
    let sessions = |n: usize| serde_json::to_string(&vec!["1"; n]).expect("session list");
    let state = mock_state().await;
    let request = format!(r#"{{"sessions":{}}}"#, sessions(1025));
    let (status, body) = send(state, "POST", "/v1/procedural/materialize", Some(&request)).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(
        body["detail"]
            .as_str()
            .unwrap()
            .contains("at most 1024 sessions, got 1025"),
        "{body}"
    );
}

#[tokio::test]
async fn unlink_removes_directed_edge() {
    let state = mock_state().await;
    let (status, body) = send(
        state,
        "DELETE",
        "/v1/links",
        Some(r#"{"source":"100","target":"200","kind":"caused"}"#),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["kind"], "caused");
    assert_eq!(body["removed"], true);
}

#[tokio::test]
async fn graph_fetch_preserves_declared_and_open_relation_labels_across_frames() {
    // Two frames: a node in the first, an edge in the tail (EOS + cursor).
    let state = mock_state().await;
    let (status, body) = send(state, "GET", "/v1/graph?limit=10", None).await;
    assert_eq!(status, StatusCode::OK);
    let nodes = body["nodes"].as_array().expect("nodes array");
    assert_eq!(nodes.len(), 1);
    assert_eq!(nodes[0]["kind"], "entity");
    assert_eq!(nodes[0]["id"], "07070707-0707-0707-0707-070707070707");
    let edges = body["edges"].as_array().expect("edges array");
    assert_eq!(edges.len(), 2);
    assert_eq!(edges[0]["kind"], "relation");
    assert_eq!(edges[0]["relation_type"], "tenant:knows");
    assert!(edges[0]["open_label"].is_null());
    assert_eq!(edges[0]["evidence"]["count"], 1);
    assert_eq!(edges[1]["relation_type"], "brain:related_to");
    assert_eq!(
        edges[1]["open_label"],
        json!({
            "text": "worked alongside",
            "definition": "collaborated with on assigned work",
            "role": null,
            "source_role": null,
            "predicate_id": null
        })
    );
    assert_eq!(edges[1]["symmetric"], false);
    assert_eq!(edges[1]["recurrence"], "recurring");
    assert_eq!(edges[0]["polarity"], "positive");
    assert_eq!(edges[0]["modality"], "permitted");
    assert_eq!(body["next_cursor"], "2aff");
}

#[tokio::test]
async fn entity_create_returns_new_id() {
    let state = mock_state().await;
    let (status, body) = send(
        state,
        "POST",
        "/v1/entities",
        Some(r#"{"entity_type_id":1,"canonical_name":"Alice"}"#),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["entity_id"], "07070707-0707-0707-0707-070707070707");
}

#[tokio::test]
async fn entity_list_returns_page_with_count() {
    let state = mock_state().await;
    let (status, body) = send(state, "GET", "/v1/entities?limit=10", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["count"], 1);
    let entities = body["entities"].as_array().expect("entities array");
    assert_eq!(entities[0]["canonical_name"], "Alice");
    assert_eq!(
        entities[0]["entity_id"],
        "07070707-0707-0707-0707-070707070707"
    );
}

#[tokio::test]
async fn relation_traversal_keeps_open_wording_and_qualifiers() {
    let state = mock_state().await;
    let (status, body) = send(
        state,
        "POST",
        "/v1/entities/07070707-0707-0707-0707-070707070707/traverse",
        Some(r#"{"direction":"both","max_depth":2}"#),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["total_paths"], 1);
    assert_eq!(body["truncated"], false);
    let paths = body["paths"].as_array().expect("paths array");
    assert_eq!(paths.len(), 1);
    let steps = paths[0]["steps"].as_array().expect("steps array");
    assert_eq!(steps[0]["relation_type"], "brain:related_to");
    assert_eq!(
        steps[0]["open_label"],
        json!({
            "text": "worked alongside",
            "definition": "collaborated with on assigned work",
            "role": null,
            "source_role": null,
            "predicate_id": null
        })
    );
    assert_eq!(steps[0]["symmetric"], false);
    assert_eq!(
        steps[0]["evidence"]["sources"][0]["memory_id"],
        INSPECT_MEMORY_ID.to_string()
    );
    assert_eq!(steps[0]["recurrence"], "recurring");
    assert_eq!(steps[0]["polarity"], "positive");
    assert_eq!(steps[0]["modality"], "actual");
}

#[tokio::test]
async fn relation_traversal_reports_walk_direction_and_named_nodes() {
    let state = mock_state().await;
    let (status, body) = send(
        state,
        "POST",
        "/v1/entities/07070707-0707-0707-0707-070707070707/traverse",
        Some(r#"{"labels":["worked alongside"],"as_of_unix_nanos":150}"#),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["paths"][0]["steps"][0]["direction"], "forward");
    assert_eq!(body["nodes"][0]["name"], "Ada");
    assert_eq!(body["nodes"][0]["kind"], "person");
}

/// `include_qualified` is an optional boolean: asked for, the walk is
/// answered; given any other type, it is refused rather than read as `false`.
#[tokio::test]
async fn relation_traversal_takes_include_qualified_as_a_boolean_only() {
    let uri = "/v1/entities/07070707-0707-0707-0707-070707070707/traverse";
    let (status, body) = send(
        mock_state().await,
        "POST",
        uri,
        Some(r#"{"include_qualified":true}"#),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(
        body["paths"][0]["steps"][0]["modality"].is_string(),
        "{body}"
    );
    let (status, problem) = send(
        mock_state().await,
        "POST",
        uri,
        Some(r#"{"include_qualified":"yes"}"#),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{problem}");
    assert_eq!(problem["code"], "validation.failed", "{problem}");
}

/// A graph read refuses a parameter it does not take instead of answering an
/// unfiltered page as if the filter applied.
#[tokio::test]
async fn graph_reads_refuse_unknown_parameters_unprocessable() {
    for (method, uri, body) in [
        ("GET", "/v1/graph?limit=10&as_of=5", None),
        ("GET", "/v1/entities?limit=10&knd=person", None),
        ("GET", "/v1/statements?limit=10&bogus=1", None),
        ("GET", "/v1/statements?polarity=negative", None),
        (
            "GET",
            "/v1/statements/20202020-2020-2020-2020-202020202020?bogus=1",
            None,
        ),
        (
            "GET",
            "/v1/statements/20202020-2020-2020-2020-202020202020/history?bogus=1",
            None,
        ),
        (
            "DELETE",
            "/v1/statements/20202020-2020-2020-2020-202020202020?bogus=1",
            None,
        ),
        (
            "GET",
            "/v1/entities/07070707-0707-0707-0707-070707070707/relations?as_of=5",
            None,
        ),
        (
            "POST",
            "/v1/entities/07070707-0707-0707-0707-070707070707/traverse",
            Some(r#"{"max_depth":2,"as_of":5}"#),
        ),
    ] {
        let state = mock_state().await;
        let (status, problem) = send(state, method, uri, body).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{uri}: {problem}");
        assert_eq!(problem["code"], "validation.failed", "{uri}: {problem}");
    }
}

#[tokio::test]
async fn statement_list_returns_page_with_count() {
    let state = mock_state().await;
    let (status, body) = send(state, "GET", "/v1/statements?limit=10", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["count"], 1);
    let stmts = body["statements"].as_array().expect("statements array");
    assert_eq!(stmts[0]["predicate"], "brain:works_at");
    assert_eq!(stmts[0]["object"]["kind"], "value");
    assert_eq!(stmts[0]["object"]["value"]["value"], "Acme");
    assert_eq!(stmts[0]["polarity"], "negative");
}

/// A statement and a relation name their entity endpoints as Brain read them
/// with the row, so a caller needs no lookup per entity; an endpoint Brain
/// could not name is `null`.
#[tokio::test]
async fn statement_and_relation_rows_name_their_entity_endpoints() {
    let (status, body) = send(mock_state().await, "GET", "/v1/statements?limit=10", None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let row = &body["statements"][0];
    assert_eq!(row["subject_name"], "Ada Lovelace", "{row}");
    assert_eq!(row["subject_kind"], "person", "{row}");
    assert!(row["object_name"].is_null(), "{row}");
    assert!(row["object_kind"].is_null(), "{row}");

    let (status, row) = send(
        mock_state().await,
        "GET",
        "/v1/relations/10101010-1010-1010-1010-101010101010",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{row}");
    assert_eq!(row["from_name"], "Ada Lovelace", "{row}");
    assert_eq!(row["from_kind"], "person", "{row}");
    assert!(row["to_name"].is_null(), "{row}");
    assert!(row["to_kind"].is_null(), "{row}");
}

#[tokio::test]
async fn statement_get_returns_detail() {
    let state = mock_state().await;
    let (status, body) = send(
        state,
        "GET",
        "/v1/statements/20202020-2020-2020-2020-202020202020",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["statement_id"], "20202020-2020-2020-2020-202020202020");
    assert_eq!(body["kind"], "fact");
    assert_eq!(body["predicate"], "brain:works_at");
    assert_eq!(body["polarity"], "negative");
    assert_eq!(body["tombstone_reason"], "none");
    assert_eq!(body["valid_from_unix_nanos"], 10);
    assert!(body["valid_to_unix_nanos"].is_null(), "{body}");
    assert_eq!(body["event_at_unix_nanos"], 5);
    assert_eq!(
        body["assertion_times"],
        json!([cited_assertion_time_json(INSPECT_MEMORY_ID, 1)])
    );
}

#[tokio::test]
async fn relation_get_preserves_declared_identity_and_qualifiers() {
    let state = mock_state().await;
    let (status, body) = send(
        state,
        "GET",
        "/v1/relations/10101010-1010-1010-1010-101010101010",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["relation_type"], "tenant:knows");
    assert!(body["open_label"].is_null());
    assert_eq!(body["symmetric"], false);
    assert_eq!(body["evidence"]["count"], 1);
    assert!(body["record"]["chain_root"].is_string());
    assert_eq!(body["from_entity"], "11111111-1111-1111-1111-111111111111");
    assert_eq!(body["to_entity"], "12121212-1212-1212-1212-121212121212");
    assert_eq!(body["polarity"], "negative");
    assert_eq!(body["modality"], "scheduled");
}

#[tokio::test]
async fn schema_upload_merges_document() {
    let state = mock_state().await;
    let (status, body) = send(
        state,
        "POST",
        "/v1/schema",
        Some(r#"{"schema_document":"entity P {}","scope":"space"}"#),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["namespace"], "people");
    assert_eq!(body["schema_version"], 3);
}

#[tokio::test]
async fn schema_validate_reports_would_be_version() {
    let state = mock_state().await;
    let (status, body) = send(
        state,
        "POST",
        "/v1/schema/validate",
        Some(r#"{"schema_document":"entity P {}"}"#),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["namespace"], "people");
    assert_eq!(body["would_be_version"], 4);
    let errs = body["validation_errors"].as_array().expect("errors array");
    assert_eq!(errs.as_slice(), [] as [serde_json::Value; 0]);
}

#[tokio::test]
async fn write_assertion_contract_schema_keeps_typed_issues_and_refusal() {
    let (addr, mock) = spawn_scripted_mock(Script::default()).await;
    let state = EdgeState::with_resolver(config(addr), Arc::new(SluggedResolver));
    let validate = json!({"schema_document": INVALID_ROLE_SCHEMA}).to_string();
    let (status, body) = send(
        state.clone(),
        "POST",
        "/v1/schema/validate",
        Some(&validate),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["would_be_version"], 0);
    assert_eq!(
        body["validation_errors"],
        json!([{
            "code": "InvalidRoleShape", "message": INVALID_ROLE_MESSAGE,
            "line": 9, "column": 59, "length": 8, "severity": "error"
        }])
    );
    let request: SchemaValidateRequest = sent(&mock, Opcode::SchemaValidateReq);
    assert_eq!(request.schema_document, INVALID_ROLE_SCHEMA);
    assert_eq!(
        request.act_as.expect("delegated schema validation").space,
        NAMED_KEY_SPACE
    );

    let upload = json!({"schema_document": INVALID_ROLE_SCHEMA, "scope": "space", "dry_run": true})
        .to_string();
    let (status, body) = send(state, "POST", "/v1/schema", Some(&upload)).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["code"], "schema.rejected");
    assert!(
        body["detail"]
            .as_str()
            .expect("detail")
            .contains(INVALID_ROLE_MESSAGE)
    );
    let request: SchemaUploadRequest = sent(&mock, Opcode::SchemaUploadReq);
    assert_eq!(request.schema_document, INVALID_ROLE_SCHEMA);
    assert_eq!(request.scope, SchemaScope::Space);
    assert!(request.dry_run);
    assert_eq!(
        request.act_as.expect("delegated schema upload").space,
        NAMED_KEY_SPACE
    );
    assert_eq!(
        mock.opcodes(),
        [
            Opcode::SchemaValidateReq.as_u16(),
            Opcode::SchemaUploadReq.as_u16()
        ]
    );
}

// --- routes that take no body ---------------------------------------------

/// `DELETE /v1/spaces` erases the space the CALLER's credential is bound to.
/// A body naming a space cannot redirect it, so a request carrying one is
/// refused instead of served as though the body had not been sent.
#[tokio::test]
async fn erasing_a_space_refuses_a_request_body() {
    let state = mock_state().await;
    let (status, body) = send(
        state,
        "DELETE",
        "/v1/spaces",
        Some(r#"{"space":"some-other-space"}"#),
    )
    .await;

    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["code"], "request.malformed");
    assert_eq!(body["instance"], "/v1/spaces");
    let message = body["detail"].as_str().expect("a message");
    assert!(message.contains("takes no request body"), "{message}");
    assert!(
        message.contains("erases the space your own credential is bound to"),
        "the caller is told whose space this erases: {message}"
    );
}

/// The same refusal when the length is declared rather than discovered — a
/// client that sets `Content-Length` must not slip past the check.
#[tokio::test]
async fn erasing_a_space_refuses_a_body_of_declared_length() {
    let state = mock_state().await;
    let payload = r#"{"space":"some-other-space"}"#;
    let req = Request::builder()
        .method("DELETE")
        .uri("/v1/spaces")
        .header("content-type", "application/json")
        .header("content-length", payload.len().to_string())
        .body(Body::from(payload))
        .expect("build request");
    let resp = brain_edge::app::router(state)
        .oneshot(req)
        .await
        .expect("router response");
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
}

/// Without a body the route is untouched: it reaches Brain and reports the
/// erasure.
#[tokio::test]
async fn erasing_a_space_without_a_body_succeeds() {
    let state = mock_state().await;
    let (status, body) = send(state, "DELETE", "/v1/spaces", None).await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["space_id"], "acme:prod");
    assert_eq!(body["existed"], true);
    assert_eq!(body["memories_forgotten"], 7);
}

/// `Content-Length: 0` is a client saying it sent nothing, not a body.
#[tokio::test]
async fn erasing_a_space_accepts_a_declared_empty_body() {
    let state = mock_state().await;
    let req = Request::builder()
        .method("DELETE")
        .uri("/v1/spaces")
        .header("content-length", "0")
        .body(Body::empty())
        .expect("build request");
    let resp = brain_edge::app::router(state)
        .oneshot(req)
        .await
        .expect("router response");
    assert_eq!(resp.status(), StatusCode::OK);
}

/// `DELETE /v1/llm-credential` removes the key registered for the CALLER's
/// namespace, and is refused the same way for the same reason.
#[tokio::test]
async fn removing_a_provider_key_refuses_a_request_body() {
    let state = mock_state().await;
    let (status, body) = send(
        state,
        "DELETE",
        "/v1/llm-credential",
        Some(r#"{"provider":"openai"}"#),
    )
    .await;

    assert_eq!(status, StatusCode::BAD_REQUEST);
    let message = body["detail"].as_str().expect("a message");
    assert!(message.contains("takes no request body"), "{message}");
    assert!(
        message.contains("removes the provider key registered for your own"),
        "the caller is told whose key this removes: {message}"
    );
}

// --- the subject header, end to end ----------------------------------------

/// POST a memory through the real router with the given request headers, and
/// return what Brain was actually sent.
async fn encode_with_headers(
    body: &str,
    headers: &[(&str, &str)],
) -> (StatusCode, serde_json::Value, Vec<EncodeRequest>) {
    let (brain_addr, log) = spawn_logging_mock().await;
    let state = EdgeState::with_resolver(config(brain_addr), Arc::new(DelegatingResolver));

    let mut req = Request::builder()
        .method("POST")
        .uri("/v1/memories")
        .header("content-type", "application/json");
    for (name, value) in headers {
        req = req.header(*name, *value);
    }
    let resp = brain_edge::app::router(state)
        .oneshot(
            req.body(Body::from(body.to_owned()))
                .expect("build request"),
        )
        .await
        .expect("router response");

    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), 1 << 20)
        .await
        .expect("read body");
    let json = if bytes.is_empty() {
        serde_json::Value::Null
    } else {
        serde_json::from_slice(&bytes).expect("body is json")
    };
    let seen = log.lock().expect("encode log").clone();
    (status, json, seen)
}

/// Delegated memory creation forwards the validated subject to Brain.
#[tokio::test]
async fn the_subject_header_reaches_brain() {
    let (status, _body, seen) = encode_with_headers(
        r#"{"text":"a memory"}"#,
        &[("x-brain-subject", "end-user-42")],
    )
    .await;

    assert_eq!(status, StatusCode::OK);
    let act_as = seen.first().expect("one encode").act_as.clone();
    let act_as = act_as.expect("the delegated identity must reach the wire");
    assert_eq!(act_as.subject, "end-user-42");
    assert_eq!(act_as.namespace, "acme", "the namespace comes from the key");
    assert_eq!(act_as.space, "support-bot", "the space comes from the key");
}

#[tokio::test]
async fn memory_http_contract_delegated_encode_requires_subject_before_forwarding() {
    let (status, body, seen) = encode_with_headers(r#"{"text":"a memory"}"#, &[]).await;

    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["status"], 400);
    assert_eq!(body["code"], "scope.subject_required");
    assert!(body["detail"].as_str().unwrap().contains("X-Brain-Subject"));
    assert!(seen.is_empty(), "a refused write must not reach Brain");
}

#[tokio::test]
async fn delegated_recall_accepts_missing_subject() {
    let (status, seen) = recall_sent(r#"{"query":"a memory"}"#).await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].act_as.as_ref().unwrap().subject, "");
}

#[tokio::test]
async fn bearer_encode_without_subject_keeps_connection_identity() {
    let (brain_addr, log) = spawn_logging_mock().await;
    let state = EdgeState::new(config(brain_addr));
    let reply = brain_edge::app::router(state)
        .oneshot(
            Request::post("/v1/memories")
                .header("authorization", "Bearer tenant-key")
                .header("content-type", "application/json")
                .body(Body::from(r#"{"text":"a memory"}"#))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(reply.status(), StatusCode::OK);
    let seen = log.lock().unwrap();
    assert_eq!(seen.len(), 1);
    assert!(seen[0].act_as.is_none());
}

/// A subject named in the request body is not a subject. The edge's write
/// shape has no `subject` or `act_as` field, so a body that names one is
/// refused as an unknown write field and nothing reaches Brain.
#[tokio::test]
async fn a_body_supplied_subject_is_refused_before_brain() {
    let (status, body, seen) = encode_with_headers(
        r#"{"text":"a memory","subject":"victim","act_as":{"namespace":"victim-ns","space":"victim-space","subject":"victim","grant":4294967295}}"#,
        &[("x-brain-subject", "end-user-42")],
    )
    .await;

    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["code"], "validation.failed");
    assert!(
        body["detail"]
            .as_str()
            .is_some_and(|detail| detail.contains("unknown memory write field `subject`")),
        "{body}"
    );
    assert!(seen.is_empty(), "a refused body must not reach Brain");
}

/// A malformed header is refused before anything is written, so a row is never
/// sealed under a subject the caller did not mean to name.
#[tokio::test]
async fn a_malformed_subject_header_refuses_the_write() {
    let too_long = "x".repeat(brain_edge::SUBJECT_MAX_BYTES + 1);
    for (value, expect) in [
        ("", "empty"),
        ("has space", "visible ASCII"),
        (too_long.as_str(), "at most"),
    ] {
        let (status, body, seen) =
            encode_with_headers(r#"{"text":"a memory"}"#, &[("x-brain-subject", value)]).await;

        assert_eq!(status, StatusCode::BAD_REQUEST, "value {value:?}");
        let message = body["detail"].as_str().expect("a message");
        assert!(
            message.contains("x-brain-subject"),
            "the refusal names the header: {message}"
        );
        assert!(message.contains(expect), "{message}");
        assert!(seen.is_empty(), "a refused write must not reach Brain");
    }
}

// --- entity and statement create under a delegated identity ---------------

/// Drive one request through the real router with the gateway's delegating
/// resolver, against a mock Brain that answers per `script`.
async fn delegated(
    script: Script,
    path: &str,
    body: &str,
    headers: &[(&str, &str)],
) -> (StatusCode, serde_json::Value, Script) {
    let (brain_addr, handle) = spawn_scripted_mock(script).await;
    let state = EdgeState::with_resolver(config(brain_addr), Arc::new(DelegatingResolver));
    let mut req = Request::builder()
        .method("POST")
        .uri(path)
        .header("content-type", "application/json");
    for (name, value) in headers {
        req = req.header(*name, *value);
    }
    let resp = brain_edge::app::router(state)
        .oneshot(
            req.body(Body::from(body.to_owned()))
                .expect("build request"),
        )
        .await
        .expect("router response");
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), 1 << 20)
        .await
        .expect("read body");
    let json = serde_json::from_slice(&bytes).expect("body is json");
    (status, json, handle)
}

/// The one request of `opcode` the mock Brain received, decoded.
fn sent<T: serde::de::DeserializeOwned>(handle: &Script, opcode: Opcode) -> T {
    let frames = handle.frames();
    let frame = frames
        .iter()
        .find(|f| f.opcode == opcode.as_u16())
        .expect("the request reached Brain");
    from_cbor_bytes(request_body(frame)).expect("decode request")
}

#[tokio::test]
async fn memories_source_forwards_opaque_id_and_projects_principal() {
    let opaque_id = " request:é/42 ";
    let headers = [
        ("x-brain-subject", "end-user-42"),
        ("idempotency-key", "caller-key"),
    ];
    let path = format!("/v1/memories/{}", u128::MAX);
    for request_id in [Some(opaque_id), None] {
        let mut body = json!({"text": "remember me"});
        if let Some(id) = request_id {
            body["client_request_id"] = json!(id);
        }
        let (status, response, handle) = delegated(
            Script::default(),
            "/v1/memories",
            &body.to_string(),
            &headers,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{response}");
        let options = captured_options(&handle, Opcode::EncodeReq);
        assert_eq!(options.len(), 1);
        assert_eq!(
            options[0].idempotency_key,
            Some(brain_db_sdk::idempotency::native_key(
                "acme",
                "support-bot",
                "caller-key"
            ))
        );
        assert_eq!(
            options[0]
                .client_request_id
                .as_ref()
                .map(brain_db_sdk::wire::types::ClientRequestId::as_str),
            request_id
        );

        let (addr, script) = spawn_scripted_mock(Script {
            detail_source: request_id.map(|id| MemorySourceWire {
                client_request_id: Some(id.to_owned().try_into().expect("valid request ID")),
                key_id: Some([0x12; 16]),
            }),
            ..Script::default()
        })
        .await;
        let state = EdgeState::with_resolver(config(addr), Arc::new(DelegatingResolver));
        let (status, _, detail) = send_with_headers(state, "GET", &path, None).await;
        assert_eq!(status, StatusCode::OK, "{detail}");
        assert_eq!(script.opcodes(), [Opcode::MemoryGetReq.as_u16()]);
        assert_eq!(detail["session_id"], WIDE_SESSION_DECIMAL);
        assert_eq!(detail["session_ordinal"], 4);
        if let Some(id) = request_id {
            assert_eq!(
                detail["source"],
                json!({
                    "client_request_id": id,
                    "key_id": "12121212-1212-1212-1212-121212121212",
                })
            );
        } else {
            assert!(detail.get("source").is_none(), "{detail}");
        }
    }
}

#[tokio::test]
async fn memories_source_refuses_oversize_without_dispatch() {
    let headers = [("x-brain-subject", "end-user-42")];
    let limit = "é".repeat(64);
    for invalid in [format!("{limit}a"), String::new()] {
        let body = json!({"text": "remember me", "client_request_id": invalid});
        let (status, problem, handle) = delegated(
            Script::default(),
            "/v1/memories",
            &body.to_string(),
            &headers,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{problem}");
        assert_eq!(problem["code"], "request.invalid");
        assert!(
            problem["detail"]
                .as_str()
                .expect("detail")
                .starts_with("client_request_id:")
        );
        assert_eq!(handle.opcodes(), Vec::<u16>::new());
    }

    let body = json!({"text": "remember me", "client_request_id": limit});
    let (status, response, handle) = delegated(
        Script::default(),
        "/v1/memories",
        &body.to_string(),
        &headers,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{response}");
    let options = captured_options(&handle, Opcode::EncodeReq);
    assert_eq!(options.len(), 1);
    assert_eq!(
        options[0]
            .client_request_id
            .as_ref()
            .map(brain_db_sdk::wire::types::ClientRequestId::as_str),
        Some(limit.as_str())
    );
}

const LIFECYCLE_MEMORY_ID: u128 = !0xffff;

const MEMORY_SUPERSEDE_PATH: &str =
    "/v1/memories/340282366920938463463374607431768145920/supersede";

const HOST_REQUEST_ID: &str = "host:request-42";

struct RequestIdResolver;

#[async_trait::async_trait]
impl CredentialResolver for RequestIdResolver {
    async fn resolve(&self, headers: &HeaderMap) -> Result<ResolvedCredential, ApiError> {
        AcceptingResolver.resolve(headers).await
    }

    fn client_request_id(&self, _headers: &HeaderMap) -> Option<ClientRequestId> {
        Some(
            HOST_REQUEST_ID
                .to_owned()
                .try_into()
                .expect("valid host ID"),
        )
    }
}

async fn assert_write_request_id(
    resolver: Arc<dyn CredentialResolver>,
    path: &str,
    opcode: Opcode,
    body: serde_json::Value,
    expected: &str,
) {
    let (addr, handle) = spawn_scripted_mock(Script::default()).await;
    let state = EdgeState::with_resolver(config(addr), resolver);
    let (status, _, response) =
        send_with_headers(state, "POST", path, Some(&body.to_string())).await;
    assert_eq!(status, StatusCode::OK, "{response}");
    let options = captured_options(&handle, opcode);
    assert_eq!(options.len(), 1);
    assert_eq!(
        options[0]
            .client_request_id
            .as_ref()
            .map(ClientRequestId::as_str),
        Some(expected)
    );
}

#[tokio::test]
async fn memories_request_id_hook_default_preserves_body_value() {
    let body_id = " request:é/42 ";
    assert_write_request_id(
        Arc::new(AcceptingResolver),
        "/v1/memories",
        Opcode::EncodeReq,
        json!({"text": "remember me", "client_request_id": body_id}),
        body_id,
    )
    .await;
}

#[tokio::test]
async fn memories_request_id_hook_overrides_spoofed_body_on_both_writes() {
    for (path, opcode) in [
        ("/v1/memories", Opcode::EncodeReq),
        (MEMORY_SUPERSEDE_PATH, Opcode::MemorySupersedeReq),
    ] {
        assert_write_request_id(
            Arc::new(RequestIdResolver),
            path,
            opcode,
            json!({"text": "remember me", "client_request_id": "spoofed"}),
            HOST_REQUEST_ID,
        )
        .await;
    }
}

#[tokio::test]
async fn memories_request_id_hook_supplies_missing_body_value() {
    assert_write_request_id(
        Arc::new(RequestIdResolver),
        "/v1/memories",
        Opcode::EncodeReq,
        json!({"text": "remember me"}),
        HOST_REQUEST_ID,
    )
    .await;
}

#[tokio::test]
async fn memories_supersede_forwards_subject_idempotency_and_source() {
    let source = "é".repeat(64);
    let explicit = json!({
        "text": "replacement",
        "source_context": inspection_source_json(),
        "session": WIDE_SESSION_DECIMAL,
        "client_request_id": source,
    });
    let minimal = json!({"text": "replacement"});
    for (body, session, source_context, request_id) in [
        (
            explicit,
            WIDE_SESSION_ID,
            Some(inspection_source()),
            Some(source.as_str()),
        ),
        (minimal, 0, None, None),
    ] {
        let (status, response, handle) = delegated(
            Script::default(),
            MEMORY_SUPERSEDE_PATH,
            &body.to_string(),
            &[
                ("x-brain-subject", "end-user-42"),
                ("idempotency-key", "caller-key"),
            ],
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{response}");
        assert_eq!(
            response,
            json!({
                "memory_id": u128::MAX.to_string(),
                "superseded_id": LIFECYCLE_MEMORY_ID.to_string(),
                "lsn": u64::MAX.to_string(),
                "pending_stages": ["extractor"],
            })
        );
        let op = Opcode::MemorySupersedeReq;
        assert_eq!(handle.opcodes(), [op.as_u16()]);
        let request = sent::<MemorySupersedeRequest>(&handle, op);
        assert_eq!(request.memory_id, LIFECYCLE_MEMORY_ID);
        assert_eq!(request.text, "replacement");
        assert_eq!(request.session_id, session);
        assert_eq!(request.source_context, source_context);
        let actor = request.act_as.expect("delegated identity");
        assert_eq!(actor.namespace, "acme");
        assert_eq!(actor.space, "support-bot");
        assert_eq!(actor.subject, "end-user-42");
        let options = captured_options(&handle, op);
        assert_eq!(
            options[0].idempotency_key,
            Some(brain_db_sdk::idempotency::native_key(
                "acme",
                "support-bot",
                "caller-key"
            ))
        );
        assert_eq!(
            options[0]
                .client_request_id
                .as_ref()
                .map(brain_db_sdk::wire::types::ClientRequestId::as_str),
            request_id
        );
    }
}

#[tokio::test]
async fn memories_supersede_refuses_invalid_session_before_dispatch() {
    for session in [
        json!("08"),
        json!("+1"),
        json!("18446744073709551616"),
        json!(7),
    ] {
        let expected_status = StatusCode::UNPROCESSABLE_ENTITY;
        let (addr, handle) = spawn_scripted_mock(Script::default()).await;
        let state = EdgeState::with_resolver(config(addr), Arc::new(AcceptingResolver));
        let request = json!({"text": "replacement", "session": session}).to_string();
        let (status, headers, problem) =
            send_with_headers(state, "POST", MEMORY_SUPERSEDE_PATH, Some(&request)).await;
        assert_eq!(status, expected_status, "{problem}");
        assert_eq!(headers["content-type"], "application/problem+json");
        assert_eq!(problem["status"], expected_status.as_u16());
        assert_eq!(problem["code"], "validation.failed");
        assert_eq!(problem["instance"], "/v1/memories/{id}/supersede");
        let request_id = headers["x-request-id"].to_str().expect("request ID");
        assert_ne!(request_id, "");
        assert_eq!(problem["trace_id"], request_id);
        assert!(problem.get("errors").is_none());
        assert_eq!(handle.opcodes(), Vec::<u16>::new());
    }
}

#[tokio::test]
async fn memories_supersede_refuses_conflicts_and_missing_subject() {
    let body = r#"{"text":"replacement"}"#;
    let subject = [("x-brain-subject", "end-user-42")];
    let (status, problem, handle) =
        delegated(Script::default(), MEMORY_SUPERSEDE_PATH, body, &[]).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{problem}");
    assert_eq!(problem["code"], "scope.subject_required");
    assert_eq!(handle.opcodes(), Vec::<u16>::new());

    for id in [String::new(), "é".repeat(65)] {
        let invalid = json!({"text": "replacement", "client_request_id": id});
        let (status, problem, handle) = delegated(
            Script::default(),
            MEMORY_SUPERSEDE_PATH,
            &invalid.to_string(),
            &subject,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{problem}");
        assert_eq!(problem["code"], "request.invalid");
        assert!(
            problem["detail"]
                .as_str()
                .expect("detail")
                .starts_with("client_request_id:")
        );
        assert_eq!(handle.opcodes(), Vec::<u16>::new());
    }

    for (code, category, reason, expected_status, expected_code) in [
        (
            ErrorCodeWire::PermissionDenied,
            ErrorCategoryWire::Authorization,
            None,
            StatusCode::FORBIDDEN,
            "auth.forbidden",
        ),
        (
            ErrorCodeWire::MemoryNotFound,
            ErrorCategoryWire::NotFound,
            None,
            StatusCode::NOT_FOUND,
            "resource.not_found",
        ),
        (
            ErrorCodeWire::TransactionConflict,
            ErrorCategoryWire::Conflict,
            Some(MemoryLifecycleReason::AlreadySuperseded),
            StatusCode::CONFLICT,
            "memory.already_superseded",
        ),
        (
            ErrorCodeWire::TransactionConflict,
            ErrorCategoryWire::Conflict,
            Some(MemoryLifecycleReason::Forgotten),
            StatusCode::CONFLICT,
            "memory.forgotten",
        ),
    ] {
        let refusal = ErrorResponse {
            code,
            category,
            message: "replacement refused".into(),
            details: reason.map(|lifecycle_reason| ErrorDetails {
                field: None,
                expected: None,
                actual: None,
                lifecycle_reason: Some(lifecycle_reason),
            }),
            retry_after_ms: None,
        };
        let (status, problem, handle) = delegated(
            Script::refusing(&refusal),
            MEMORY_SUPERSEDE_PATH,
            body,
            &subject,
        )
        .await;
        assert_eq!(status, expected_status, "{problem}");
        assert_eq!(problem["code"], expected_code);
        assert_eq!(problem["status"], expected_status.as_u16());
        assert_eq!(problem["receipt"]["op"], "memory_supersede");
        assert_eq!(handle.opcodes(), [Opcode::MemorySupersedeReq.as_u16()]);
    }
}

async fn restore_http(
    state: EdgeState,
    id: u128,
    headers: &[(&str, &str)],
) -> (StatusCode, HeaderMap, serde_json::Value) {
    let mut request = Request::builder()
        .method("POST")
        .uri(format!("/v1/memories/{id}/restore"));
    for (name, value) in headers {
        request = request.header(*name, *value);
    }
    let response = brain_edge::app::router(state)
        .oneshot(request.body(Body::empty()).expect("build restore request"))
        .await
        .expect("router response");
    let (parts, body) = response.into_parts();
    let bytes = axum::body::to_bytes(body, 1 << 20)
        .await
        .expect("read body");
    (
        parts.status,
        parts.headers,
        serde_json::from_slice(&bytes).expect("JSON body"),
    )
}

#[tokio::test]
async fn memories_restore_projects_forget_deadline_and_outcomes() {
    let (addr, handle) = spawn_scripted_mock(Script::default()).await;
    let state = EdgeState::with_resolver(config(addr), Arc::new(DelegatingResolver));
    let id = LIFECYCLE_MEMORY_ID;
    for (memory_id, hard, deadline) in
        [(id, false, json!(123)), (id - (1 << 16), true, json!(null))]
    {
        let (status, body) = send(
            state.clone(),
            "DELETE",
            "/v1/memories",
            Some(&json!({"memory_id": memory_id.to_string(), "hard": hard}).to_string()),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(
            body,
            json!({
                "memory_id": memory_id.to_string(),
                "was_already_forgotten": false,
                "edges_removed": 3,
                "restore_until": deadline,
            })
        );
    }

    for (key, outcome) in [("caller-key", "restored"), ("repeat-key", "already_active")] {
        let (status, headers, body) = restore_http(
            state.clone(),
            id,
            &[("x-brain-subject", "end-user-42"), ("idempotency-key", key)],
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert!(headers.contains_key("x-request-id"));
        assert_eq!(
            body,
            json!({"memory_id": id.to_string(), "outcome": outcome})
        );
    }

    let op = Opcode::RestoreReq;
    assert_eq!(
        handle.opcodes(),
        [
            Opcode::ForgetReq.as_u16(),
            Opcode::ForgetReq.as_u16(),
            op.as_u16(),
            op.as_u16(),
        ]
    );
    for frame in handle
        .frames()
        .iter()
        .filter(|frame| frame.opcode == op.as_u16())
    {
        let request: RestoreRequest =
            from_cbor_bytes(request_body(frame)).expect("restore request");
        assert_eq!(request.memory_id, id);
        let actor = request.act_as.expect("delegated identity");
        assert_eq!(actor.namespace, "acme");
        assert_eq!(actor.space, "support-bot");
        assert_eq!(actor.subject, "end-user-42");
    }
    let options = captured_options(&handle, op);
    for (option, key) in options.iter().zip(["caller-key", "repeat-key"]) {
        assert_eq!(
            option.idempotency_key,
            Some(brain_db_sdk::idempotency::native_key(
                "acme",
                "support-bot",
                key,
            ))
        );
    }
}

#[tokio::test]
async fn memories_restore_refuses_hard_expired_foreign_and_missing_subject() {
    const INSTANCE: &str = "/v1/memories/{id}/restore";
    let (addr, handle) = spawn_scripted_mock(Script::default()).await;
    let state = EdgeState::with_resolver(config(addr), Arc::new(DelegatingResolver));
    let (status, headers, problem) = restore_http(state, 1 << 16, &[]).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{problem}");
    assert_eq!(headers["content-type"], "application/problem+json");
    assert_eq!(problem["code"], "scope.subject_required");
    assert_eq!(handle.opcodes(), Vec::<u16>::new());

    let mut missing_problem = None;
    for (id, code, category, reason, expected_status, expected_code) in [
        (
            1 << 16,
            ErrorCodeWire::TransactionConflict,
            ErrorCategoryWire::Conflict,
            Some(MemoryLifecycleReason::HardForgotten),
            StatusCode::CONFLICT,
            "memory.hard_forgotten",
        ),
        (
            2 << 16,
            ErrorCodeWire::TransactionConflict,
            ErrorCategoryWire::Conflict,
            Some(MemoryLifecycleReason::RestoreWindowClosed),
            StatusCode::CONFLICT,
            "memory.restore_window_closed",
        ),
        (
            3 << 16,
            ErrorCodeWire::MemoryNotFound,
            ErrorCategoryWire::NotFound,
            None,
            StatusCode::NOT_FOUND,
            "resource.not_found",
        ),
        (
            4 << 16,
            ErrorCodeWire::MemoryNotFound,
            ErrorCategoryWire::NotFound,
            None,
            StatusCode::NOT_FOUND,
            "resource.not_found",
        ),
        (
            5 << 16,
            ErrorCodeWire::PermissionDenied,
            ErrorCategoryWire::Authorization,
            None,
            StatusCode::FORBIDDEN,
            "auth.forbidden",
        ),
    ] {
        let refusal = ErrorResponse {
            code,
            category,
            message: if expected_status == StatusCode::NOT_FOUND {
                "memory not found".into()
            } else {
                "restore refused".into()
            },
            details: reason.map(|lifecycle_reason| ErrorDetails {
                field: None,
                expected: None,
                actual: None,
                lifecycle_reason: Some(lifecycle_reason),
            }),
            retry_after_ms: None,
        };
        let (addr, handle) = spawn_scripted_mock(Script::refusing(&refusal)).await;
        let state = EdgeState::with_resolver(config(addr), Arc::new(DelegatingResolver));
        let (status, headers, mut problem) =
            restore_http(state, id, &[("x-brain-subject", "end-user-42")]).await;
        assert_eq!(status, expected_status, "{problem}");
        assert_eq!(headers["content-type"], "application/problem+json");
        assert_eq!(problem["code"], expected_code);
        assert_eq!(problem["status"], expected_status.as_u16());
        assert_eq!(problem["instance"], INSTANCE);
        assert_eq!(problem["receipt"]["op"], "restore");
        assert_eq!(
            problem["trace_id"],
            headers["x-request-id"].to_str().expect("request ID")
        );
        assert_eq!(handle.opcodes(), [Opcode::RestoreReq.as_u16()]);
        let request: RestoreRequest = sent(&handle, Opcode::RestoreReq);
        assert_eq!(request.memory_id, id);
        if status == StatusCode::NOT_FOUND {
            let fields = problem.as_object_mut().expect("Problem object");
            fields.remove("trace_id").expect("trace ID");
            // The engine responds identically for the missing and foreign IDs.
            if let Some(missing) = &missing_problem {
                assert_eq!(&problem, missing);
            } else {
                missing_problem = Some(problem);
            }
        }
    }
}

async fn reextract_http(
    state: EdgeState,
    id: &str,
    headers: &[(&str, &str)],
) -> (StatusCode, HeaderMap, serde_json::Value) {
    let mut request = Request::builder()
        .method("POST")
        .uri(format!("/v1/memories/{id}/reextract"));
    for (name, value) in headers {
        request = request.header(*name, *value);
    }
    let response = brain_edge::app::router(state)
        .oneshot(
            request
                .body(Body::empty())
                .expect("build reextract request"),
        )
        .await
        .expect("router response");
    let (parts, body) = response.into_parts();
    let bytes = axum::body::to_bytes(body, 1 << 20)
        .await
        .expect("read body");
    (
        parts.status,
        parts.headers,
        serde_json::from_slice(&bytes).expect("JSON body"),
    )
}

#[tokio::test]
async fn memories_reextract_projects_outcomes_and_lsn() {
    let id = LIFECYCLE_MEMORY_ID;
    let op = Opcode::ReextractReq;
    for (outcome, label, write_lsn, key) in [
        (ReextractOutcome::Queued, "queued", u64::MAX - 1, "retry"),
        (
            ReextractOutcome::AlreadyExtracted,
            "already_extracted",
            42,
            "repeat",
        ),
    ] {
        let (addr, handle) = spawn_scripted_mock(Script {
            reextract: Some(ReextractResponse {
                memory_id: id,
                outcome,
                write_lsn,
            }),
            ..Script::default()
        })
        .await;
        let state = EdgeState::with_resolver(config(addr), Arc::new(DelegatingResolver));
        let (status, headers, body) = reextract_http(
            state,
            &id.to_string(),
            &[("x-brain-subject", "end-user-42"), ("idempotency-key", key)],
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert!(headers.contains_key("x-request-id"));
        assert_eq!(
            body,
            json!({
                "memory_id": id.to_string(),
                "outcome": label,
                "write_lsn": write_lsn.to_string(),
            })
        );
        assert_eq!(handle.opcodes(), [op.as_u16()]);
        let request: ReextractRequest = sent(&handle, op);
        assert_eq!(request.memory_id, id);
        let actor = request.act_as.expect("delegated identity");
        assert_eq!(actor.namespace, "acme");
        assert_eq!(actor.space, "support-bot");
        assert_eq!(actor.subject, "end-user-42");
        assert_eq!(
            captured_options(&handle, op)[0].idempotency_key,
            Some(brain_db_sdk::idempotency::native_key(
                "acme",
                "support-bot",
                key
            ))
        );
    }
}

#[tokio::test]
async fn memories_reextract_refuses_forgotten_foreign_and_missing_subject() {
    const INSTANCE: &str = "/v1/memories/{id}/reextract";
    let (addr, handle) = spawn_scripted_mock(Script::default()).await;
    let state = EdgeState::with_resolver(config(addr), Arc::new(DelegatingResolver));
    let subject = [("x-brain-subject", "end-user-42")];
    for (id, request_headers, code) in [
        ("65536", &[][..], "scope.subject_required"),
        ("bad-id", &subject[..], "request.malformed"),
    ] {
        let (status, headers, problem) = reextract_http(state.clone(), id, request_headers).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{problem}");
        assert_eq!(headers["content-type"], "application/problem+json");
        assert_eq!(problem["code"], code);
        assert_eq!(handle.opcodes(), Vec::<u16>::new());
    }

    let mut missing_problem = None;
    for (id, code, category, message, reason, expected_status, expected_code) in [
        (
            "65536",
            ErrorCodeWire::TransactionConflict,
            ErrorCategoryWire::Conflict,
            "memory is forgotten",
            Some(MemoryLifecycleReason::Forgotten),
            StatusCode::CONFLICT,
            "memory.forgotten",
        ),
        (
            "196608",
            ErrorCodeWire::MemoryNotFound,
            ErrorCategoryWire::NotFound,
            "memory not found",
            None,
            StatusCode::NOT_FOUND,
            "resource.not_found",
        ),
        (
            "262144",
            ErrorCodeWire::MemoryNotFound,
            ErrorCategoryWire::NotFound,
            "memory not found",
            None,
            StatusCode::NOT_FOUND,
            "resource.not_found",
        ),
        (
            "327680",
            ErrorCodeWire::PermissionDenied,
            ErrorCategoryWire::Authorization,
            "encode grant required",
            None,
            StatusCode::FORBIDDEN,
            "auth.forbidden",
        ),
    ] {
        let refusal = ErrorResponse {
            code,
            category,
            message: message.into(),
            details: reason.map(|lifecycle_reason| ErrorDetails {
                field: None,
                expected: None,
                actual: None,
                lifecycle_reason: Some(lifecycle_reason),
            }),
            retry_after_ms: None,
        };
        let (addr, handle) = spawn_scripted_mock(Script::refusing(&refusal)).await;
        let state = EdgeState::with_resolver(config(addr), Arc::new(DelegatingResolver));
        let (status, headers, mut problem) = reextract_http(state, id, &subject).await;
        assert_eq!(status, expected_status, "{problem}");
        assert_eq!(headers["content-type"], "application/problem+json");
        assert_eq!(problem["code"], expected_code);
        assert_eq!(problem["status"], expected_status.as_u16());
        assert_eq!(problem["instance"], INSTANCE);
        assert_eq!(problem["receipt"]["op"], "reextract");
        assert_eq!(
            problem["trace_id"],
            headers["x-request-id"].to_str().expect("request ID")
        );
        assert_eq!(handle.opcodes(), [Opcode::ReextractReq.as_u16()]);
        let request: ReextractRequest = sent(&handle, Opcode::ReextractReq);
        assert_eq!(request.memory_id.to_string(), id);
        if status == StatusCode::NOT_FOUND {
            let fields = problem.as_object_mut().expect("Problem object");
            fields.remove("trace_id").expect("trace ID");
            if let Some(missing) = &missing_problem {
                assert_eq!(&problem, missing);
            } else {
                missing_problem = Some(problem);
            }
        }
    }
}

/// An entity create naming no end user is a tenant-owned entity: the edge
/// requires no subject, forwards the delegated identity with an empty subject,
/// and passes the aliases to Brain unchanged for Brain to bound and normalise.
#[tokio::test]
async fn entity_create_needs_no_subject_and_forwards_aliases_verbatim() {
    let (status, json, handle) = delegated(
        Script::default(),
        "/v1/entities",
        r#"{"entity_type_id":1,"canonical_name":"Grace Hopper","aliases":["Amazing Grace"," amazing grace "]}"#,
        &[],
    )
    .await;

    assert_eq!(status, StatusCode::OK, "{json}");
    assert_eq!(json["entity_id"], ENTITY);
    let req: EntityCreateRequest = sent(&handle, Opcode::EntityCreateReq);
    assert_eq!(req.aliases, ["Amazing Grace", " amazing grace "]);
    let act_as = req.act_as.expect("the delegated identity reaches the wire");
    assert!(act_as.subject.is_empty(), "no header claims no subject");
    assert_eq!(act_as.namespace, "acme");
    assert_eq!(act_as.space, "support-bot");
}

/// Brain bounds aliases; its refusal reaches the caller as a 400 naming the
/// `aliases` field, with the message intact.
#[tokio::test]
async fn an_entity_create_alias_refusal_is_a_400_naming_aliases() {
    let message = "invalid aliases: at most 8 aliases";
    let nine: Vec<String> = (0..9).map(|i| format!("\"alias {i}\"")).collect();
    let body = format!(
        r#"{{"entity_type_id":1,"canonical_name":"Alice","aliases":[{}]}}"#,
        nine.join(",")
    );
    let (status, json, handle) = delegated(
        Script::refusing(&ErrorResponse {
            details: Some(ErrorDetails {
                field: Some("aliases".into()),
                expected: None,
                actual: None,
                lifecycle_reason: None,
            }),
            ..invalid_argument(message)
        }),
        "/v1/entities",
        &body,
        &[],
    )
    .await;

    assert_passed_through("POST /v1/entities", status, &json, message);
    assert!(json.get("expected").is_none(), "{json}");
    assert!(json.get("actual").is_none(), "{json}");
    let req: EntityCreateRequest = sent(&handle, Opcode::EntityCreateReq);
    assert_eq!(req.aliases.len(), 9, "the edge does not trim the list");
}

/// A statement create runs as the delegated identity of the request's own
/// space and answers 201 with the new claim's ids.
#[tokio::test]
async fn statement_create_runs_as_the_delegated_identity() {
    let (status, json, handle) = delegated(
        Script::default(),
        "/v1/statements",
        r#"{"kind":"fact","subject":"21212121-2121-2121-2121-212121212121","predicate":"role","object":{"kind":"value","value":{"type":"text","value":"Engineer"}}}"#,
        &[],
    )
    .await;

    assert_eq!(status, StatusCode::CREATED, "{json}");
    assert_eq!(json["statement_id"], STATEMENT);
    assert_eq!(json["chain_root"], STATEMENT);
    assert!(json["auto_superseded"].is_null(), "{json}");
    let req: StatementCreateRequest = sent(&handle, Opcode::StatementCreateReq);
    let act_as = req.act_as.expect("the delegated identity reaches the wire");
    assert_eq!(act_as.namespace, "acme");
    assert_eq!(act_as.space, "support-bot");
}

// --- engine refusals, end to end -------------------------------------------

const ENTITY: &str = "07070707-0707-0707-0707-070707070707";
const RELATION: &str = "10101010-1010-1010-1010-101010101010";
const STATEMENT: &str = "20202020-2020-2020-2020-202020202020";

/// Brain's wording for a graph edit an exact space does not record.
fn graph_refusal(op: &str) -> String {
    format!(
        "{op} is not supported on an exact space: its graph is written by extraction, ENTITY_CREATE and RELATION_CREATE"
    )
}

/// Brain's wording for a statement edit an exact space does not record.
fn statement_refusal(op: &str) -> String {
    format!(
        "{op} is not supported on an exact space: its claims are read through STATEMENT_GET, STATEMENT_LIST, STATEMENT_HISTORY and RECALL"
    )
}

const SPACE_NOT_FOUND: &str =
    "space not found: this space was never created; create it with SPACE_CREATE first";

fn invalid_argument(message: &str) -> ErrorResponse {
    ErrorResponse {
        code: ErrorCodeWire::InvalidArgument,
        category: ErrorCategoryWire::Validation,
        message: message.into(),
        details: None,
        retry_after_ms: None,
    }
}

/// Drive one request through the real router against a mock Brain that
/// answers every op per `script`, and return what the caller got.
async fn scripted(
    script: Script,
    method: &str,
    path: &str,
    body: Option<&str>,
) -> (StatusCode, serde_json::Value, Script) {
    let (brain_addr, handle) = spawn_scripted_mock(script).await;
    let state = mock_state_for(brain_addr);
    let (status, json) = send(state, method, path, body).await;
    (status, json, handle)
}

const REASONING_ROUTES: [(&str, &str, Opcode); 2] = [
    (
        "/v1/plan",
        r#"{"start":{"text":"at home"},"goal":{"text":"at work"}}"#,
        Opcode::PlanReq,
    ),
    (
        "/v1/reason",
        r#"{"observation":{"text":"the ground is wet"}}"#,
        Opcode::ReasonReq,
    ),
];

const SPACE_REFUSAL_ROUTES: [(&str, &str, Opcode); 2] = [
    (
        "/v1/query/trace",
        r#"{"text":"at home"}"#,
        Opcode::QueryTraceReq,
    ),
    (
        "/v1/memories/vector",
        r#"{"text":"at home","vector":[0.1,0.2],"model_fingerprint":"0123456789abcdef0123456789abcdef"}"#,
        Opcode::EncodeVectorDirectReq,
    ),
];

const RELATION_PROPERTIES_BODY: &str = r#"{"relation_type":"worked alongside","definition":"collaborated on assigned work","from_entity":"11111111-1111-1111-1111-111111111111","to_entity":"12121212-1212-1212-1212-121212121212","properties":"0a0b"}"#;
const RELATION_SUPERSEDE_PATH: &str =
    "/v1/relations/10101010-1010-1010-1010-101010101010/supersede";

#[tokio::test]
async fn space_refusal_maps_native_codes_on_applicable_routes() {
    for (wire_code, problem_code, engine_code) in [
        (0x004D, "scope.space_required", "space_required"),
        (0x004E, "request.invalid", "exact_space_unsupported"),
    ] {
        let reasoning = if wire_code == 0x004D {
            REASONING_ROUTES.as_slice()
        } else {
            &[]
        };
        for &(path, body, opcode) in SPACE_REFUSAL_ROUTES.iter().chain(reasoning) {
            let refusal = RawErrorResponse {
                code: wire_code,
                category: ErrorCategoryWire::Validation as u8,
                message: "fixture refusal".into(),
                details: None,
                retry_after_ms: None,
            };
            let (status, json, handle) =
                scripted(Script::refusing(&refusal), "POST", path, Some(body)).await;
            assert_eq!(handle.opcodes(), vec![opcode.as_u16()], "{path}");
            assert_eq!(status, StatusCode::BAD_REQUEST, "{path}: {json}");
            assert_eq!(json["code"], problem_code, "{path}: {json}");
            assert_eq!(json["engine_code"], engine_code, "{path}: {json}");
        }
    }
}

#[tokio::test]
async fn space_refusal_preserves_missing_key_precedence() {
    let (brain_addr, handle) = spawn_scripted_mock(Script::refusing(&ErrorResponse {
        code: ErrorCodeWire::SpaceRequired,
        category: ErrorCategoryWire::Validation,
        message: "space required".into(),
        details: None,
        retry_after_ms: None,
    }))
    .await;
    let state = EdgeState::new(config(brain_addr));
    for (path, body) in SPACE_REFUSAL_ROUTES
        .map(|(path, body, _)| (path, body))
        .into_iter()
        .chain([
            ("/v1/relations", RELATION_PROPERTIES_BODY),
            (RELATION_SUPERSEDE_PATH, RELATION_PROPERTIES_BODY),
        ])
    {
        let (status, json) = send(state.clone(), "POST", path, Some(body)).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{path}: {json}");
        assert_eq!(json["code"], "auth.missing_key", "{path}: {json}");
        assert!(json.get("engine_code").is_none(), "{path}: {json}");
    }
    assert!(
        handle.opcodes().is_empty(),
        "unauthenticated requests must not reach Brain"
    );
}

fn assert_passed_through(route: &str, status: StatusCode, body: &serde_json::Value, message: &str) {
    assert_validation_refusal(route, status, body, message, "invalid_argument");
}

/// A Validation refusal reaches the caller as a 400 `request.invalid` with
/// Brain's message unchanged and the exact engine code beside it.
fn assert_validation_refusal(
    route: &str,
    status: StatusCode,
    body: &serde_json::Value,
    message: &str,
    engine_code: &str,
) {
    assert_eq!(status, StatusCode::BAD_REQUEST, "{route}: {body}");
    assert_eq!(body["code"], "request.invalid", "{route}: {body}");
    assert_eq!(body["detail"], message, "{route}: {body}");
    assert_eq!(body["engine_code"], engine_code, "{route}: {body}");
    assert!(
        body.get("request_id").is_none(),
        "{route}: nothing was withheld, so no request id is quoted: {body}"
    );
}

/// Each graph or statement edit an exact space refuses, by route: the op the
/// route sends and the refusal Brain answers it with.
#[tokio::test]
async fn exact_space_refusals_reach_the_caller_as_400_with_the_message_intact() {
    let relation_body = r#"{"relation_type":"brain:knows","from_entity":"11111111-1111-1111-1111-111111111111","to_entity":"12121212-1212-1212-1212-121212121212"}"#;
    let statement_body = r#"{"kind":"fact","subject":"21212121-2121-2121-2121-212121212121","predicate":"brain:works_at","object":{"kind":"value","value":{"type":"text","value":"Acme"}}}"#;
    let entity_path = format!("/v1/entities/{ENTITY}");
    let rename_path = format!("/v1/entities/{ENTITY}/rename");
    let merge_path = format!("/v1/entities/{ENTITY}/merge");
    let unmerge_path = format!("/v1/entities/{ENTITY}/unmerge");
    let relation_path = format!("/v1/relations/{RELATION}");
    let statement_path = format!("/v1/statements/{STATEMENT}");
    let statement_supersede_path = format!("/v1/statements/{STATEMENT}/supersede");

    let cases: [(&str, &str, Option<&str>, Opcode, String); 9] = [
        (
            "PUT",
            entity_path.as_str(),
            Some(r#"{"canonical_name":"Alicia"}"#),
            Opcode::EntityUpdateReq,
            graph_refusal("ENTITY_UPDATE"),
        ),
        (
            "POST",
            rename_path.as_str(),
            Some(r#"{"new_canonical_name":"Alicia"}"#),
            Opcode::EntityRenameReq,
            graph_refusal("ENTITY_RENAME"),
        ),
        (
            "POST",
            merge_path.as_str(),
            Some(r#"{"merged":"08080808-0808-0808-0808-080808080808"}"#),
            Opcode::EntityMergeReq,
            graph_refusal("ENTITY_MERGE"),
        ),
        (
            "POST",
            unmerge_path.as_str(),
            None,
            Opcode::EntityUnmergeReq,
            graph_refusal("ENTITY_UNMERGE"),
        ),
        (
            "DELETE",
            entity_path.as_str(),
            None,
            Opcode::EntityTombstoneReq,
            graph_refusal("ENTITY_TOMBSTONE"),
        ),
        (
            "POST",
            RELATION_SUPERSEDE_PATH,
            Some(relation_body),
            Opcode::RelationSupersedeReq,
            graph_refusal("RELATION_SUPERSEDE"),
        ),
        (
            "DELETE",
            relation_path.as_str(),
            None,
            Opcode::RelationTombstoneReq,
            graph_refusal("RELATION_TOMBSTONE"),
        ),
        (
            "POST",
            statement_supersede_path.as_str(),
            Some(statement_body),
            Opcode::StatementSupersedeReq,
            statement_refusal("STATEMENT_SUPERSEDE"),
        ),
        (
            "DELETE",
            statement_path.as_str(),
            None,
            Opcode::StatementTombstoneReq,
            statement_refusal("STATEMENT_TOMBSTONE"),
        ),
    ];

    for (method, path, body, opcode, message) in cases {
        let route = format!("{method} {path}");
        let script = Script::refusing(&ErrorResponse {
            code: ErrorCodeWire::ExactSpaceUnsupported,
            ..invalid_argument(&message)
        });
        let (status, json, handle) = scripted(script, method, path, body).await;
        assert_eq!(
            handle.opcodes(),
            vec![opcode.as_u16()],
            "{route} sends {opcode:?} and nothing else"
        );
        assert_validation_refusal(&route, status, &json, &message, "exact_space_unsupported");
    }
}

#[tokio::test]
async fn relation_writes_forward_open_wording_and_preserve_engine_refusals() {
    for (path, opcode, message) in [
        (
            "/v1/relations",
            Opcode::RelationCreateReq,
            "RELATION_CREATE properties are not supported on an exact space".to_owned(),
        ),
        (
            RELATION_SUPERSEDE_PATH,
            Opcode::RelationSupersedeReq,
            "RELATION_SUPERSEDE properties are not supported on an exact space".to_owned(),
        ),
    ] {
        for (wire_code, engine_code) in [
            (0x004E, "exact_space_unsupported"),
            (0x0040, "invalid_argument"),
        ] {
            let script = Script::refusing(&RawErrorResponse {
                code: wire_code,
                category: ErrorCategoryWire::Validation as u8,
                message: message.clone(),
                details: None,
                retry_after_ms: None,
            });
            let (status, json, handle) =
                scripted(script, "POST", path, Some(RELATION_PROPERTIES_BODY)).await;
            assert_eq!(handle.opcodes(), vec![opcode.as_u16()], "{path}");
            let relation = if opcode == Opcode::RelationCreateReq {
                sent::<RelationCreateRequest>(&handle, opcode)
            } else {
                sent::<RelationSupersedeRequest>(&handle, opcode).new_relation
            };
            assert_eq!(relation.relation_type, "worked alongside");
            assert_eq!(
                relation.definition.as_deref(),
                Some("collaborated on assigned work")
            );
            assert_eq!(relation.properties_blob, vec![0x0a, 0x0b], "{path}");
            assert_validation_refusal(path, status, &json, &message, engine_code);
        }
    }
}

/// The read routes, each with the opcode it sends first.
fn read_routes() -> [(&'static str, String, Option<&'static str>, Opcode); 7] {
    [
        ("GET", "/v1/memories".into(), None, Opcode::MemoryListReq),
        ("GET", "/v1/graph".into(), None, Opcode::GraphFetchReq),
        ("GET", "/v1/entities".into(), None, Opcode::EntityListReq),
        (
            "GET",
            format!("/v1/entities/{ENTITY}"),
            None,
            Opcode::EntityGetReq,
        ),
        (
            "GET",
            format!("/v1/entities/{ENTITY}/relations"),
            None,
            Opcode::RelationListFromReq,
        ),
        (
            "GET",
            "/v1/statements".into(),
            None,
            Opcode::StatementListReq,
        ),
        (
            "POST",
            "/v1/entities/resolve".into(),
            Some(r#"{"candidate_name":"Alice"}"#),
            Opcode::EntityResolveReq,
        ),
    ]
}

/// A read against a space that was never created is a request the caller
/// must change — create the space first — so it is a 400, not a 404.
#[tokio::test]
async fn a_read_of_a_never_created_space_is_a_400_not_a_404() {
    for (method, path, body, opcode) in read_routes() {
        let route = format!("{method} {path}");
        let script = Script::refusing(&invalid_argument(SPACE_NOT_FOUND));
        let (status, json, handle) = scripted(script, method, &path, body).await;
        assert_eq!(
            handle.opcodes(),
            vec![opcode.as_u16()],
            "{route} sends {opcode:?} and nothing else"
        );
        assert_passed_through(&route, status, &json, SPACE_NOT_FOUND);
    }
}

/// A resource Brain reports absent is a 404 on the same routes: the status
/// follows the category, not the words in the message.
#[tokio::test]
async fn a_not_found_frame_on_a_read_route_is_a_404() {
    let message = "entity not found";
    for (method, path, body, _opcode) in read_routes() {
        let route = format!("{method} {path}");
        let script = Script::refusing(&ErrorResponse {
            code: ErrorCodeWire::EntityNotFound,
            category: ErrorCategoryWire::NotFound,
            message: message.into(),
            details: None,
            retry_after_ms: None,
        });
        let (status, json, _handle) = scripted(script, method, &path, body).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{route}: {json}");
        assert_eq!(json["code"], "resource.not_found", "{route}: {json}");
        assert_eq!(json["detail"], message, "{route}: {json}");
    }
}

// --- POST /v1/spaces -------------------------------------------------------

/// The first provision creates the caller's space (201); a replay finds it
/// already there and succeeds with `created: false` (200).
#[tokio::test]
async fn provisioning_a_space_creates_it_once_and_replays_idempotently() {
    let (brain_addr, handle) = spawn_scripted_mock(Script::default()).await;
    let state = mock_state_for(brain_addr);

    let (status, body) = send(state.clone(), "POST", "/v1/spaces", None).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(body["space_id"], "acme:prod");
    assert_eq!(body["created"], true);
    assert_eq!(body["created_at_unix_nanos"], 1_700_000_000_u64);
    assert_eq!(body["memory_count"], 0);

    let (status, body) = send(state, "POST", "/v1/spaces", Some("{}")).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["space_id"], "acme:prod");
    assert_eq!(body["created"], false);

    assert_eq!(
        handle.opcodes(),
        vec![
            Opcode::SpaceCreateReq.as_u16(),
            Opcode::SpaceCreateReq.as_u16()
        ]
    );
}

/// A request to an optional-body route with exactly this `Content-Type` (or
/// none) and this body.
async fn send_optional_body(
    path: &str,
    content_type: Option<&str>,
    body: &'static str,
) -> (StatusCode, serde_json::Value) {
    let state = mock_state().await;
    let mut req = Request::builder().method("POST").uri(path);
    if let Some(ct) = content_type {
        req = req.header("content-type", ct);
    }
    let req = req.body(Body::from(body)).expect("build request");
    let resp = brain_edge::app::router(state)
        .oneshot(req)
        .await
        .expect("router response");
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), 1 << 20)
        .await
        .expect("read body");
    let json = serde_json::from_slice(&bytes).expect("every answer is json");
    (status, json)
}

/// Sending nothing provisions with the defaults, whatever `Content-Type`
/// the empty request declares.
#[tokio::test]
async fn provisioning_a_space_without_a_body_uses_the_defaults_under_any_content_type() {
    for ct in [None, Some("application/json"), Some("text/plain")] {
        let (status, body) = send_optional_body("/v1/spaces", ct, "").await;
        assert_eq!(status, StatusCode::CREATED, "{ct:?}: {body}");
        assert_eq!(body["created"], true, "{ct:?}: {body}");
    }
}

/// A JSON body is read whether or not the client declared its type.
#[tokio::test]
async fn provisioning_a_space_reads_a_json_body_with_or_without_content_type() {
    for ct in [None, Some("application/json")] {
        let (status, body) =
            send_optional_body("/v1/spaces", ct, r#"{"metadata":"tier=gold"}"#).await;
        assert_eq!(status, StatusCode::CREATED, "{ct:?}: {body}");
    }
}

/// A body that is not the route's JSON is refused in the error envelope, not
/// dropped — with or without a `Content-Type`.
#[tokio::test]
async fn provisioning_a_space_refuses_a_malformed_body_in_the_error_envelope() {
    for ct in [None, Some("application/json")] {
        let (status, body) = send_optional_body("/v1/spaces", ct, "{not json").await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{ct:?}: {body}");
        assert_eq!(body["code"], "request.malformed", "{ct:?}: {body}");

        let (status, body) = send_optional_body("/v1/spaces", ct, r#"{"metadata":5}"#).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{ct:?}: {body}");
        assert_eq!(body["code"], "validation.failed", "{ct:?}: {body}");
    }
    let (status, body) = send_optional_body("/v1/spaces", Some("text/plain"), "{}").await;
    assert_eq!(status, StatusCode::UNSUPPORTED_MEDIA_TYPE, "{body}");
    assert_eq!(body["code"], "request.unsupported_media", "{body}");
}

/// The materialize filters are read without a `Content-Type` too: an
/// out-of-range floor is refused before Brain is asked, either way.
#[tokio::test]
async fn materializing_directives_reads_a_body_with_or_without_content_type() {
    for ct in [None, Some("application/json")] {
        let (status, body) = send_optional_body(
            "/v1/procedural/materialize",
            ct,
            r#"{"min_confidence":2.0}"#,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{ct:?}: {body}");
        assert!(
            body["detail"].as_str().unwrap().contains("min_confidence"),
            "{ct:?}: {body}"
        );

        let (status, body) =
            send_optional_body("/v1/procedural/materialize", ct, r#"{"top_k":"many"}"#).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{ct:?}: {body}");
        assert_eq!(body["code"], "validation.failed", "{ct:?}: {body}");
    }
}

/// The default mock provisions too, so the route is served without a script.
#[tokio::test]
async fn provisioning_a_space_on_the_default_mock_is_a_201() {
    let state = mock_state().await;
    let (status, body) = send(state, "POST", "/v1/spaces", None).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(body["created"], true);
}

/// A refused provision maps by category like every other route: Validation
/// is a 400 carrying the message, Authorization a 403, Internal a 502 whose
/// engine detail is withheld.
#[tokio::test]
async fn a_refused_provision_maps_by_category() {
    let refused = "space name is not valid for this namespace";
    let (status, json, _) = scripted(
        Script::refusing(&invalid_argument(refused)),
        "POST",
        "/v1/spaces",
        None,
    )
    .await;
    assert_passed_through("POST /v1/spaces", status, &json, refused);

    let (status, json, _) = scripted(
        Script::refusing(&ErrorResponse {
            code: ErrorCodeWire::PermissionDenied,
            category: ErrorCategoryWire::Authorization,
            message: "this key may not create spaces".into(),
            details: None,
            retry_after_ms: None,
        }),
        "POST",
        "/v1/spaces",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{json}");
    assert_eq!(json["code"], "auth.forbidden");
    assert_eq!(json["engine_code"], "permission_denied");

    let (status, json, _) = scripted(
        Script::refusing(&ErrorResponse {
            code: ErrorCodeWire::InvalidArgument,
            category: ErrorCategoryWire::Internal,
            message: "registry shard 3 wal append failed".into(),
            details: None,
            retry_after_ms: None,
        }),
        "POST",
        "/v1/spaces",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_GATEWAY, "{json}");
    assert_eq!(json["code"], "engine.error");
    let message = json["detail"].as_str().expect("a message");
    assert!(
        !message.contains("wal") && !message.contains("shard"),
        "engine internals must not reach the caller: {message}"
    );
    assert_eq!(json["engine_code"], "invalid_argument", "{json}");
}

async fn put_credential(
    state: EdgeState,
    body: &str,
) -> (StatusCode, HeaderMap, serde_json::Value) {
    send_with_headers(state, "PUT", "/v1/llm-credential", Some(body)).await
}

fn assert_credential_put_problem(
    status: StatusCode,
    headers: &HeaderMap,
    body: &serde_json::Value,
    expected_status: StatusCode,
    code: &str,
) {
    assert_eq!(status, expected_status, "{body}");
    assert_eq!(headers["content-type"], "application/problem+json");
    assert_eq!(
        body["type"],
        format!(
            "https://errors.arc-labs.ai/{}",
            code.replace('.', "/").replace('_', "-")
        )
    );
    assert_eq!(body["status"], status.as_u16());
    assert_eq!(body["title"], status.canonical_reason().expect("reason"));
    assert_eq!(body["code"], code);
    assert_eq!(body["instance"], "/v1/llm-credential");
    let request_id = headers["x-request-id"].to_str().expect("request ID");
    assert_ne!(request_id, "");
    assert_eq!(body["trace_id"], request_id);
    assert!(
        body["detail"]
            .as_str()
            .is_some_and(|detail| !detail.is_empty())
    );
    assert!(!body.to_string().contains("fixture-key"));
    if status != StatusCode::UNPROCESSABLE_ENTITY && code != "llm_credential.base_url_key_required"
    {
        assert!(body.get("errors").is_none());
    }
}

async fn assert_credential_registered(
    input: &str,
    defaults: brain_edge::config::ProviderDefaultModels,
    provider: &str,
    model: &str,
    base_url: &str,
) {
    let (addr, script) = spawn_scripted_mock(Script::default()).await;
    let mut cfg = config(addr);
    cfg.provider_default_models = defaults;
    let state = EdgeState::with_resolver(cfg, Arc::new(AcceptingResolver));
    let (status, headers, body) = put_credential(state, input).await;

    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(!headers["x-request-id"].is_empty());
    assert_eq!(script.opcodes(), [Opcode::LlmCredentialPutReq.as_u16()]);
    let native: brain_db_sdk::wire::types::LlmCredentialPutRequest =
        sent(&script, Opcode::LlmCredentialPutReq);
    assert_eq!(native.kind, provider);
    assert_eq!(native.provider, provider);
    assert_eq!(native.model, model);
    assert_eq!(native.base_url, base_url);
    assert_eq!(native.api_key.as_deref(), Some("fixture-key"));
    let mut body = body;
    let receipt = body
        .as_object_mut()
        .and_then(|fields| fields.remove("receipt"))
        .expect("a registration carries its receipt");
    assert_eq!(receipt["op"], "llm_credential_put");
    assert_eq!(
        body,
        serde_json::json!({
            "provider": provider,
            "model": model,
            "base_url": base_url,
            "fingerprint": "…-key",
            "created_at_unix_nanos": 7_999_999_999_u64,
        })
    );
}

fn stored_credential(base_url: &str) -> Script {
    Script {
        credential: Some(brain_db_sdk::wire::types::LlmCredentialView {
            kind: "openai".into(),
            provider: "openai".into(),
            base_url: base_url.into(),
            model: "test-model".into(),
            fingerprint: "…test".into(),
            created_at_unix_nanos: 7,
            inherited: false,
        }),
        ..Script::default()
    }
}

#[tokio::test]
async fn put_credential_canonical_url_reaches_brain() {
    assert_credential_registered(
        r#"{"provider":"openai","api_key":"fixture-key","model":"test-model","base_url":"HTTPS://BÜCHER.example:443/inference/v1///"}"#,
        brain_edge::config::ProviderDefaultModels::default(),
        "openai",
        "test-model",
        "https://xn--bcher-kva.example/inference/v1",
    ).await;
}

#[tokio::test]
async fn put_credential_base_url_refusals_are_typed_and_precede_native_put() {
    let (addr, script) = spawn_scripted_mock(Script::default()).await;
    for (base_url, suffix) in [
        (" ", "invalid"),
        ("http://proxy.example/v1", "scheme"),
        ("https://fixture-userinfo@proxy.example/v1", "userinfo"),
        ("https://proxy.example/v1#x", "fragment"),
        ("https://proxy.example/v1?x", "query"),
        ("https://api.anthropic.com/", "path"),
        ("https://127.0.0.1/v1", "loopback"),
        ("https://[fc00::1]/v1", "private"),
        ("https://[fe80::1]/v1", "link_local"),
        ("https://100.64.0.1/v1", "cgnat"),
        ("https://239.0.0.1/v1", "multicast"),
        ("https://[::]/v1", "unspecified"),
        ("https://[fd00:ec2::254]/v1", "metadata"),
    ] {
        let input = json!({"provider":"openai","api_key":"fixture-key","base_url":base_url});
        let (status, headers, body) =
            put_credential(mock_state_for(addr), &input.to_string()).await;
        let code = format!("llm_credential.base_url_{suffix}");
        assert_credential_put_problem(
            status,
            &headers,
            &body,
            StatusCode::UNPROCESSABLE_ENTITY,
            &code,
        );
        assert_eq!(body["errors"][0]["field"], "base_url");
        assert_eq!(body["errors"][0]["code"], code);
        assert!(!body.to_string().contains("fixture-userinfo"));
    }
    assert_eq!(script.opcodes(), Vec::<u16>::new());
}

#[tokio::test]
async fn put_credential_without_key_forwards_a_model_only_update() {
    let (addr, script) = spawn_scripted_mock(Script::default()).await;
    let (status, _, body) = put_credential(
        mock_state_for(addr),
        r#"{"provider":"openai","base_url":"HTTPS://proxy.example:443/v1/","model":"next-model","api_key":null}"#,
    )
    .await;

    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["model"], "next-model");
    assert_eq!(body["base_url"], "https://proxy.example/v1");
    assert_eq!(script.opcodes(), [Opcode::LlmCredentialPutReq.as_u16()]);
    let frames = script.frames();
    let raw = request_body(&frames[0]);
    assert!(
        !raw.windows(b"api_key".len()).any(|w| w == b"api_key"),
        "a model-only update carries no api_key field on the wire"
    );
    let native: brain_db_sdk::wire::types::LlmCredentialPutRequest =
        sent(&script, Opcode::LlmCredentialPutReq);
    assert_eq!(native.api_key, None);
    assert_eq!(native.kind, "openai");
    assert_eq!(native.provider, "openai");
    assert_eq!(native.base_url, "https://proxy.example/v1");
    assert_eq!(native.model, "next-model");
}

#[tokio::test]
async fn put_credential_without_key_names_the_official_endpoint_when_base_url_is_omitted() {
    let (addr, script) = spawn_scripted_mock(Script::default()).await;
    let (status, _, body) = put_credential(
        mock_state_for(addr),
        r#"{"provider":"anthropic","model":"next-model"}"#,
    )
    .await;

    assert_eq!(status, StatusCode::OK, "{body}");
    let native: brain_db_sdk::wire::types::LlmCredentialPutRequest =
        sent(&script, Opcode::LlmCredentialPutReq);
    assert_eq!(native.api_key, None);
    assert_eq!(native.base_url, "https://api.anthropic.com/v1");
}

#[tokio::test]
async fn put_credential_keyless_identity_or_url_change_is_a_409_naming_api_key() {
    let (addr, script) = spawn_scripted_mock(Script::refusing(&ErrorResponse {
        code: ErrorCodeWire::LlmCredentialBaseUrlKeyRequired,
        category: ErrorCategoryWire::Conflict,
        message:
            "a new API key is required to register or change the credential provider or Base URL"
                .into(),
        details: None,
        retry_after_ms: None,
    }))
    .await;
    let (status, headers, body) = put_credential(
        mock_state_for(addr),
        r#"{"provider":"openai","base_url":"https://other.example/v1"}"#,
    )
    .await;

    assert_eq!(script.opcodes(), [Opcode::LlmCredentialPutReq.as_u16()]);
    assert_credential_put_problem(
        status,
        &headers,
        &body,
        StatusCode::CONFLICT,
        "llm_credential.base_url_key_required",
    );
    assert_eq!(body["engine_code"], "llm_credential_base_url_key_required");
    assert_eq!(body["errors"][0]["field"], "api_key");
    assert_eq!(
        body["errors"][0]["code"],
        "llm_credential.base_url_key_required"
    );
    assert!(headers.get("retry-after").is_none());
}

#[tokio::test]
async fn put_credential_empty_key_reaches_brain_as_a_supplied_key() {
    let (addr, script) = spawn_scripted_mock(Script::refusing(&invalid_argument(
        "api_key must not be empty",
    )))
    .await;
    let (status, headers, body) = put_credential(
        mock_state_for(addr),
        r#"{"provider":"openai","api_key":""}"#,
    )
    .await;

    assert_credential_put_problem(
        status,
        &headers,
        &body,
        StatusCode::UNPROCESSABLE_ENTITY,
        "validation.failed",
    );
    let native: brain_db_sdk::wire::types::LlmCredentialPutRequest =
        sent(&script, Opcode::LlmCredentialPutReq);
    assert_eq!(native.api_key.as_deref(), Some(""));
}

#[tokio::test]
async fn get_credential_projects_current_policy_and_redacts_legacy_url() {
    for (stored, exposed, allowed) in [
        (
            "HTTPS://BÜCHER.example:443/v1/",
            "https://xn--bcher-kva.example/v1",
            true,
        ),
        (
            "https://user:legacy-secret@proxy.example/v1?token=legacy-secret#legacy-secret",
            "https://proxy.example/v1",
            false,
        ),
    ] {
        let (addr, _) = spawn_scripted_mock(stored_credential(stored)).await;
        let (status, body) = send(mock_state_for(addr), "GET", "/v1/llm-credential", None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["base_url"], exposed);
        assert_eq!(body["base_url_allowed"], allowed);
        assert!(body.get("api_key").is_none());
        assert!(!body.to_string().contains("legacy-secret"));
    }
}

#[tokio::test]
async fn verify_credential_projects_native_outcomes() {
    use brain_db_sdk::wire::types::VerifyOutcome;
    for (outcome, expected, valid) in [
        (VerifyOutcome::Ok, "ok", Some(true)),
        (VerifyOutcome::Unauthorized, "unauthorized", Some(false)),
        (VerifyOutcome::NotFound, "not_found", Some(false)),
        (VerifyOutcome::Unreachable, "unreachable", None),
        (VerifyOutcome::RefusedByPolicy, "refused_by_policy", None),
        (VerifyOutcome::TlsError, "tls_error", None),
        (VerifyOutcome::Timeout, "timeout", None),
        (VerifyOutcome::RateLimited, "rate_limited", None),
    ] {
        let (addr, _) = spawn_scripted_mock(Script {
            verification: Some(outcome),
            ..Script::default()
        })
        .await;
        let (status, body) = send(
            mock_state_for(addr),
            "POST",
            "/v1/llm-credential/verify",
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["status"], expected);
        assert_eq!(
            body.get("valid").and_then(serde_json::Value::as_bool),
            valid
        );
        assert_eq!(body["provider"], "openai");
        assert_eq!(body.get("reason").is_some(), expected != "ok", "{body}");
        assert!(!body.to_string().contains("upstream fixture detail"));
    }
}

#[tokio::test]
async fn verify_without_a_stored_credential_is_the_missing_credential_conflict() {
    let (addr, script) = spawn_scripted_mock(Script::refusing(&ErrorResponse {
        code: ErrorCodeWire::LlmCredentialMissing,
        category: ErrorCategoryWire::Conflict,
        message: "no LLM provider credential for namespace acme".into(),
        details: None,
        retry_after_ms: None,
    }))
    .await;
    let (status, body) = send(
        mock_state_for(addr),
        "POST",
        "/v1/llm-credential/verify",
        None,
    )
    .await;

    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["code"], "llm_credential.missing");
    assert_eq!(body["engine_code"], "llm_credential_missing");
    assert_eq!(script.opcodes(), [Opcode::LlmCredentialVerifyReq.as_u16()]);
}

#[tokio::test]
async fn put_without_model_uses_provider_default() {
    assert_credential_registered(
        r#"{"provider":" OpenAI ","api_key":"fixture-key"}"#,
        brain_edge::config::ProviderDefaultModels::default(),
        "openai",
        "gpt-6.2-sol",
        "https://api.openai.com/v1",
    )
    .await;
    assert_credential_registered(
        r#"{"provider":"ANTHROPIC","api_key":"fixture-key","model":null}"#,
        brain_edge::config::ProviderDefaultModels::default(),
        "anthropic",
        "claude-haiku-4-5",
        "https://api.anthropic.com/v1",
    )
    .await;
}

#[tokio::test]
async fn put_with_model_keeps_it() {
    assert_credential_registered(
        r#"{"provider":"openai","api_key":"fixture-key","model":"caller-model"}"#,
        brain_edge::config::ProviderDefaultModels::default(),
        "openai",
        "caller-model",
        "https://api.openai.com/v1",
    )
    .await;
}

#[tokio::test]
async fn default_model_comes_from_config() {
    let defaults = brain_edge::config::ProviderDefaultModels::new(
        "configured-openai".into(),
        "configured-anthropic".into(),
    )
    .expect("valid configured models");
    assert_credential_registered(
        r#"{"provider":"openai","api_key":"fixture-key"}"#,
        defaults.clone(),
        "openai",
        "configured-openai",
        "https://api.openai.com/v1",
    )
    .await;
    assert_credential_registered(
        r#"{"provider":"anthropic","api_key":"fixture-key"}"#,
        defaults,
        "anthropic",
        "configured-anthropic",
        "https://api.anthropic.com/v1",
    )
    .await;
}

#[tokio::test]
async fn get_provider_defaults_returns_configured_models_before_registration() {
    let (addr, script) = spawn_scripted_mock(Script::default()).await;
    let state = EdgeState::with_resolver(
        EdgeConfig {
            provider_default_models: brain_edge::config::ProviderDefaultModels::new(
                "configured-openai".into(),
                "configured-anthropic".into(),
            )
            .expect("valid configured models"),
            ..config(addr)
        },
        Arc::new(AcceptingResolver),
    );
    let (status, body) = send(state, "GET", "/v1/llm-credential/defaults", None).await;
    assert_eq!(status, StatusCode::OK);
    let operations = script.opcodes();
    assert!(
        operations.is_empty(),
        "unexpected Brain operations: {operations:?}"
    );
    assert_eq!(
        body,
        json!({"openai": "configured-openai", "anthropic": "configured-anthropic"})
    );
}

#[tokio::test]
async fn put_unknown_provider_is_422() {
    let (addr, script) = spawn_scripted_mock(Script::default()).await;
    let state = mock_state_for(addr);
    for provider in ["unknown", "", "fixture-key"] {
        let input = serde_json::json!({"provider": provider, "api_key": "fixture-key"});
        let (status, headers, body) = put_credential(state.clone(), &input.to_string()).await;

        assert_credential_put_problem(
            status,
            &headers,
            &body,
            StatusCode::UNPROCESSABLE_ENTITY,
            "validation.failed",
        );
        assert_eq!(
            body["errors"],
            serde_json::json!([{
                "field": "provider",
                "code": "unsupported",
                "message": "expected one of openai, anthropic",
            }])
        );
    }
    assert_eq!(script.opcodes(), Vec::<u16>::new());
}

#[tokio::test]
async fn put_credential_malformed_and_invalid_bodies_are_distinct() {
    let (addr, script) = spawn_scripted_mock(Script::default()).await;
    let state = mock_state_for(addr);
    for (input, expected_status, code) in [
        (
            r#"{"api_key":"fixture-key","#,
            StatusCode::BAD_REQUEST,
            "request.malformed",
        ),
        (
            r#"{"provider":"fixture-key"}"#,
            StatusCode::UNPROCESSABLE_ENTITY,
            "validation.failed",
        ),
        (
            r#"{"api_key":"fixture-key"}"#,
            StatusCode::UNPROCESSABLE_ENTITY,
            "validation.failed",
        ),
        (
            r#"{"provider":"openai","api_key":"fixture-key","model":42}"#,
            StatusCode::UNPROCESSABLE_ENTITY,
            "validation.failed",
        ),
    ] {
        let (status, headers, body) = put_credential(state.clone(), input).await;
        assert_credential_put_problem(status, &headers, &body, expected_status, code);
    }
    assert_eq!(script.opcodes(), Vec::<u16>::new());
}

#[tokio::test]
async fn put_credential_blank_model_is_not_defaulted() {
    for model in ["", "   "] {
        let (addr, script) = spawn_scripted_mock(Script::refusing(&invalid_argument(
            "model must not be empty",
        )))
        .await;
        let input = serde_json::json!({"provider":"openai","api_key":"fixture-key","model":model});
        let (status, headers, body) =
            put_credential(mock_state_for(addr), &input.to_string()).await;

        assert_credential_put_problem(
            status,
            &headers,
            &body,
            StatusCode::UNPROCESSABLE_ENTITY,
            "validation.failed",
        );
        assert_eq!(script.opcodes(), [Opcode::LlmCredentialPutReq.as_u16()]);
        let native: brain_db_sdk::wire::types::LlmCredentialPutRequest =
            sent(&script, Opcode::LlmCredentialPutReq);
        assert_eq!(native.model, model);
    }
}

#[tokio::test]
async fn put_credential_requires_tenant_authentication() {
    let (addr, script) = spawn_scripted_mock(Script::default()).await;
    let (status, headers, body) = put_credential(
        EdgeState::new(config(addr)),
        r#"{"provider":"openai","api_key":"fixture-key"}"#,
    )
    .await;

    assert_credential_put_problem(
        status,
        &headers,
        &body,
        StatusCode::UNAUTHORIZED,
        "auth.missing_key",
    );
    assert_eq!(script.opcodes(), Vec::<u16>::new());
}

const EXPLICIT_CREDENTIAL: &str =
    r#"{"provider":"openai","model":"gpt-4o-mini","api_key":"fixture-key"}"#;

#[tokio::test]
async fn put_credential_store_failure_answers_store_failed() {
    let (addr, script) = spawn_scripted_mock(Script::refusing(&ErrorResponse {
        code: ErrorCodeWire::Internal,
        category: ErrorCategoryWire::Internal,
        message: "credential WAL append failed".into(),
        details: None,
        retry_after_ms: None,
    }))
    .await;
    let (status, headers, body) = put_credential(mock_state_for(addr), EXPLICIT_CREDENTIAL).await;

    assert_eq!(script.opcodes(), [Opcode::LlmCredentialPutReq.as_u16()]);
    assert_credential_put_problem(
        status,
        &headers,
        &body,
        StatusCode::BAD_GATEWAY,
        "llm_credential.store_failed",
    );
    assert_eq!(
        body["detail"], "the memory engine returned an error",
        "{body}"
    );
    assert!(!body.to_string().contains("WAL append failed"), "{body}");
}

#[tokio::test]
async fn put_credential_other_engine_errors_keep_their_codes() {
    let message = "provider model refused by Brain";
    let (addr, script) = spawn_scripted_mock(Script::refusing(&invalid_argument(message))).await;
    let (status, headers, body) = put_credential(mock_state_for(addr), EXPLICIT_CREDENTIAL).await;

    assert_eq!(script.opcodes(), [Opcode::LlmCredentialPutReq.as_u16()]);
    assert_credential_put_problem(
        status,
        &headers,
        &body,
        StatusCode::UNPROCESSABLE_ENTITY,
        "validation.failed",
    );
    assert_eq!(body["engine_code"], "invalid_argument");
    assert_eq!(body["detail"], "invalid credential input");
    assert!(!body.to_string().contains(message));
}

// --- native error payloads -------------------------------------------------

/// An ERROR fixture with raw numeric classifiers for wire-level assertions.
#[derive(serde::Serialize, serde::Deserialize)]
struct RawErrorResponse {
    code: u16,
    category: u8,
    message: String,
    details: Option<ErrorDetails>,
    retry_after_ms: Option<u32>,
}

#[tokio::test]
async fn native_exhaustion_uses_the_resource_code() {
    for (code, engine_code) in [
        (
            ErrorCodeWire::StreamLimitExceeded as u16,
            "stream_limit_exceeded",
        ),
        (
            ErrorCodeWire::TransactionLimitExceeded as u16,
            "transaction_limit_exceeded",
        ),
        (
            ErrorCodeWire::TransactionTooLarge as u16,
            "transaction_too_large",
        ),
    ] {
        let script = Script::refusing(&RawErrorResponse {
            code,
            category: ErrorCategoryWire::ResourceExhausted as u8,
            message: "engine resource ceiling".into(),
            details: None,
            retry_after_ms: None,
        });
        let (addr, handle) = spawn_scripted_mock(script).await;
        let (status, headers, body) =
            send_with_headers(mock_state_for(addr), "GET", "/v1/statements", None).await;

        assert_eq!(handle.opcodes(), vec![Opcode::StatementListReq.as_u16()]);
        assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(body["code"], "resource.exhausted", "{body}");
        assert_eq!(body["detail"], "engine resource ceiling", "{body}");
        assert_eq!(body["engine_code"], engine_code, "{body}");
        assert!(body.get("resets_at").is_none(), "{body}");
        assert!(!headers.contains_key(axum::http::header::RETRY_AFTER));
    }
}

#[tokio::test]
async fn native_error_with_foreign_classifier_is_refused() {
    for (code, category) in [
        (ErrorCodeWire::InvalidArgument as u16, 42),
        (0xfffe, ErrorCategoryWire::Validation as u8),
    ] {
        let raw = RawErrorResponse {
            code,
            category,
            message: "foreign error classifier".into(),
            details: None,
            retry_after_ms: None,
        };
        let (status, json, handle) =
            scripted(Script::refusing(&raw), "GET", "/v1/statements", None).await;
        assert_eq!(handle.opcodes(), vec![Opcode::StatementListReq.as_u16()]);
        assert_eq!(status, StatusCode::BAD_GATEWAY, "{json}");
        assert_eq!(json["code"], "engine.error", "{json}");
        assert_eq!(json["detail"], "the memory engine returned an error");
        assert!(json.get("engine_code").is_none(), "{json}");
    }
}

#[tokio::test]
async fn passthrough_engine_code_on_5xx() {
    for (category, code, status, problem_type, engine_code) in [
        (
            ErrorCategoryWire::Internal,
            ErrorCodeWire::StorageError,
            StatusCode::BAD_GATEWAY,
            "engine.error",
            "storage_error",
        ),
        (
            ErrorCategoryWire::Protocol,
            ErrorCodeWire::MalformedPayload,
            StatusCode::BAD_GATEWAY,
            "engine.error",
            "malformed_payload",
        ),
        (
            ErrorCategoryWire::Unavailable,
            ErrorCodeWire::ShardUnavailable,
            StatusCode::SERVICE_UNAVAILABLE,
            "engine.unavailable",
            "shard_unavailable",
        ),
        (
            ErrorCategoryWire::OperatorIntervention,
            ErrorCodeWire::ShardStorageFaulted,
            StatusCode::BAD_GATEWAY,
            "engine.operator_intervention",
            "shard_storage_faulted",
        ),
        (
            ErrorCategoryWire::ResourceExhausted,
            ErrorCodeWire::OutOfDisk,
            StatusCode::SERVICE_UNAVAILABLE,
            "engine.unavailable",
            "out_of_disk",
        ),
    ] {
        let refusal = ErrorResponse {
            code,
            category,
            message: "private engine detail".into(),
            details: None,
            retry_after_ms: None,
        };
        let (actual, body, mock) = scripted(
            Script::refusing(&refusal),
            "POST",
            "/v1/memories",
            Some(ENCODE_BODY),
        )
        .await;
        assert_eq!(actual, status, "{body}");
        assert_eq!(body["code"], problem_type);
        assert_eq!(body["engine_code"], engine_code);
        assert!(
            !body["detail"]
                .as_str()
                .unwrap()
                .contains("private engine detail")
        );
        assert_eq!(mock.opcodes(), [Opcode::EncodeReq.as_u16()]);
    }
}

const ENCODE_BODY: &str = r#"{"text":"remember this"}"#;
const RECALL_BODY: &str = r#"{"query":"dark mode"}"#;
const TRACEPARENT: &str = "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01";

fn captured_options(handle: &Script, opcode: Opcode) -> Vec<RequestEnvelope> {
    handle
        .frames()
        .iter()
        .filter(|frame| frame.opcode == opcode.as_u16())
        .map(|frame| {
            from_cbor_prefix(&frame.payload)
                .expect("decode request envelope")
                .0
        })
        .collect()
}

#[tokio::test]
async fn passthrough_idempotency_key_forwarded() {
    let (addr, handle) = spawn_scripted_mock(Script::default()).await;
    let ordinary = mock_state_for(addr);
    let delegated = EdgeState::with_resolver(config(addr), Arc::new(DelegatingResolver));
    for state in [ordinary.clone(), ordinary, delegated] {
        let response = brain_edge::app::router(state)
            .oneshot(
                Request::post("/v1/memories")
                    .header("content-type", "application/json")
                    .header("idempotency-key", "caller-key")
                    .header("x-brain-subject", "end-user-42")
                    .body(Body::from(ENCODE_BODY))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
    }
    let options = captured_options(&handle, Opcode::EncodeReq);
    let bound = brain_db_sdk::idempotency::native_key(
        "acme",
        "11000000-0000-0000-0000-00000000002a",
        "caller-key",
    );
    let delegated = brain_db_sdk::idempotency::native_key("acme", "support-bot", "caller-key");
    assert_ne!(bound, delegated);
    assert_eq!(
        options
            .iter()
            .map(|envelope| envelope.idempotency_key)
            .collect::<Vec<_>>(),
        [Some(bound), Some(bound), Some(delegated)]
    );
}

#[tokio::test]
async fn passthrough_idempotency_key_invalid() {
    for value in [String::new(), "has space".into(), "a".repeat(256)] {
        let (status, body, mock) = delegated(
            Script::default(),
            "/v1/memories",
            ENCODE_BODY,
            &[
                ("idempotency-key", &value),
                ("x-brain-subject", "end-user-42"),
            ],
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(body["code"], "idempotency_key.invalid");
        assert_eq!(mock.opcodes().len(), 0);
    }
}

#[tokio::test]
async fn passthrough_traceparent_forwarded() {
    let (status, body, mock) = delegated(
        Script::default(),
        "/v1/recall",
        RECALL_BODY,
        &[("traceparent", TRACEPARENT), ("tracestate", "vendor=value")],
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let options = captured_options(&mock, Opcode::RecallReq);
    let [options] = options.as_slice() else {
        panic!("expected one native recall")
    };
    let context = options
        .trace_context
        .as_ref()
        .expect("native trace context");
    assert_eq!(&context.traceparent, TRACEPARENT.as_bytes());
    assert_eq!(context.tracestate.as_deref(), Some("vendor=value"));
}

#[tokio::test]
async fn active_http_span_reaches_native_recall() {
    use opentelemetry::trace::{TraceContextExt, TracerProvider as _};
    use tracing::Instrument as _;
    use tracing::instrument::WithSubscriber as _;
    use tracing_opentelemetry::OpenTelemetrySpanExt as _;
    use tracing_subscriber::prelude::*;

    let provider = opentelemetry_sdk::trace::SdkTracerProvider::default();
    let subscriber = tracing_subscriber::registry()
        .with(tracing_opentelemetry::layer().with_tracer(provider.tracer("test")));
    async {
        let span = tracing::info_span!("http_request");
        let context = span.context();
        let trace = context.span();
        let ids = trace.span_context();
        assert!(ids.is_valid());
        let expected = format!(
            "00-{}-{}-{:02x}",
            ids.trace_id(),
            ids.span_id(),
            u8::from(ids.is_sampled())
        );
        let (status, body, mock) = delegated(
            Script::default(),
            "/v1/recall",
            RECALL_BODY,
            &[("traceparent", TRACEPARENT)],
        )
        .instrument(span)
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let options = captured_options(&mock, Opcode::RecallReq);
        let [request] = options.as_slice() else {
            panic!("expected one native recall");
        };
        let wire = request
            .trace_context
            .as_ref()
            .expect("native trace context");
        assert_eq!(wire.traceparent.as_slice(), expected.as_bytes());
    }
    .with_subscriber(subscriber)
    .await;
}

#[tokio::test]
async fn passthrough_malformed_traceparent() {
    let bad_state = "a".repeat(513);
    for headers in [
        &[("traceparent", "short")][..],
        &[(
            "traceparent",
            "01-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01",
        )],
        &[(
            "traceparent",
            "00-00000000000000000000000000000000-00f067aa0ba902b7-01",
        )],
        &[(
            "traceparent",
            "00-4bf92f3577b34da6a3ce929d0e0e4736-0000000000000000-01",
        )],
        &[(
            "traceparent",
            "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-0G",
        )],
        &[("traceparent", TRACEPARENT), ("tracestate", &bad_state)],
        &[("tracestate", "vendor=value")],
    ] {
        let (status, body, mock) =
            delegated(Script::default(), "/v1/recall", RECALL_BODY, headers).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{headers:?}: {body}");
        assert_eq!(body["code"], "trace_context.invalid");
        assert_eq!(mock.opcodes().len(), 0);
    }
}

#[tokio::test]
async fn memory_http_contract_encode_preserves_optional_creator() {
    for (body, expected) in [
        (
            r#"{"text":"remember this","source_context":{"creator":"Ada"}}"#,
            Some("Ada"),
        ),
        (r#"{"text":"remember this"}"#, None),
        (r#"{"text":"remember this","source_context":null}"#, None),
    ] {
        let (status, _, requests) =
            encode_with_headers(body, &[("x-brain-subject", "end-user-42")]).await;
        assert_eq!(status, StatusCode::OK);
        let [request] = requests.as_slice() else {
            panic!("expected one ENCODE");
        };
        assert_eq!(
            request
                .source_context
                .as_ref()
                .and_then(|source| source.creator.as_deref()),
            expected
        );
        assert_eq!(request.source_context.is_some(), expected.is_some());
        assert_eq!(request.text, "remember this");
    }
}

#[tokio::test]
async fn memory_http_contract_encode_forwards_scoped_source_context() {
    use brain_db_sdk::wire::types::{Attachment, Audience, Source};

    for submitter in [None, Some("Lin")] {
        let mut source = json!({
            "created_at": source_minute_json(),
            "creator": "Ada",
            "audience": [{"agent": "Sam", "primary": true}, {"agent": "Jo", "primary": false}],
            "source": {"id": "shift-23", "title": "Shift log", "part_of": "operations"},
            "attachments": [{"media_type": "image/jpeg", "text": "Rack photo"}]
        });
        if let Some(submitter) = submitter {
            source["submitter"] = json!(submitter);
            source["lang"] = json!("en");
            source["region"] = json!("US");
        }
        let input = json!({"text": ASSERTION_UTTERANCE, "source_context": source}).to_string();
        let (status, body, requests) =
            encode_with_headers(&input, &[("x-brain-subject", "end-user-42")]).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let [request] = requests.as_slice() else {
            panic!("expected one ENCODE");
        };
        assert_eq!(request.text, ASSERTION_UTTERANCE);
        let actor = request.act_as.as_ref().expect("delegated actor");
        assert_eq!(actor.namespace, "acme");
        assert_eq!(actor.space, "support-bot");
        assert_eq!(actor.subject, "end-user-42");
        let source = request.source_context.as_ref().expect("source context");
        assert_eq!(source.created_at, Some(SOURCE_MINUTE));
        assert_eq!(source.creator.as_deref(), Some("Ada"));
        assert_eq!(source.submitter.as_deref(), submitter);
        assert_eq!(source.lang.as_deref(), submitter.map(|_| "en"));
        assert_eq!(source.region.as_deref(), submitter.map(|_| "US"));
        assert_eq!(
            source.audience,
            [
                Audience {
                    agent: "Sam".into(),
                    primary: true
                },
                Audience {
                    agent: "Jo".into(),
                    primary: false
                },
            ]
        );
        assert_eq!(
            source.source,
            Some(Source {
                id: Some("shift-23".into()),
                title: Some("Shift log".into()),
                part_of: Some("operations".into()),
            })
        );
        assert_eq!(
            source.attachments,
            [Attachment {
                media_type: "image/jpeg".into(),
                text: "Rack photo".into(),
            }]
        );
    }
}

#[tokio::test]
async fn memory_http_contract_encode_keeps_exact_signed_decimal_instants() {
    use brain_db_sdk::wire::types::ZoneOffset;

    for (nanos, zone) in [
        (-9_007_199_254_740_993_i128, None),
        (9_007_199_254_740_993, Some(86_399)),
    ] {
        let mut created_at = json!({"value": {"instant": nanos.to_string()}, "precision": "nanos"});
        if let Some(offset) = zone {
            created_at["zone"] = json!({"offset": offset});
        }
        let input =
            json!({"text": ASSERTION_UTTERANCE, "source_context": {"created_at": created_at}})
                .to_string();
        let (status, body, requests) =
            encode_with_headers(&input, &[("x-brain-subject", "end-user-42")]).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let [request] = requests.as_slice() else {
            panic!("expected one ENCODE");
        };
        assert_eq!(
            request
                .source_context
                .as_ref()
                .expect("source context")
                .created_at,
            Some(CreatedAt {
                value: TimePoint::Instant(nanos),
                precision: TimePrecision::Nanos,
                zone: zone.map(|offset| Zone::Offset(
                    ZoneOffset::try_from(offset).expect("valid offset")
                )),
            })
        );
    }
}

#[tokio::test]
async fn memory_http_contract_encode_refuses_invalid_source_time_before_forwarding() {
    let mut invalid_date = source_minute_json();
    invalid_date["value"]["civil"]["month"] = json!(2);
    invalid_date["value"]["civil"]["day"] = json!(29);
    let mut invalid_precision = source_minute_json();
    invalid_precision["precision"] = json!("invalid");
    let mut uncertain_precision = source_minute_json();
    uncertain_precision["precision"] = json!("unknown_within_range");
    let invalid_zone =
        json!({"value": {"instant": "1"}, "precision": "nanos", "zone": {"offset": 86_400}});
    let floating_instant =
        json!({"value": {"instant": "1"}, "precision": "nanos", "zone": "floating"});
    for input in [
        json!({"text": "a memory", "source_context": {"created_at": invalid_date}}),
        json!({"text": "a memory", "source_context": {"created_at": invalid_precision}}),
        json!({"text": "a memory", "source_context": {"created_at": uncertain_precision}}),
        json!({"text": "a memory", "source_context": {"created_at": invalid_zone}}),
        json!({"text": "a memory", "source_context": {"created_at": floating_instant}}),
        json!({"text": "a memory", "source_context": {"lang": "en_US"}}),
        json!({"text": "a memory", "occurred_at_unix_nanos": 1}),
        json!({"text": "a memory", "occurred_at_unix_nanos": null}),
        json!({"text": "a memory", "source_context": {"created_at": {
            "value": {"instant": "170141183460469231731687303715884105728"}, "precision": "nanos"
        }}}),
        json!({"text": "a memory", "source_context": {"created_at": {
            "value": {"instant": 1}, "precision": "nanos"
        }}}),
    ] {
        let (status, body, requests) =
            encode_with_headers(&input.to_string(), &[("x-brain-subject", "end-user-42")]).await;
        let code = match status {
            StatusCode::BAD_REQUEST => "request.malformed",
            StatusCode::UNPROCESSABLE_ENTITY => "validation.failed",
            _ => panic!("expected input refusal for {input}: {status} {body}"),
        };
        assert_eq!(body["code"], code, "{input}: {body}");
        assert_eq!(body["status"], status.as_u16(), "{input}: {body}");
        assert!(requests.is_empty(), "invalid input reached ENCODE: {input}");
    }
}

#[tokio::test]
async fn memory_http_contract_direct_vector_forwards_source_and_vector() {
    use brain_db_sdk::wire::cbor::le_bytes_to_f32_vec;
    use brain_db_sdk::wire::types::EncodeVectorDirectRequest;

    let input = json!({
        "text": ASSERTION_UTTERANCE,
        "source_context": inspection_source_json(),
        "vector": [0.25, -0.5],
        "model_fingerprint": "0123456789abcdef0123456789abcdef"
    })
    .to_string();
    let (status, body, mock) = scripted(
        Script::default(),
        "POST",
        "/v1/memories/vector",
        Some(&input),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["ingested_at"], "1700000000");
    assert_eq!(body["memory_id"], "12345");
    assert_eq!(mock.opcodes(), [Opcode::EncodeVectorDirectReq.as_u16()]);
    let frames = mock.frames();
    let bytes = request_body(&frames[0]);
    let (request, consumed) =
        from_cbor_prefix::<EncodeVectorDirectRequest>(bytes).expect("decode direct vector request");
    assert_eq!(request.text, ASSERTION_UTTERANCE);
    assert_eq!(request.source_context, Some(inspection_source()));
    assert_eq!(
        le_bytes_to_f32_vec(&bytes[consumed..]).expect("trailing embedding"),
        [0.25, -0.5]
    );
}

#[tokio::test]
async fn memory_http_contract_writes_enforce_source_keys_and_attachment_cap() {
    use brain_db_sdk::wire::types::EncodeVectorDirectRequest;

    let (addr, mock) = spawn_scripted_mock(Script::default()).await;
    let state = mock_state_for(addr);
    let attachment = json!({"media_type": "text/plain", "text": "Shift note"});
    let attachments = vec![attachment.clone(); 16];
    let mut oversize = attachments.clone();
    oversize.push(attachment);
    for (path, opcode) in [
        ("/v1/memories", Opcode::EncodeReq),
        ("/v1/memories/vector", Opcode::EncodeVectorDirectReq),
    ] {
        let mut input = json!({"text": ASSERTION_UTTERANCE});
        if opcode == Opcode::EncodeVectorDirectReq {
            input["vector"] = json!([0.25, -0.5]);
            input["model_fingerprint"] = json!("0123456789abcdef0123456789abcdef");
        }

        let mut valid = input.clone();
        valid["source_context"] = json!({"attachments": attachments});
        let (status, body) = send(state.clone(), "POST", path, Some(&valid.to_string())).await;
        assert_eq!(status, StatusCode::OK, "{path}: {body}");
        assert_eq!(body["ingested_at"], "1700000000");
        let source = if opcode == Opcode::EncodeReq {
            sent::<EncodeRequest>(&mock, opcode).source_context
        } else {
            let frames = mock.frames();
            let frame = frames
                .iter()
                .find(|frame| frame.opcode == opcode.as_u16())
                .expect("vector write reached Brain");
            from_cbor_prefix::<EncodeVectorDirectRequest>(request_body(frame))
                .expect("decode vector write")
                .0
                .source_context
        }
        .expect("source context");
        assert_eq!(source.attachments.len(), 16);
        assert!(source.created_at.is_none());

        let before = mock.opcodes();
        for (field, source) in [
            ("unexpected_key", json!({"unexpected_key": true})),
            ("ingested_at", json!({"ingested_at": null})),
            ("attachments", json!({"attachments": oversize})),
        ] {
            let mut invalid = input.clone();
            invalid["source_context"] = source;
            let (status, body) =
                send(state.clone(), "POST", path, Some(&invalid.to_string())).await;
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{path}: {body}");
            assert_eq!(body["code"], "validation.failed", "{path}: {body}");
            assert!(
                body["detail"].as_str().unwrap().contains(field),
                "{path}: {body}"
            );
        }
        let mut unknown = valid.clone();
        unknown["unexpected_key"] = json!(true);
        let (status, body) = send(state.clone(), "POST", path, Some(&unknown.to_string())).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{path}: {body}");
        assert_eq!(body["code"], "validation.failed", "{path}: {body}");
        assert!(body["detail"].as_str().unwrap().contains("unexpected_key"));
        for clock in [json!("9007199254740995"), serde_json::Value::Null] {
            let mut invalid = valid.clone();
            invalid["ingested_at"] = clock;
            let (status, body) =
                send(state.clone(), "POST", path, Some(&invalid.to_string())).await;
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{path}: {body}");
            assert_eq!(body["code"], "validation.failed", "{path}: {body}");
            assert!(
                body["detail"].as_str().unwrap().contains("ingested_at"),
                "{path}: {body}"
            );
        }
        assert_eq!(
            mock.opcodes(),
            before,
            "invalid writes must not reach Brain"
        );
    }
}

#[tokio::test]
async fn memory_http_contract_preserves_auth_and_native_scope_refusals() {
    let refusal = ErrorResponse {
        code: ErrorCodeWire::SpaceRequired,
        category: ErrorCategoryWire::Validation,
        message: "memory operation requires an exact space".into(),
        details: None,
        retry_after_ms: None,
    };
    let (addr, mock) = spawn_scripted_mock(Script::refusing(&refusal)).await;
    let standalone = EdgeState::new(config(addr));
    let scoped = mock_state_for(addr);
    for (method, path, input, opcode) in [
        (
            "POST",
            "/v1/memories",
            Some(r#"{"text":"Shift note"}"#),
            Opcode::EncodeReq,
        ),
        (
            "POST",
            "/v1/memories/vector",
            Some(SPACE_REFUSAL_ROUTES[1].1),
            Opcode::EncodeVectorDirectReq,
        ),
        (
            "GET",
            "/v1/memories/99/inspect?trace=true",
            None,
            Opcode::MemoryInspectReq,
        ),
        (
            "POST",
            "/v1/recall",
            Some(r#"{"query":"checks","include_trace":true}"#),
            Opcode::RecallReq,
        ),
    ] {
        let before = mock.opcodes();
        let (status, body) = send(standalone.clone(), method, path, input).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{path}: {body}");
        assert_eq!(body["code"], "auth.missing_key", "{path}: {body}");
        assert!(body.get("engine_code").is_none(), "{path}: {body}");
        assert_eq!(
            mock.opcodes(),
            before,
            "unauthenticated requests must not reach Brain"
        );

        let (status, body) = send(scoped.clone(), method, path, input).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{path}: {body}");
        assert_eq!(body["code"], "scope.space_required", "{path}: {body}");
        assert_eq!(body["engine_code"], "space_required", "{path}: {body}");
        assert_eq!(
            mock.opcodes().strip_prefix(before.as_slice()),
            Some([opcode.as_u16()].as_slice())
        );
    }
}

#[tokio::test]
async fn passthrough_encode_keeps_every_field() {
    let (addr, script) = spawn_scripted_mock(Script::default()).await;
    let state = mock_state_for(addr);
    let (status, headers, problem) = send_with_headers(
        state.clone(),
        "POST",
        "/v1/memories",
        Some(r#"{"text":"remember this","session":7}"#),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{problem}");
    assert_eq!(headers["content-type"], "application/problem+json");
    assert_eq!(problem["code"], "validation.failed");
    assert_eq!(script.opcodes(), Vec::<u16>::new());

    let (status, mut body) = send(
        state,
        "POST",
        "/v1/memories",
        Some(r#"{"text":"remember this","wait":"derived","session":"9007199254740993"}"#),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let request: EncodeRequest = sent(&script, Opcode::EncodeReq);
    assert_eq!(request.session_id, WIDE_SESSION_ID);
    body.as_object_mut()
        .unwrap()
        .remove("receipt")
        .expect("receipt");
    assert_eq!(
        body,
        json!({
            "memory_id": "12345", "was_deduplicated": false, "salience": 0.42,
            "kind": "semantic", "ingested_at": "1700000000", "auto_edges_added": 2,
            "lsn": "1", "space_id": "11000000-0000-0000-0000-00000000002a", "session_id": "17",
            "edges_out_count": 2, "embedding_model_fp": "42424242424242424242424242424242",
            "pending_stages": ["embedding", "extractor"], "has_active_schema": true,
            "processing_lag": 5,
            "trace": {
                "stages": [],
                "artifacts": {
                    "entities": [], "statements": [], "relations": [], "indexes": [],
                    "dedup": {"was_deduplicated": false, "matched_memory_id": null}
                },
                "total_latency_us": 22
            }
        })
    );
}

/// A recall Brain answered without the semantic lane names that part in
/// `degraded`.
#[tokio::test]
async fn recall_read_without_the_semantic_lane_is_degraded() {
    let (status, body) = send(
        mock_state().await,
        "POST",
        "/v1/recall",
        Some(&format!(r#"{{"query":"{SEMANTIC_UNAVAILABLE_CUE}"}}"#)),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["degraded"], "semantic_unavailable");
}

#[tokio::test]
async fn passthrough_recall_keeps_every_field() {
    let (status, body) = send(
        mock_state().await,
        "POST",
        "/v1/recall",
        Some(r#"{"query":"dark mode","include_trace":true}"#),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["shape"], "passages");
    assert_eq!(body["shape_disposition"], "not_declared");
    assert_eq!(body["relevance"], "matched");
    assert_eq!(body["claims"], json!([]));
    assert!(body.get("claims_next_cursor").is_none(), "{body}");
    assert_eq!(body["evidence_complete"], true);
    assert_eq!(body["is_final"], true);
    assert_eq!(body["cumulative_count"], 2);
    assert_eq!(body["estimated_remaining"], 0);
    assert_eq!(body["settled_through_lsn"], "40");
    assert_eq!(body["accepted_write_lsn"], u64::MAX.to_string());
    assert!(body.get("degraded").is_none(), "{body}");
    assert_eq!(body["trace"]["embed"]["semantic_unavailable"], false);
    assert_eq!(body["trace"]["total_latency_ms"], 1.5);
    assert_eq!(
        body["trace"]["occurrence"],
        json!({
            "seeds": 2, "admissions": 1, "reached": 3, "visited": 9, "cap": "peers",
            "hop": {
                "reads": 4, "hubs_skipped": 1, "steps_rejected_by_witness": 2,
                "paths": [{
                    "seed": "170", "r1": null,
                    "entity": "11111111-1111-1111-1111-111111111111",
                    "r2": "22222222-2222-2222-2222-222222222222",
                    "target": "171", "path_score": 0.5, "depth": 2, "admitted": true
                }]
            }
        })
    );
    assert_eq!(
        body["trace"]["diagnostics"]["graph_seed_ids"],
        json!(["170"])
    );
    assert_eq!(
        body["trace"]["diagnostics"]["scores"][0]["rank_after_diversity"],
        1
    );
    assert_eq!(body["trace"]["resolution"]["outcome"], "not_declared");
    assert_eq!(body["trace"]["embed"]["query_hedge_fired"], false);
    assert_eq!(body["trace"]["embed"]["query_hedge_won"], false);
    assert_eq!(
        body["trace"]["retrievers"]
            .as_array()
            .expect("retrievers")
            .iter()
            .map(|retriever| (retriever["name"].clone(), retriever["lane"].clone()))
            .collect::<Vec<_>>(),
        [
            (json!("lexical"), json!("memory_lexical")),
            (json!("semantic"), json!("semantic")),
            (json!("statement"), json!("statement_lexical")),
            (json!("statement"), json!("hype")),
        ],
        "every traced retriever names its lane, so the answered-question lane is visible"
    );
    // The hit lives in a space that is not the request's own and that no
    // name Brain lists derives, so its space is unnamed rather than Brain's
    // storage id.
    // `claims` is asserted by the sets-and-evidence recall test.
    let mut first_hit = body["memories"][0].clone();
    assert!(
        first_hit
            .as_object_mut()
            .and_then(|hit| hit.remove("claims"))
            .is_some()
    );
    assert_eq!(
        first_hit,
        json!({
            "memory_id": "170", "text": "first hit", "creator": "Ada", "similarity_score": 0.0,
            "confidence": 0.8, "salience_now": 0.5, "kind": "semantic", "score": 4.25,
            "lifecycle": {"state": "current"}, "pipeline": {"state": "settled"},
            "counts": {"state": "unknown", "reason": "unavailable"}, "session_ordinal": null,
            "matched_question": {
                "ordinal": 2, "source": "hyde", "text": "How do I enable dark mode?",
                "answer_range": {"start": 0, "end": 9}
            },
            "space_id": null, "session_id": WIDE_SESSION_DECIMAL,
            "ingested_at": "1",
            "edges": null, "contributing_retrievers": ["statement"], "fused_score": 0.0635,
            "exchange": [{
                "memory_id": "170", "text": "first hit",
                "ingested_at": "1", "creator": "Ada", "matched": true
            }],
            "rerank_score": 4.25, "salience_initial": 0.5,
            "lsn": "1", "flags": 0, "consolidated_at_unix_nanos": null,
            "edges_out_count": 0, "edges_in_count": 0
        })
    );
    assert_eq!(body["memories"][1]["creator"], json!(null));
}

#[tokio::test]
async fn recall_carries_the_final_frames_sets_and_the_evidence_a_fault_omitted() {
    let (status, body) = send(
        mock_state().await,
        "POST",
        "/v1/recall",
        Some(r#"{"query":"dark mode","include_trace":true}"#),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        body["memories"][0]["claims"],
        json!([
            {
                "holder": {"id": "11111111-1111-1111-1111-111111111111", "name": "Ada", "kind": "person"},
                "subject_text": "Ada",
                "relation": {"class": "property", "label": "pet", "cardinality": "one"},
                "value": {
                    "type": "entity",
                    "entity": {"id": "22222222-2222-2222-2222-222222222222", "name": "Rex", "kind": null},
                    "classes": ["dog"]
                },
                "polarity": "positive", "modality": "actual", "kind": "state",
                "event_at_unix_nanos": 1_000_000_001_u64,
                "assertion_times": [{
                    "assertion_id": {"memory_id": "11141120", "generation": "1", "ordinal": 0},
                    "citation": {"start": 0, "end": 12},
                    "time": {
                        "state": "stated",
                        "axis": "occurred",
                        "start": {"known": {"instant": "1000000001"}},
                        "end": {"uncertain": {"instant": "1000000002"}},
                        "precision": "second",
                        "approximate": false,
                        "anchor": {"type": "assertion", "ordinal": 2, "relation": "after"}
                    },
                    "recorded_at_unix_nanos": 5
                }],
                "currency": "current",
                "sources": {"count": 1, "first": [{"memory_id": "170", "session_ordinal": 4}]}
            },
            {
                "holder": null,
                "subject_text": "Dark mode",
                "relation": {"class": "sense", "label": "reduces"},
                "value": {"type": "literal", "text": "glare"},
                "polarity": "negative", "modality": "possible", "kind": "event",
                "event_at_unix_nanos": null, "assertion_times": [], "currency": "superseded",
                "sources": {"count": 4, "first": [
                    {"memory_id": "170", "session_ordinal": null},
                    {"memory_id": "171", "session_ordinal": null},
                    {"memory_id": "172", "session_ordinal": 2}
                ]}
            }
        ])
    );
    assert_eq!(body["memories"][1]["claims"], json!([]));
    assert_eq!(
        body["sets"],
        json!([{
            "holder": {"id": "11111111-1111-1111-1111-111111111111", "name": "Ada", "kind": "person"},
            "spans": [{
                "readings": [{"label": "pet", "kind": "relation"}],
                "relaxed": false
            }],
            "members": [{
                "claim": {
                    "holder": {"id": "11111111-1111-1111-1111-111111111111", "name": "Ada", "kind": "person"},
                    "subject_text": "Ada",
                    "relation": {"class": "holding", "label": "pet"},
                    "value": {"type": "quantity", "value": "2.5", "high": "3", "unit": "kg"},
                    "polarity": "positive", "modality": "actual", "kind": "state",
                    "event_at_unix_nanos": null, "assertion_times": [], "currency": "ended",
                    "sources": {"count": 0, "first": []}
                },
                "role": "object",
                "occurrences": [{
                    "memory_id": "171", "session_ordinal": 3,
                    "at_unix_nanos": 1_700_000_000_000_000_000_u64
                }],
                "occurrence_total": 1,
                "evidence": {"type": "quote", "memory_id": "171", "text": "Ada adopted Rex"}
            }],
            "total": 2,
            "truncation": "budget"
        }])
    );
    assert_eq!(
        body["trace"]["diagnostics"]["omitted_evidence"],
        json!(["sets"])
    );
}

#[tokio::test]
async fn recall_trace_exposes_disk_ivf_work_from_brain() {
    let state = mock_state().await;
    for include_trace in [true, false] {
        let request = json!({"query": DISK_IVF_TRACE_CUE, "include_trace": include_trace});
        let (status, body) = send(
            state.clone(),
            "POST",
            "/v1/recall",
            Some(&request.to_string()),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        if include_trace {
            let read = &body["trace"]["space_reads"][0];
            assert_eq!(read["strategy"], "disk_ivf");
            assert_eq!(read["planned"]["path"], "ivf");
            assert_eq!(read["planned"].get("ef"), Some(&serde_json::Value::Null));
            assert_eq!(
                read["disk_ivf"],
                json!({
                    "planned_lists": 4,
                    "lists_read": 2,
                    "chunks_opened": 3,
                    "chunks_erased": 1,
                    "codes_scored": 9,
                    "rows_opened": 2,
                    "rows_reranked": 3,
                    "bytes_read": 9_007_199_254_740_993_u64,
                    "cache_hits": 1,
                    "cache_temperature": "mixed",
                    "io_wait_us": 40,
                    "hop_us": 10,
                    "complete": false,
                }),
            );
        } else {
            assert!(body.get("trace").is_none(), "{body}");
        }
    }
}

#[tokio::test]
async fn recall_carries_the_graph_paths_its_chain_walked_and_the_walk_trace() {
    let (status, body) = send(
        mock_state().await,
        "POST",
        "/v1/recall",
        Some(r#"{"query":"dark mode","include_trace":true}"#),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let ada =
        json!({"id": "11111111-1111-1111-1111-111111111111", "name": "Ada", "kind": "person"});
    let vet =
        json!({"id": "22222222-2222-2222-2222-222222222222", "name": "Dr. Lee", "kind": "person"});
    let sees = json!({
        "evidence": {"type": "claim", "statement_id": "33333333-3333-3333-3333-333333333333"},
        "relation": {"class": "sense", "label": "sees"},
        "direction": "forward",
        "from": ada,
        "to": {"type": "entity", "entity": vet, "classes": ["vet"]},
        "memories": [{"memory_id": "170", "quote": "Ada sees Dr. Lee"}]
    });
    assert_eq!(
        body["paths"],
        json!([
            {
                "anchor": {"entity": ada, "operand": 0, "ambiguous": false},
                "edges": [sees, {
                    "evidence": {
                        "type": "assertion_relation",
                        "relation_id": "44444444-4444-4444-4444-444444444444",
                        "from_role": {"slot": "subject"},
                        "to_role": {"slot": "qualifier", "name": "workplace"},
                        "time": {"state": "unknown", "axis": "valid"}
                    },
                    "relation": {"class": "declared", "label": "works_at"},
                    "direction": "backward",
                    "from": vet,
                    "to": {"type": "literal", "text": "Northside Clinic"},
                    "memories": [{"memory_id": "171", "quote": null}]
                }],
                "answer": {"type": "literal", "text": "Northside Clinic"},
                "completion": {"state": "complete"},
                "score": 0.5,
                "truncated_steps": 1
            },
            {
                "anchor": {"entity": ada, "operand": 0, "ambiguous": true},
                "edges": [sees],
                "answer": null,
                "completion": {"state": "partial", "reached": 1, "of": 2, "stop": "no_edge"},
                "score": 0.25,
                "truncated_steps": 0
            }
        ])
    );
    assert_eq!(
        body["trace"]["walk"],
        json!({
            "depths": [
                {"rows_allowed": 64, "rows_read": 3, "states_expanded": 1, "pruned": 0, "truncated": 1},
                {"rows_allowed": 32, "rows_read": 0, "states_expanded": 1, "pruned": 0, "truncated": 0}
            ],
            "refused": {
                "superseded": 1, "denied": 0, "modality": 2, "unbound": 0,
                "not_admitted": 0, "out_of_window": 1
            },
            "cycles_skipped": 0,
            "witness_rejects": 1,
            "stop": {"reason": "no_edge", "depth": 2},
            "reads": 3,
            "elapsed_us": 420,
            "slowest_read_us": 180,
            "paths": [{"complete": true, "reserved": 1}, {"complete": false, "reserved": 0}]
        })
    );
}

#[tokio::test]
async fn a_recall_without_a_trace_carries_no_walk_and_withholds_path_quotes_with_the_text() {
    let (status, body) = send(
        mock_state().await,
        "POST",
        "/v1/recall",
        Some(r#"{"query":"dark mode","include_text":false}"#),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.get("trace").is_none());
    let edge = &body["paths"][0]["edges"][0];
    assert_eq!(
        edge["memories"],
        json!([{"memory_id": "170", "quote": null}])
    );
    assert_eq!(edge["from"]["name"], "Ada");
    assert_eq!(body["paths"][0]["answer"]["text"], "Northside Clinic");
}

#[tokio::test]
async fn recall_text_opt_out_keeps_exchange_identity() {
    let (status, body) = send(
        mock_state().await,
        "POST",
        "/v1/recall",
        Some(r#"{"query":"dark mode","include_text":false}"#),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.get("trace").is_none());
    assert_eq!(
        body["memories"][0]["exchange"],
        json!([{
            "memory_id": "170", "text": null,
            "ingested_at": "1", "creator": "Ada", "matched": true
        }])
    );
    // A set member's quote cites the memory's text, so it is withheld with
    // the text; the claim and the quoted memory's identity stay.
    let member = &body["sets"][0]["members"][0];
    assert_eq!(
        member["evidence"],
        json!({"type": "quote", "memory_id": "171", "text": null})
    );
    assert_eq!(member["occurrences"][0]["memory_id"], "171");
    assert_eq!(member["claim"]["subject_text"], "Ada");
}

fn sample_recall_trace() -> brain_db_sdk::wire::types::RecallTrace {
    serde_json::from_value(json!({
        "occurrence": {
            "seeds": 2, "admissions": 1, "reached": 3, "visited": 9, "cap": "peers",
            "hop": {
                "reads": 4, "hubs_skipped": 1, "steps_rejected_by_witness": 2,
                "paths": [{
                    "seed": 170, "r1": null, "entity": vec![17_u8; 16], "r2": vec![34_u8; 16],
                    "target": 171, "path_score": 0.5, "depth": 2, "admitted": true
                }]
            }
        },
        "diagnostics": {"lexical_terms":["kettl"],"scorer_promotions":[{"scorer":"claim:lexical","memory_ids":[170]}],"scores":[{"memory_id":170,"before_weight":0.5,"after_weight":0.25,"rank_before_diversity":0,"rank_after_diversity":1}],"graph_seed_ids":[170],"graph_peer_ids":[170],"graph_truncations":1,"omitted_evidence":["sets"]},
        "retrievers": [
            {"name": 1, "lane": "memory_lexical", "status": 0, "status_detail": "", "latency_ms": 0.5, "candidate_count": 1, "candidates": []},
            {"name": 0, "lane": "semantic", "status": 0, "status_detail": "", "latency_ms": 0.25, "candidate_count": 1, "candidates": []},
            {"name": 3, "lane": "statement_lexical", "status": 0, "status_detail": "limit=834", "latency_ms": 0.0, "candidate_count": 1, "candidates": []},
            {"name": 3, "lane": "hype", "status": 0, "status_detail": "limit=83", "latency_ms": 0.0, "candidate_count": 1, "candidates": []}
        ],
        "space_reads": [],
        "filter_chain": {
            "before": 2, "after_salience": 2, "after_type": 2, "after_temporal": 2,
            "after_confidence": 2, "after_tombstone": 2, "after_supersession": 2,
            "after_as_of": 2, "after_summary": 2, "after_limit": 2,
            "dropped_by_salience": [], "dropped_by_type": [], "dropped_by_temporal": [],
            "dropped_by_confidence": [], "dropped_by_tombstone": [],
            "dropped_by_supersession": [], "dropped_by_as_of": [],
            "dropped_by_summary": [], "dropped_by_limit": []
        },
        "rerank": null, "total_latency_ms": 1.5, "fusion": null,
        "assembly": {
            "graph_only": [], "statement_sourced": [],
            "projector_dropped": [], "order_into_resolution": []
        },
        "resolution": {
            "outcome": brain_db_sdk::wire::types::RecallTraceResolutionOutcome::NotDeclared,
            "gaps": []
        },
        "embed": {"cue_latency_ms": 1.25, "query_latency_ms": 0.0, "query_reused_cue": true},
        "walk": {
            "depths": [
                {"rows_allowed": 64, "rows_read": 3, "states_expanded": 1, "pruned": 0, "truncated": 1},
                {"rows_allowed": 32, "rows_read": 0, "states_expanded": 1, "pruned": 0, "truncated": 0}
            ],
            "refused": {
                "superseded": 1, "denied": 0, "modality": 2, "unbound": 0,
                "not_admitted": 0, "out_of_window": 1
            },
            "cycles_skipped": 0,
            "witness_rejects": 1,
            "stop": {"reason": "no_edge", "depth": 2},
            "reads": 3,
            "elapsed_us": 420,
            "slowest_read_us": 180,
            "paths": [{"complete": true, "reserved": 1}, {"complete": false, "reserved": 0}]
        }
    }))
    .expect("recall trace fixture")
}

fn sample_encode_trace() -> brain_db_sdk::wire::types::EncodeTrace {
    use brain_db_sdk::wire::types::{EncodeTrace, EncodeTraceArtifacts, EncodeTraceDedup};
    EncodeTrace {
        stages: Vec::new(),
        artifacts: EncodeTraceArtifacts {
            entities: Vec::new(),
            statements: Vec::new(),
            relations: Vec::new(),
            indexes: Vec::new(),
            dedup: EncodeTraceDedup {
                was_deduplicated: false,
                matched_memory_id: None,
            },
        },
        total_latency_us: 22,
    }
}

const SPACE_STATUS_COUNTS: [(&str, u64); 18] = [
    ("embedding_pending", 9),
    ("extraction_pending", 1),
    ("entity_resolution_pending", 2),
    ("statement_indexing_pending", 3),
    ("lexical_publication_pending", 4),
    ("statement_vectors_queued", 5),
    ("statement_vectors_in_flight", 6),
    ("links_pending", 11),
    ("auto_edges_pending", 7),
    ("temporal_edges_pending", 8),
    ("consolidation_pending", 12),
    ("failed_writes", 0),
    ("open_references", 13),
    ("ambiguous_references", 14),
    ("unkeyed_references", 16),
    ("refused_facts", 15),
    ("processing_lag", 10),
    ("processing_lag_budget", 1_000_000),
];

fn settlement_snapshot() -> brain_db_sdk::wire::types::SpaceStatusResponse {
    brain_db_sdk::wire::types::SpaceStatusResponse {
        accepted_write_lsn: u64::MAX,
        settled_through_lsn: JOURNAL_START,
        settled: false,
        quiescent: false,
        embedding_pending: 9,
        extraction_pending: 1,
        entity_resolution_pending: 2,
        statement_indexing_pending: 3,
        lexical_publication_pending: 4,
        statement_vectors_queued: 5,
        statement_vectors_in_flight: 6,
        links_pending: 11,
        auto_edges_pending: 7,
        temporal_edges_pending: 8,
        consolidation_pending: 12,
        failed_writes: 0,
        open_references: 13,
        ambiguous_references: 14,
        unkeyed_references: 16,
        refused_facts: 15,
        first_failure: None,
        latest_failure: None,
        schema_rederivation: SchemaRederivationStatus {
            schema_generation_id: SCHEMA_GENERATION,
            state: SchemaRederivationState::Running,
            scan_complete: false,
            examined: u64::MAX,
            replaced: DERIVATION_GENERATION,
            skipped: u64::MAX - DERIVATION_GENERATION - 3,
            pending: 2,
            failed: 1,
        },
        processing_lag: 10,
        processing_lag_budget: 1_000_000,
    }
}

#[tokio::test]
async fn space_status_keeps_null_failures() {
    let (addr, script) = spawn_scripted_mock(Script::default()).await;
    let state = EdgeState::with_resolver(config(addr), Arc::new(SluggedResolver));
    let (status, _) = send(state.clone(), "GET", "/v1/spaces/other/status", None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert!(
        script.opcodes().is_empty(),
        "foreign selector reached Brain"
    );

    let response = brain_edge::app::router(state.clone())
        .oneshot(
            Request::builder()
                .uri("/v1/spaces/notes/status")
                .body(Body::empty())
                .expect("status request"),
        )
        .await
        .expect("router response");
    let (parts, body) = response.into_parts();
    let headers = parts.headers;
    let bytes = axum::body::to_bytes(body, 1 << 20)
        .await
        .expect("status body");
    let json: serde_json::Value = serde_json::from_slice(&bytes).expect("status JSON");
    assert_eq!(parts.status, StatusCode::OK, "{json}");
    assert_eq!(json["settled"], false);
    assert_eq!(json["quiescent"], false);
    assert_eq!(json["accepted_write_lsn"], u64::MAX.to_string());
    assert_eq!(json["settled_through_lsn"], JOURNAL_START.to_string());
    for (field, expected) in SPACE_STATUS_COUNTS {
        assert_eq!(json[field].as_u64(), Some(expected), "{field}");
    }
    for field in ["first_failure", "latest_failure"] {
        assert_eq!(json.get(field), Some(&serde_json::Value::Null), "{field}");
    }
    assert_eq!(
        json["schema_rederivation"],
        serde_json::json!({
            "schema_generation_id": "ab".repeat(32), "state": "running", "scan_complete": false,
            "examined": "18446744073709551615", "replaced": "9007199254740993",
            "skipped": (u64::MAX - DERIVATION_GENERATION - 3).to_string(),
            "pending": "2", "failed": "1"
        })
    );
    assert_eq!(json["receipt"]["op"], "space_status");
    assert_eq!(
        json["receipt"]["server_request_id"],
        headers["brain-server-request-id"]
            .to_str()
            .expect("request ID")
    );

    let head = brain_edge::app::router(state)
        .oneshot(
            Request::head("/v1/spaces/notes/status")
                .body(Body::empty())
                .expect("HEAD status request"),
        )
        .await
        .expect("HEAD router response");
    assert_eq!(head.status(), StatusCode::OK);
    let head_id = ServerRequestId(u128::from(script.frames()[1].stream_id));
    assert_eq!(
        head.headers()["brain-server-request-id"]
            .to_str()
            .expect("HEAD request ID"),
        head_id.to_string()
    );
    let bytes = axum::body::to_bytes(head.into_body(), 1 << 20)
        .await
        .expect("HEAD status body");
    assert!(bytes.is_empty(), "HEAD must omit the status representation");

    assert_eq!(script.opcodes(), [Opcode::SpaceStatusReq.as_u16(); 2]);
    for frame in script.frames() {
        let request: brain_db_sdk::wire::types::SpaceStatusRequest =
            from_cbor_bytes(request_body(&frame)).expect("status request");
        let actor = request.act_as.expect("delegated actor");
        assert_eq!(actor.namespace, "acme");
        assert_eq!(actor.space, NAMED_KEY_SPACE);
        assert_eq!(actor.subject, "");
        assert_eq!(actor.grant, 0);
    }
}

#[tokio::test]
async fn space_status_reports_quiescence_when_no_stage_has_work() {
    let (addr, _) = spawn_scripted_mock(Script {
        space_status: Some(SpaceStatusResponse {
            settled_through_lsn: u64::MAX,
            settled: true,
            quiescent: true,
            embedding_pending: 0,
            extraction_pending: 0,
            entity_resolution_pending: 0,
            statement_indexing_pending: 0,
            lexical_publication_pending: 0,
            statement_vectors_queued: 0,
            statement_vectors_in_flight: 0,
            links_pending: 0,
            auto_edges_pending: 0,
            temporal_edges_pending: 0,
            consolidation_pending: 0,
            processing_lag: 0,
            ..settlement_snapshot()
        }),
        ..Script::default()
    })
    .await;
    let state = EdgeState::with_resolver(config(addr), Arc::new(SluggedResolver));
    let (status, body) = send(state, "GET", "/v1/spaces/notes/status", None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["settled"], true);
    assert_eq!(body["quiescent"], true);
    assert_eq!(body["links_pending"].as_u64(), Some(0));
    assert_eq!(body["consolidation_pending"].as_u64(), Some(0));
}

/// Open and ambiguous references and refused facts are reported beside the
/// verdicts, never folded into them: a quiescent space may still hold all
/// three, and none of them counts as a failed write.
#[tokio::test]
async fn space_status_reports_open_references_and_refused_facts_beside_quiescence() {
    let (addr, _) = spawn_scripted_mock(Script {
        space_status: Some(SpaceStatusResponse {
            settled_through_lsn: u64::MAX,
            settled: true,
            quiescent: true,
            embedding_pending: 0,
            extraction_pending: 0,
            entity_resolution_pending: 0,
            statement_indexing_pending: 0,
            lexical_publication_pending: 0,
            statement_vectors_queued: 0,
            statement_vectors_in_flight: 0,
            links_pending: 0,
            auto_edges_pending: 0,
            temporal_edges_pending: 0,
            consolidation_pending: 0,
            failed_writes: 0,
            open_references: 4,
            ambiguous_references: 2,
            unkeyed_references: 1 << 33,
            refused_facts: u64::from(u32::MAX) + 1,
            processing_lag: 0,
            ..settlement_snapshot()
        }),
        ..Script::default()
    })
    .await;
    let state = EdgeState::with_resolver(config(addr), Arc::new(SluggedResolver));
    let (status, body) = send(state, "GET", "/v1/spaces/notes/status", None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["settled"], true);
    assert_eq!(body["quiescent"], true);
    assert_eq!(body["failed_writes"].as_u64(), Some(0));
    assert_eq!(body["open_references"].as_u64(), Some(4));
    assert_eq!(body["ambiguous_references"].as_u64(), Some(2));
    assert_eq!(body["unkeyed_references"].as_u64(), Some(1 << 33));
    assert_eq!(
        body["refused_facts"].as_u64(),
        Some(u64::from(u32::MAX) + 1),
        "pipeline counters are JSON numbers"
    );
}

#[tokio::test]
async fn space_status_reports_unknown_failure_time_and_memory_as_null() {
    let failure = SpaceStatusFailure {
        write_lsn: JOURNAL_START,
        member: 1,
        stage: LifecycleStage::Extraction,
        cause: LifecycleFailureCause::InvalidData,
        at_unix_nanos: None,
        memory_id: None,
    };
    let (addr, _) = spawn_scripted_mock(Script {
        space_status: Some(SpaceStatusResponse {
            failed_writes: 1,
            first_failure: Some(failure.clone()),
            latest_failure: Some(failure),
            ..settlement_snapshot()
        }),
        ..Script::default()
    })
    .await;
    let state = EdgeState::with_resolver(config(addr), Arc::new(SluggedResolver));
    let (status, body) = send(state, "GET", "/v1/spaces/notes/status", None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    for field in ["first_failure", "latest_failure"] {
        for detail in ["at_unix_nanos", "memory_id"] {
            assert_eq!(
                body[field].get(detail),
                Some(&serde_json::Value::Null),
                "{field}.{detail}"
            );
        }
    }
}

#[tokio::test]
async fn space_status_names_failure_enums() {
    use LifecycleFailureCause::{
        InvalidData, PermanentProviderFailure, PublicationFailed, RetryExhausted,
    };
    use LifecycleStage::{
        AutoEdges, Extraction, LexicalPublication, StatementIndexing, StatementVectors,
    };

    let (addr, _) = spawn_scripted_mock(Script {
        space_status: Some(SpaceStatusResponse {
            failed_writes: 2,
            first_failure: Some(SpaceStatusFailure {
                write_lsn: JOURNAL_START,
                member: 1,
                stage: LifecycleStage::EntityResolution,
                cause: LifecycleFailureCause::PermanentProviderFailure,
                at_unix_nanos: Some(1_700_000_000_000_000_001),
                memory_id: Some(42),
            }),
            latest_failure: Some(SpaceStatusFailure {
                write_lsn: u64::MAX,
                member: 2,
                stage: LifecycleStage::TemporalEdges,
                cause: LifecycleFailureCause::RetryExhausted,
                at_unix_nanos: Some(1_700_000_000_000_000_002),
                memory_id: Some(u128::MAX),
            }),
            ..settlement_snapshot()
        }),
        ..Script::default()
    })
    .await;
    let state = EdgeState::with_resolver(config(addr), Arc::new(SluggedResolver));
    let (status, body) = send(state, "GET", "/v1/spaces/notes/status", None).await;

    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["failed_writes"].as_u64(), Some(2), "failed_writes");
    assert_eq!(
        body["first_failure"],
        json!({
            "write_lsn": JOURNAL_START.to_string(),
            "member": 1,
            "stage": "entity_resolution",
            "cause": "permanent_provider_failure",
            "at_unix_nanos": 1_700_000_000_000_000_001_u64,
            "memory_id": "42",
        })
    );
    assert_eq!(
        body["latest_failure"],
        json!({
            "write_lsn": u64::MAX.to_string(),
            "member": 2,
            "stage": "temporal_edges",
            "cause": "retry_exhausted",
            "at_unix_nanos": 1_700_000_000_000_000_002_u64,
            "memory_id": u128::MAX.to_string(),
        })
    );

    for (stage, cause, stage_name, cause_name) in [
        (
            Extraction,
            PermanentProviderFailure,
            "extraction",
            "permanent_provider_failure",
        ),
        (
            StatementIndexing,
            PublicationFailed,
            "statement_indexing",
            "publication_failed",
        ),
        (
            LexicalPublication,
            InvalidData,
            "lexical_publication",
            "invalid_data",
        ),
        (
            StatementVectors,
            RetryExhausted,
            "statement_vectors",
            "retry_exhausted",
        ),
        (AutoEdges, InvalidData, "auto_edges", "invalid_data"),
    ] {
        assert_failure_named(stage, cause, stage_name, cause_name).await;
    }
}

/// A space status whose first and latest failure carry `stage` and `cause`
/// names them `stage_name` and `cause_name`.
async fn assert_failure_named(
    stage: LifecycleStage,
    cause: LifecycleFailureCause,
    stage_name: &str,
    cause_name: &str,
) {
    let failure = || SpaceStatusFailure {
        write_lsn: JOURNAL_START,
        member: 1,
        stage,
        cause,
        at_unix_nanos: None,
        memory_id: None,
    };
    let (addr, _) = spawn_scripted_mock(Script {
        space_status: Some(SpaceStatusResponse {
            failed_writes: 1,
            first_failure: Some(failure()),
            latest_failure: Some(failure()),
            ..settlement_snapshot()
        }),
        ..Script::default()
    })
    .await;
    let edge = EdgeState::with_resolver(config(addr), Arc::new(SluggedResolver));
    let (status, body) = send(edge, "GET", "/v1/spaces/notes/status", None).await;

    assert_eq!(status, StatusCode::OK, "{stage_name}/{cause_name}: {body}");
    for field in ["first_failure", "latest_failure"] {
        assert_eq!(body[field]["stage"], stage_name, "{field}");
        assert_eq!(body[field]["cause"], cause_name, "{field} for {stage_name}");
    }
}

fn recall_denied() -> ErrorResponse {
    ErrorResponse {
        code: ErrorCodeWire::PermissionDenied,
        category: ErrorCategoryWire::Authorization,
        message: "RECALL is required for this space".into(),
        details: None,
        retry_after_ms: None,
    }
}

#[tokio::test]
async fn settlement_status_http_maps_missing_space_and_recall_refusal() {
    let path = "/v1/spaces/notes/status";
    for (refusal, expected, problem_code, engine_code) in [
        (
            invalid_argument(SPACE_NOT_FOUND),
            StatusCode::BAD_REQUEST,
            "request.invalid",
            "invalid_argument",
        ),
        (
            recall_denied(),
            StatusCode::FORBIDDEN,
            "auth.forbidden",
            "permission_denied",
        ),
    ] {
        let (addr, script) = spawn_scripted_mock(Script::refusing(&refusal)).await;
        let state = EdgeState::with_resolver(config(addr), Arc::new(SluggedResolver));
        let (status, json) = send(state, "GET", path, None).await;
        assert_eq!(status, expected, "{json}");
        assert_eq!(json["code"], problem_code);
        assert_eq!(json["engine_code"], engine_code);
        assert_eq!(json["detail"], refusal.message);
        assert_eq!(script.opcodes(), [Opcode::SpaceStatusReq.as_u16()]);
    }
}

async fn assert_subscribe_problem(
    uri: &str,
    header: Option<&str>,
    refusal: &ErrorResponse,
    expected_opcodes: &[u16],
    expected_status: StatusCode,
    expected_code: &str,
) {
    use http_body_util::BodyExt as _;

    let (addr, script) = spawn_scripted_mock(Script::refusing(refusal)).await;
    let state = EdgeState::with_resolver(config(addr), Arc::new(SluggedResolver));
    let mut request = Request::builder().uri(uri);
    if let Some(value) = header {
        request = request.header("last-event-id", value);
    }
    let response = brain_edge::app::router(state)
        .oneshot(request.body(Body::empty()).expect("subscribe request"))
        .await
        .expect("router response");
    assert_eq!(response.status(), expected_status);
    assert_eq!(
        response.headers()["content-type"],
        "application/problem+json"
    );
    let request_id = response.headers()["x-request-id"]
        .to_str()
        .expect("request ID")
        .to_owned();
    assert_ne!(request_id, "");
    let bytes = response
        .into_body()
        .collect()
        .await
        .expect("problem body")
        .to_bytes();
    let body: serde_json::Value = serde_json::from_slice(&bytes).expect("problem JSON");
    assert_eq!(body["code"], expected_code);
    assert_eq!(body["status"], expected_status.as_u16());
    assert_eq!(body["trace_id"], request_id);
    assert!(body.get("errors").is_none(), "{body}");
    if !expected_opcodes.is_empty() {
        assert_eq!(
            body["engine_code"],
            if expected_status == StatusCode::FORBIDDEN {
                "permission_denied"
            } else {
                "invalid_argument"
            }
        );
    }
    assert_eq!(script.opcodes(), expected_opcodes);
}

const JOURNAL_GENERATION: [u8; 16] = [0x11; 16];
const CURSOR_GENERATION: &str = "11111111-1111-1111-1111-111111111111";
const JOURNAL_START: u64 = 9_007_199_254_740_993;
const JOURNAL_MEMORY: u128 = u128::MAX;
const JOURNAL_REPLACEMENT: u128 = JOURNAL_MEMORY - 1;

fn journal_cursor(position: u64) -> brain_db_sdk::wire::types::SubscriptionCursor {
    brain_db_sdk::wire::types::SubscriptionCursor {
        generation: JOURNAL_GENERATION,
        position,
    }
}

fn settlement_journal_frames() -> [(
    brain_db_sdk::wire::types::EventType,
    brain_db_sdk::wire::types::SubscriptionJournalEvent,
    u8,
); 9] {
    use brain_db_sdk::wire::types::{
        EventType, LaggedEvent, LifecycleEvent, LifecycleFailureCause, LifecycleObligation,
        LifecycleStage, LifecycleState, LiveLaggedEvent, RestoredEvent, SubscriptionJournalEvent,
        SupersededEvent,
    };

    let lifecycle = |position, state| {
        SubscriptionJournalEvent::Lifecycle(LifecycleEvent {
            cursor: journal_cursor(position),
            write_lsn: u64::MAX,
            memory_id: Some(JOURNAL_MEMORY),
            member: 2,
            attempt: JOURNAL_START,
            state,
        })
    };
    let obligation = LifecycleObligation {
        stage: LifecycleStage::Extraction,
        item: JOURNAL_GENERATION,
        token: JOURNAL_START,
    };
    [
        (
            EventType::Lifecycle,
            lifecycle(JOURNAL_START + 1, LifecycleState::Accepted),
            0,
        ),
        (
            EventType::Superseded,
            SubscriptionJournalEvent::Superseded(SupersededEvent {
                cursor: journal_cursor(JOURNAL_START + 2),
                memory_id: JOURNAL_MEMORY,
                superseded_by: JOURNAL_REPLACEMENT,
            }),
            0,
        ),
        (
            EventType::Restored,
            SubscriptionJournalEvent::Restored(RestoredEvent {
                cursor: journal_cursor(JOURNAL_START + 3),
                memory_id: JOURNAL_MEMORY,
            }),
            0,
        ),
        (
            EventType::Lifecycle,
            lifecycle(JOURNAL_START + 4, LifecycleState::Skipped { obligation }),
            0,
        ),
        (
            EventType::Lifecycle,
            lifecycle(
                JOURNAL_START + 5,
                LifecycleState::Completed {
                    obligation,
                    count: 3,
                    extracted: None,
                },
            ),
            0,
        ),
        (
            EventType::Lifecycle,
            lifecycle(
                JOURNAL_START + 6,
                LifecycleState::Failed {
                    stage: LifecycleStage::Extraction,
                    cause: LifecycleFailureCause::InvalidData,
                },
            ),
            0,
        ),
        (
            EventType::Lagged,
            SubscriptionJournalEvent::Lagged(LaggedEvent {
                cursor: journal_cursor(JOURNAL_START + 8),
                first_missed: JOURNAL_START + 7,
                last_missed: JOURNAL_START + 8,
            }),
            0,
        ),
        (
            EventType::Lagged,
            SubscriptionJournalEvent::LiveLagged(LiveLaggedEvent {
                cursor: journal_cursor(JOURNAL_START + 8),
                missed: 7,
            }),
            0,
        ),
        (
            EventType::Lifecycle,
            lifecycle(JOURNAL_START + 9, LifecycleState::Settled),
            FLAG_EOS,
        ),
    ]
}

/// An edge event whose kind tag is outside the engine contract, then a
/// settled journal frame that ends the stream.
async fn send_unrecognised_edge_feed(sock: &mut TcpStream, stream_id: u32) {
    use brain_db_sdk::wire::types::{EventType, SubscriptionEvent};

    let push = Opcode::SubscribeEvent.as_u16();
    let edge = SubscriptionEvent {
        event_type: EventType::EdgeAdded,
        memory_id: None,
        session_id: 0,
        text: String::new(),
        kind: MemoryKindWire::Episodic,
        salience: 0.0,
        timestamp_unix_nanos: 0,
        lsn: 1,
        graph_payload: None,
        edge_payload: Some(brain_db_sdk::wire::types::EdgeEventPayload {
            from_kind: 0,
            from_id: [0; 16],
            to_kind: 1,
            to_id: [5; 16],
            edge_kind_tag: 9,
            edge_kind_byte: 0,
            relation_type_id: None,
            weight: 1.0,
            relation_id: None,
            superseded_relation_id: None,
            origin: 0,
        }),
        journal: None,
    };
    let [.., (event_type, settled, _)] = settlement_journal_frames();
    let after = SubscriptionEvent {
        journal: Some(Box::new(settled)),
        event_type,
        memory_id: None,
        edge_payload: None,
        ..edge.clone()
    };
    for (event, flags) in [(edge, 0), (after, FLAG_EOS)] {
        write_frame(
            sock,
            &Frame::new(push, flags, stream_id, to_cbor_bytes(&event)),
        )
        .await
        .expect("subscription event");
    }
}

async fn reply_to_settlement_feed(sock: &mut TcpStream, request: &Frame, feed: SettlementFeed) {
    use brain_db_sdk::wire::types::{
        EventType, SubscriptionEvent, UnsubscribeRequest, UnsubscribeResponse,
    };

    if request.opcode == Opcode::UnsubscribeReq.as_u16() {
        let unsubscribe: UnsubscribeRequest =
            from_cbor_bytes(request_body(request)).expect("unsubscribe request");
        let body = UnsubscribeResponse {
            target_stream_id: unsubscribe.target_stream_id,
            final_cursor: Some(journal_cursor(JOURNAL_START + 5)),
        };
        let payload = answered_payload(
            request.opcode,
            request.stream_id,
            ReceiptOutcome::Ok,
            &to_cbor_bytes(&body),
        );
        let response = Frame::new(
            Opcode::UnsubscribeResp.as_u16(),
            FLAG_EOS,
            request.stream_id,
            payload,
        );
        write_frame(sock, &response)
            .await
            .expect("unsubscribe reply");
        return;
    }

    let push = Opcode::SubscribeEvent.as_u16();
    let opening = answered_payload(request.opcode, request.stream_id, ReceiptOutcome::Ok, &[]);
    write_frame(sock, &Frame::new(push, 0, request.stream_id, opening))
        .await
        .expect("subscription opening");
    if matches!(feed, SettlementFeed::Idle) {
        return;
    }
    if matches!(feed, SettlementFeed::UnrecognisedEdge) {
        send_unrecognised_edge_feed(sock, request.stream_id).await;
        return;
    }

    let business = (EventType::Encoded, None, 0);
    let journal = settlement_journal_frames()
        .into_iter()
        .map(|(event_type, journal, flags)| (event_type, Some(Box::new(journal)), flags));
    for (event_type, journal, flags) in std::iter::once(business).chain(journal) {
        let event = SubscriptionEvent {
            event_type,
            memory_id: journal.is_none().then_some(JOURNAL_MEMORY),
            session_id: 0,
            text: String::new(),
            kind: MemoryKindWire::Episodic,
            salience: 0.0,
            timestamp_unix_nanos: 0,
            lsn: u64::MAX,
            graph_payload: None,
            edge_payload: None,
            journal,
        };
        write_frame(
            sock,
            &Frame::new(push, flags, request.stream_id, to_cbor_bytes(&event)),
        )
        .await
        .expect("subscription event");
    }
}

async fn next_settlement_sse(
    body: &mut Body,
) -> Option<(String, Option<String>, serde_json::Value)> {
    use http_body_util::BodyExt as _;

    while let Some(frame) = body.frame().await {
        let data = frame
            .expect("SSE body frame")
            .into_data()
            .expect("SSE data");
        let text = std::str::from_utf8(&data).expect("UTF-8 SSE data");
        if text.starts_with(':') {
            continue;
        }
        let field = |prefix| text.lines().find_map(|line| line.strip_prefix(prefix));
        return Some((
            field("event: ").unwrap_or("message").into(),
            field("id: ").map(str::to_owned),
            serde_json::from_str(field("data: ").expect("SSE payload")).expect("SSE JSON"),
        ));
    }
    None
}

async fn open_settlement_feed(feed: SettlementFeed) -> (Body, Script) {
    let (addr, script) = spawn_scripted_mock(Script {
        subscription: Some(feed),
        ..Script::default()
    })
    .await;
    let state = EdgeState::with_resolver(config(addr), Arc::new(SluggedResolver));
    let request = Request::builder()
        .uri(format!(
            "/v1/subscribe?from_cursor={CURSOR_GENERATION}:1&max_inflight=1"
        ))
        .header(
            "last-event-id",
            format!("{CURSOR_GENERATION}:{JOURNAL_START}"),
        )
        .body(Body::empty())
        .expect("subscription request");
    let response = brain_edge::app::router(state)
        .oneshot(request)
        .await
        .expect("router response");
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["content-type"], "text/event-stream");

    let frames = script.frames();
    let subscribe: brain_db_sdk::wire::types::SubscribeRequest =
        from_cbor_bytes(request_body(&frames[0])).expect("native subscribe request");
    assert_eq!(subscribe.from_cursor, Some(journal_cursor(JOURNAL_START)));
    assert_eq!(subscribe.max_inflight, 1);
    assert!(!subscribe.include_history);
    assert_eq!(
        subscribe.filter.spaces,
        Some(vec![brain_db_sdk::derive_space_id("acme", NAMED_KEY_SPACE)])
    );
    let actor = subscribe.act_as.expect("delegated actor");
    assert_eq!(actor.namespace, "acme");
    assert_eq!(actor.space, NAMED_KEY_SPACE);
    (response.into_body(), script)
}

fn assert_managed_unsubscribe(script: &Script) {
    use brain_db_sdk::wire::types::UnsubscribeRequest;

    assert_eq!(
        script.opcodes(),
        [
            Opcode::SubscribeReq.as_u16(),
            Opcode::UnsubscribeReq.as_u16()
        ]
    );
    let frames = script.frames();
    let unsubscribe: UnsubscribeRequest =
        from_cbor_bytes(request_body(&frames[1])).expect("native unsubscribe request");
    assert_eq!(unsubscribe.target_stream_id, frames[0].stream_id);
    assert_ne!(frames[1].stream_id, frames[0].stream_id);
}

/// The SSE frames `settlement_journal_frames` projects to: journal position,
/// event name and data.
fn settlement_sse_frames() -> Vec<(u64, &'static str, serde_json::Value)> {
    let lifecycle = |position: u64, state: serde_json::Value| {
        json!({
            "memory_id": JOURNAL_MEMORY.to_string(),
            "position": position.to_string(),
            "write_lsn": u64::MAX.to_string(),
            "member": 2,
            "attempt": JOURNAL_START.to_string(),
            "state": state
        })
    };
    let obligation = json!({
        "stage": "extraction",
        "item": CURSOR_GENERATION,
        "token": JOURNAL_START.to_string()
    });
    vec![
        (
            JOURNAL_START + 1,
            "lifecycle",
            lifecycle(JOURNAL_START + 1, json!({"state": "accepted"})),
        ),
        (
            JOURNAL_START + 2,
            "superseded",
            json!({
                "memory_id": JOURNAL_MEMORY.to_string(),
                "superseded_by": JOURNAL_REPLACEMENT.to_string()
            }),
        ),
        (
            JOURNAL_START + 3,
            "restored",
            json!({"memory_id": JOURNAL_MEMORY.to_string()}),
        ),
        (
            JOURNAL_START + 4,
            "lifecycle",
            lifecycle(
                JOURNAL_START + 4,
                json!({"state": "skipped", "obligation": obligation}),
            ),
        ),
        (
            JOURNAL_START + 5,
            "lifecycle",
            lifecycle(
                JOURNAL_START + 5,
                json!({"state": "completed", "obligation": obligation, "count": 3}),
            ),
        ),
        (
            JOURNAL_START + 6,
            "lifecycle",
            lifecycle(
                JOURNAL_START + 6,
                json!({
                    "state": "failed", "stage": "extraction", "cause": "invalid_data"
                }),
            ),
        ),
        (
            JOURNAL_START + 8,
            "lagged",
            json!({
                "first_missed": (JOURNAL_START + 7).to_string(),
                "last_missed": (JOURNAL_START + 8).to_string()
            }),
        ),
        (JOURNAL_START + 8, "live_lagged", json!({"missed": "7"})),
        (
            JOURNAL_START + 9,
            "lifecycle",
            lifecycle(JOURNAL_START + 9, json!({"state": "settled"})),
        ),
    ]
}

#[tokio::test]
async fn memories_subscribe_projects_and_resumes_lifecycle_events() {
    tokio::time::timeout(Duration::from_secs(5), async {
        let (mut body, script) = open_settlement_feed(SettlementFeed::Finite).await;
        let (name, id, data) = next_settlement_sse(&mut body)
            .await
            .expect("opening receipt");
        assert_eq!((name.as_str(), id), ("receipt", None));
        assert_eq!(data["receipt"]["op"], "subscribe");

        let (name, id, data) = next_settlement_sse(&mut body)
            .await
            .expect("business event");
        assert_eq!((name.as_str(), id), ("message", None));
        assert_eq!(data["event_type"], "encoded");
        assert_eq!(data["memory_id"], JOURNAL_MEMORY.to_string());
        assert_eq!(data["lsn"], u64::MAX.to_string());

        for (position, name, data) in settlement_sse_frames() {
            let id = format!("{CURSOR_GENERATION}:{position}");
            assert_eq!(
                next_settlement_sse(&mut body).await,
                Some((name.into(), Some(id), data))
            );
        }
        let expected_close = json!({
            "final_cursor": format!("{CURSOR_GENERATION}:{}", JOURNAL_START + 9),
            "reason": "ended"
        });
        assert_eq!(
            next_settlement_sse(&mut body).await,
            Some(("closed".into(), None, expected_close))
        );
        assert_eq!(next_settlement_sse(&mut body).await, None);
        assert_managed_unsubscribe(&script);
    })
    .await
    .expect("finite subscription deadline");
}

#[tokio::test]
async fn an_unrecognised_engine_value_ends_the_feed_with_an_error_close_and_no_event() {
    tokio::time::timeout(Duration::from_secs(5), async {
        let (mut body, script) = open_settlement_feed(SettlementFeed::UnrecognisedEdge).await;
        assert_eq!(
            next_settlement_sse(&mut body).await.expect("receipt").0,
            "receipt"
        );
        let (name, id, data) = next_settlement_sse(&mut body).await.expect("closing frame");
        assert_eq!((name.as_str(), id), ("closed", None));
        assert_eq!(data["reason"], "error");
        assert_eq!(
            data.as_object().map(serde_json::Map::len),
            Some(2),
            "the close carries only final_cursor and reason, never the engine's value"
        );
        assert_eq!(next_settlement_sse(&mut body).await, None);
        assert_managed_unsubscribe(&script);
    })
    .await
    .expect("engine-fault subscription deadline");
}

#[tokio::test]
async fn memories_subscribe_refuses_bad_cursor_and_releases_stream() {
    tokio::time::timeout(Duration::from_secs(5), async {
        let denied = recall_denied();
        for (uri, header) in [
            (format!("/v1/subscribe?from_cursor={CURSOR_GENERATION}:1"), Some("invalid cursor")),
            ("/v1/subscribe?from_cursor=invalid".into(), None),
        ] {
            assert_subscribe_problem(
                &uri, header, &denied, &[], StatusCode::BAD_REQUEST, "request.invalid",
            ).await;
        }

        let foreign_cursor = invalid_argument(
            "subscribe: cursor must belong to the current generation and be at or below the journal tail",
        );
        let foreign = "22222222-2222-2222-2222-222222222222:1";
        let subscribe = [Opcode::SubscribeReq.as_u16()];
        for (uri, header) in [
            (format!("/v1/subscribe?from_cursor={foreign}"), None),
            (format!("/v1/subscribe?from_cursor={CURSOR_GENERATION}:1"), Some(foreign)),
        ] {
            assert_subscribe_problem(
                &uri, header, &foreign_cursor, &subscribe, StatusCode::BAD_REQUEST, "request.invalid",
            ).await;
        }

        assert_subscribe_problem(
            "/v1/subscribe", None, &denied, &subscribe, StatusCode::FORBIDDEN, "auth.forbidden",
        ).await;

        let (mut body, script) = open_settlement_feed(SettlementFeed::Idle).await;
        assert_eq!(
            next_settlement_sse(&mut body).await.expect("receipt").0,
            "receipt"
        );
        assert_eq!(script.opcodes(), [Opcode::SubscribeReq.as_u16()]);
        drop(body);
        while script.opcodes().len() == 1 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_managed_unsubscribe(&script);
    })
    .await
    .expect("subscription refusal and disconnect deadline");
}

#[tokio::test]
#[ignore = "requires an isolated local Brain space and a concurrent writer"]
async fn settlement_subscribe_http_live() {
    let addr: std::net::SocketAddr = std::env::var("SETTLEMENT_TEST_BRAIN_ADDR")
        .expect("local native Brain address")
        .parse()
        .expect("native socket address");
    assert!(addr.ip().is_loopback(), "live Brain must be on loopback");
    let key = std::env::var("SETTLEMENT_TEST_RECALL_KEY").expect("isolated space recall key");
    let auth = axum::http::HeaderValue::from_str(&format!("Bearer {key}"))
        .unwrap_or_else(|_| panic!("invalid recall key header"));
    let request = Request::builder()
        .uri("/v1/subscribe")
        .header("authorization", auth)
        .body(Body::empty())
        .expect("live subscribe request");
    tokio::time::timeout(Duration::from_secs(30), async {
        let response = brain_edge::app::router(EdgeState::new(config(addr)))
            .oneshot(request)
            .await
            .expect("router response");
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()["content-type"], "text/event-stream");

        let mut body = response.into_body();
        assert_eq!(
            next_settlement_sse(&mut body)
                .await
                .expect("live receipt")
                .0,
            "receipt"
        );
        println!("settlement subscription ready");
        let mut accepted = std::collections::HashSet::new();
        let mut previous = None;
        loop {
            let (name, id, data) = next_settlement_sse(&mut body).await.expect("live event");
            match name.as_str() {
                "lifecycle" => {
                    let position: u64 = data["position"]
                        .as_str()
                        .expect("position")
                        .parse()
                        .expect("decimal position");
                    assert!(previous.is_none_or(|previous| previous < position));
                    previous = Some(position);
                    let id = id.expect("journal event id");
                    assert_eq!(
                        id.split_once(':').expect("generation and position").1,
                        position.to_string()
                    );

                    let write_lsn = data["write_lsn"].as_str().expect("write LSN");
                    match data["state"]["state"].as_str().expect("lifecycle state") {
                        "accepted" => assert!(accepted.insert(write_lsn.to_owned())),
                        "settled" if accepted.contains(write_lsn) => break,
                        "failed" if accepted.contains(write_lsn) => {
                            panic!("write {write_lsn} failed to settle")
                        }
                        _ => {}
                    }
                }
                // Lost live business events; the journal this waiter reads lost nothing.
                "live_lagged" => {}
                "closed" | "lagged" => {
                    panic!("live subscription returned {name} before settlement")
                }
                _ => panic!("unexpected live subscription event {name}"),
            }
        }
    })
    .await
    .expect("live subscription deadline");
}

// --- memory feedback and speakers -------------------------------------------

use brain_db_sdk::wire::types::{
    FeedbackVerdictWire, MemoryFeedbackRequest, MemoryFeedbackResponse, MemorySpeakersRequest,
    MemorySpeakersResponse,
};

/// Memory ids at or above this are absent from the mock's space.
const UNKNOWN_FLOOR: u128 = 1 << 100;
/// The mock space's speaker registry, in registry order.
const SPEAKERS: [&str; 3] = ["Ada", "Grace", "Linus"];
const FEEDBACK_PATH: &str = "/v1/memories/feedback";
const CLAIM: &str = "019faf38-50f1-7202-a06f-fc1813453d61";

/// Answer MEMORY_FEEDBACK and MEMORY_SPEAKERS; `false` for any other op.
///
/// Feedback records every item below [`UNKNOWN_FLOOR`] and names the claim
/// of each recorded `Wrong` item. Speakers pages through [`SPEAKERS`] with
/// a one-byte index cursor.
async fn answer_feedback_or_speakers(sock: &mut TcpStream, f: &Frame) -> bool {
    if f.opcode == Opcode::MemoryFeedbackReq.as_u16() {
        let request: MemoryFeedbackRequest =
            from_cbor_bytes(request_body(f)).expect("decode feedback");
        let (known, unknown): (Vec<_>, Vec<_>) = request
            .items()
            .iter()
            .partition(|item| item.memory_id < UNKNOWN_FLOOR);
        let wrong_claims = known
            .iter()
            .filter(|item| item.verdict == FeedbackVerdictWire::Wrong)
            .filter_map(|item| item.statement_id)
            .collect();
        let response = MemoryFeedbackResponse::new(
            u32::try_from(known.len()).expect("bounded"),
            unknown.iter().map(|item| item.memory_id).collect(),
            wrong_claims,
            1_700_000_000_000,
        )
        .expect("bounded reply");
        send_frame(sock, Opcode::MemoryFeedbackResp, f.stream_id, &response).await;
        true
    } else if f.opcode == Opcode::MemorySpeakersReq.as_u16() {
        let request: MemorySpeakersRequest =
            from_cbor_bytes(request_body(f)).expect("decode speakers");
        let start = request.cursor.first().map_or(0, |at| usize::from(*at));
        let end = (start + request.limit as usize).min(SPEAKERS.len());
        let response = MemorySpeakersResponse {
            speakers: SPEAKERS[start..end]
                .iter()
                .map(|s| (*s).to_owned())
                .collect(),
            next_cursor: if end < SPEAKERS.len() {
                vec![u8::try_from(end).expect("small registry")]
            } else {
                Vec::new()
            },
        };
        send_frame(sock, Opcode::MemorySpeakersResp, f.stream_id, &response).await;
        true
    } else {
        false
    }
}

mod feedback_speakers {
    use super::*;

    async fn http(
        state: EdgeState,
        method: &str,
        uri: &str,
        body: Option<&str>,
        headers: &[(&str, &str)],
    ) -> (StatusCode, HeaderMap, serde_json::Value) {
        let mut request = Request::builder().method(method).uri(uri);
        if body.is_some() {
            request = request.header("content-type", "application/json");
        }
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
        let response = brain_edge::app::router(state)
            .oneshot(
                request
                    .body(body.map_or_else(Body::empty, |b| Body::from(b.to_owned())))
                    .expect("build request"),
            )
            .await
            .expect("router response");
        let (parts, body) = response.into_parts();
        let bytes = axum::body::to_bytes(body, 1 << 20)
            .await
            .expect("read body");
        (
            parts.status,
            parts.headers,
            serde_json::from_slice(&bytes).expect("JSON body"),
        )
    }

    fn delegated_state(addr: std::net::SocketAddr) -> EdgeState {
        EdgeState::with_resolver(config(addr), Arc::new(DelegatingResolver))
    }

    #[tokio::test]
    async fn feedback_records_verdicts_under_the_delegated_identity() {
        let (addr, handle) = spawn_scripted_mock(Script::default()).await;
        let unknown = UNKNOWN_FLOOR.to_string();
        let input = json!({"items": [
            {"memory_id": "65536", "verdict": "used"},
            {"memory_id": "131072", "verdict": "not_used"},
            {"memory_id": "196608", "verdict": "wrong", "statement_id": CLAIM},
            {"memory_id": unknown, "verdict": "used"},
        ]})
        .to_string();
        let (status, headers, body) = http(
            delegated_state(addr),
            "POST",
            FEEDBACK_PATH,
            Some(&input),
            &[
                ("x-brain-subject", "end-user-42"),
                ("idempotency-key", "feedback-key"),
            ],
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert!(headers.contains_key("x-request-id"));
        assert_eq!(
            body,
            json!({
                "recorded": 3,
                "unknown": [unknown],
                "wrong_claims": [CLAIM],
                "recorded_at_unix_nanos": 1_700_000_000_000_u64,
            })
        );

        assert_eq!(handle.opcodes(), [Opcode::MemoryFeedbackReq.as_u16()]);
        let request: MemoryFeedbackRequest = sent(&handle, Opcode::MemoryFeedbackReq);
        assert_eq!(request.recall_request_id(), None);
        let items: Vec<_> = request
            .items()
            .iter()
            .map(|item| (item.memory_id, item.verdict, item.statement_id.is_some()))
            .collect();
        assert_eq!(
            items,
            [
                (65_536, FeedbackVerdictWire::Used, false),
                (131_072, FeedbackVerdictWire::NotUsed, false),
                (196_608, FeedbackVerdictWire::Wrong, true),
                (UNKNOWN_FLOOR, FeedbackVerdictWire::Used, false),
            ]
        );
        let actor = request.act_as().expect("delegated identity");
        assert_eq!(actor.namespace, "acme");
        assert_eq!(actor.space, "support-bot");
        assert_eq!(actor.subject, "end-user-42");
        let options = captured_options(&handle, Opcode::MemoryFeedbackReq);
        assert_eq!(
            options[0].idempotency_key,
            Some(brain_db_sdk::idempotency::native_key(
                "acme",
                "support-bot",
                "feedback-key",
            ))
        );
    }

    #[tokio::test]
    async fn feedback_refuses_malformed_verdicts_before_dispatch() {
        let (addr, handle) = spawn_scripted_mock(Script::default()).await;
        let item = |id: usize| json!({"memory_id": id.to_string(), "verdict": "used"});
        let over: Vec<_> = (1..=65).map(item).collect();
        let subject = [("x-brain-subject", "end-user-42")];
        for (input, status, code, detail) in [
            (
                json!({"items": []}),
                400,
                "request.invalid",
                "items: must hold 1..=64 verdicts",
            ),
            (
                json!({"items": over}),
                400,
                "request.invalid",
                "items: must hold 1..=64 verdicts",
            ),
            (
                json!({"items": [item(7), item(8), item(7)]}),
                400,
                "request.invalid",
                "items: names memory 7 more than once",
            ),
            (
                json!({"items": [item(7), {"memory_id": "7x", "verdict": "used"}]}),
                400,
                "request.invalid",
                "items[1].memory_id: must be a decimal memory id",
            ),
            (
                json!({"items": [{"memory_id": "7", "verdict": "wrong", "statement_id": "nope"}]}),
                400,
                "request.invalid",
                "items[0].statement_id: must be a UUID",
            ),
            (
                json!({"items": [{"memory_id": "7", "verdict": "maybe"}]}),
                422,
                "validation.failed",
                "unknown variant `maybe`",
            ),
            (
                json!({"items": [item(7)], "recall_request_id": CLAIM}),
                422,
                "validation.failed",
                "unknown field `recall_request_id`",
            ),
            (json!({}), 422, "validation.failed", "missing field `items`"),
        ] {
            let (got, headers, problem) = http(
                delegated_state(addr),
                "POST",
                FEEDBACK_PATH,
                Some(&input.to_string()),
                &subject,
            )
            .await;
            assert_eq!(got.as_u16(), status, "{input}: {problem}");
            assert_eq!(headers["content-type"], "application/problem+json");
            assert_eq!(problem["code"], code, "{input}");
            assert_eq!(problem["instance"], FEEDBACK_PATH);
            let text = problem["detail"].as_str().expect("detail");
            assert!(text.contains(detail), "{input}: {text}");
        }

        let (status, _, problem) = http(
            delegated_state(addr),
            "POST",
            FEEDBACK_PATH,
            Some(&json!({"items": [item(7)]}).to_string()),
            &[],
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{problem}");
        assert_eq!(problem["code"], "scope.subject_required");
        assert_eq!(handle.opcodes(), Vec::<u16>::new());
    }

    #[tokio::test]
    async fn feedback_refused_by_brain_names_its_operation() {
        let refusal = ErrorResponse {
            code: ErrorCodeWire::PermissionDenied,
            category: ErrorCategoryWire::Authorization,
            message: "ENCODE is required".into(),
            details: None,
            retry_after_ms: None,
        };
        let (addr, handle) = spawn_scripted_mock(Script::refusing(&refusal)).await;
        let (status, _, problem) = http(
            delegated_state(addr),
            "POST",
            FEEDBACK_PATH,
            Some(r#"{"items":[{"memory_id":"7","verdict":"used"}]}"#),
            &[("x-brain-subject", "end-user-42")],
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{problem}");
        assert_eq!(problem["code"], "auth.forbidden");
        assert_eq!(problem["receipt"]["op"], "memory_feedback");
        assert_eq!(handle.opcodes(), [Opcode::MemoryFeedbackReq.as_u16()]);
    }

    #[tokio::test]
    async fn speakers_page_through_the_space_registry() {
        let (addr, handle) = spawn_scripted_mock(Script::default()).await;
        let state = delegated_state(addr);
        let (status, headers, first) = http(
            state.clone(),
            "GET",
            "/v1/memories/speakers?limit=2",
            None,
            &[],
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{first}");
        assert!(headers.contains_key("x-request-id"));
        assert_eq!(
            first,
            json!({"data": [{"name": "Ada"}, {"name": "Grace"}], "meta": {"next_cursor": "02"}})
        );
        let (status, _, last) = http(
            state.clone(),
            "GET",
            "/v1/memories/speakers?limit=2&cursor=02",
            None,
            &[],
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{last}");
        assert_eq!(last, json!({"data": [{"name": "Linus"}], "meta": {}}));
        let (status, _, all) = http(state, "GET", "/v1/memories/speakers", None, &[]).await;
        assert_eq!(status, StatusCode::OK, "{all}");
        assert_eq!(all["data"].as_array().map(Vec::len), Some(3));
        assert_eq!(all["meta"], json!({}));

        let requests: Vec<MemorySpeakersRequest> = handle
            .frames()
            .iter()
            .filter(|frame| frame.opcode == Opcode::MemorySpeakersReq.as_u16())
            .map(|frame| from_cbor_bytes(request_body(frame)).expect("decode speakers"))
            .collect();
        let pages: Vec<_> = requests
            .iter()
            .map(|request| (request.limit, request.cursor.clone()))
            .collect();
        assert_eq!(pages, [(2, vec![]), (2, vec![2]), (50, vec![])]);
        for request in &requests {
            let actor = request.act_as.as_ref().expect("delegated identity");
            assert_eq!(actor.namespace, "acme");
            assert_eq!(actor.space, "support-bot");
        }
    }

    #[tokio::test]
    async fn speakers_refuse_bad_paging_before_dispatch() {
        let (addr, handle) = spawn_scripted_mock(Script::default()).await;
        for (query, status, code, detail) in [
            (
                "limit=0",
                400,
                "request.invalid",
                "limit: must be in 1..=100",
            ),
            (
                "limit=101",
                400,
                "request.invalid",
                "limit: must be in 1..=100",
            ),
            (
                "limit=ten",
                400,
                "request.invalid",
                "limit: must be an unsigned integer",
            ),
            (
                "cursor=zz",
                400,
                "request.invalid",
                "cursor: must be a hex continuation token",
            ),
            (
                "cursor=abc",
                400,
                "request.invalid",
                "cursor: must be a hex continuation token",
            ),
            (
                "speaker=Ada",
                422,
                "validation.failed",
                "unknown field `speaker`",
            ),
        ] {
            let uri = format!("/v1/memories/speakers?{query}");
            let (got, headers, problem) = http(delegated_state(addr), "GET", &uri, None, &[]).await;
            assert_eq!(got.as_u16(), status, "{query}: {problem}");
            assert_eq!(headers["content-type"], "application/problem+json");
            assert_eq!(problem["code"], code, "{query}");
            assert_eq!(problem["instance"], "/v1/memories/speakers");
            let text = problem["detail"].as_str().expect("detail");
            assert!(text.contains(detail), "{query}: {text}");
        }
        assert_eq!(handle.opcodes(), Vec::<u16>::new());
    }
}

// --- cursor pages of sessions, spaces, entity types and extractors ----------

use brain_db_sdk::wire::types::{
    EntityTypeListItem, EntityTypeListRequest, EntityTypeListResponseFrame, ExtractorListItem,
    ExtractorListRequest, ExtractorListResponseFrame, SessionListRequest, SpaceListRequest,
};

/// One page of `rows` from a one-byte index cursor, as the mock answers every
/// cursor list: the next cursor is the index after the page, empty at the end.
fn page_of<T: Clone>(rows: &[T], limit: u32, cursor: &[u8]) -> (Vec<T>, Vec<u8>) {
    let start = cursor
        .first()
        .map_or(0, |at| usize::from(*at))
        .min(rows.len());
    let end = (start + limit as usize).min(rows.len());
    let next = if end < rows.len() {
        vec![u8::try_from(end).expect("small fixture")]
    } else {
        Vec::new()
    };
    (rows[start..end].to_vec(), next)
}

/// The mock scope's entity types, ascending by qualified name.
const ENTITY_TYPES: [&str; 3] = ["acme:Device", "brain:Organization", "brain:Person"];
/// The mock scope's extractors, ascending by `<namespace>:<name>`.
const EXTRACTORS: [&str; 3] = ["llm", "pattern", "zone"];

/// Answer ENTITY_TYPE_LIST and EXTRACTOR_LIST with [`page_of`] pages of
/// [`ENTITY_TYPES`] and [`EXTRACTORS`]; `false` for any other op.
async fn answer_type_lists(sock: &mut TcpStream, f: &Frame) -> bool {
    if f.opcode == Opcode::EntityTypeListReq.as_u16() {
        let request: EntityTypeListRequest =
            from_cbor_bytes(request_body(f)).expect("decode entity type list");
        let rows: Vec<_> = (1u32..)
            .zip(ENTITY_TYPES)
            .map(|(entity_type_id, qname)| EntityTypeListItem {
                entity_type_id,
                type_qname: qname.into(),
                declared: qname.starts_with("acme:"),
                created_at_unix_nanos: 5,
            })
            .collect();
        let (items, next_cursor) = page_of(&rows, request.limit, &request.cursor);
        let page = EntityTypeListResponseFrame { items, next_cursor };
        send_frame(sock, Opcode::EntityTypeListResp, f.stream_id, &page).await;
        true
    } else if f.opcode == Opcode::ExtractorListReq.as_u16() {
        let request: ExtractorListRequest =
            from_cbor_bytes(request_body(f)).expect("decode extractor list");
        let rows: Vec<_> = (1u32..)
            .zip(EXTRACTORS)
            .map(|(extractor_id, name)| ExtractorListItem {
                extractor_id,
                namespace: "acme".into(),
                name: name.into(),
                kind: if name == "llm" { 2 } else { 0 },
                schema_version: 1,
                created_at_unix_nanos: 6,
            })
            .collect();
        let (items, next_cursor) = page_of(&rows, request.limit, &request.cursor);
        let page = ExtractorListResponseFrame { items, next_cursor };
        send_frame(sock, Opcode::ExtractorListResp, f.stream_id, &page).await;
        true
    } else {
        false
    }
}

mod list_cursors {
    use super::*;

    fn delegated_state(addr: std::net::SocketAddr) -> EdgeState {
        EdgeState::with_resolver(config(addr), Arc::new(DelegatingResolver))
    }

    /// GET `path` and return the status and body, asserting a JSON body.
    async fn get(state: &EdgeState, path: &str) -> (StatusCode, serde_json::Value) {
        let (status, headers, body) = send_with_headers(state.clone(), "GET", path, None).await;
        if status.is_success() {
            assert!(headers.contains_key("brain-server-request-id"), "{path}");
        }
        (status, body)
    }

    /// The `(limit, cursor)` and delegated identity of every request `opcode`
    /// carried, in order.
    fn pages<T: serde::de::DeserializeOwned>(
        handle: &Script,
        opcode: Opcode,
        page: impl Fn(T) -> (u32, Vec<u8>, Option<ActAs>),
    ) -> Vec<(u32, Vec<u8>)> {
        handle
            .frames()
            .iter()
            .filter(|frame| frame.opcode == opcode.as_u16())
            .map(|frame| page(from_cbor_bytes(request_body(frame)).expect("decode list")))
            .map(|(limit, cursor, act_as)| {
                let actor = act_as.expect("delegated identity");
                assert_eq!(
                    (actor.namespace.as_str(), actor.space.as_str()),
                    ("acme", "support-bot")
                );
                (limit, cursor)
            })
            .collect()
    }

    #[tokio::test]
    async fn sessions_page_with_the_cursor_the_previous_page_returned() {
        let (addr, handle) = spawn_scripted_mock(Script::default()).await;
        let state = delegated_state(addr);
        let (status, first) = get(&state, "/v1/sessions?limit=2").await;
        assert_eq!(status, StatusCode::OK, "{first}");
        let ids = |page: &serde_json::Value| {
            page["data"]
                .as_array()
                .expect("data")
                .iter()
                .map(|row| row["session_id"].as_str().expect("id").to_owned())
                .collect::<Vec<_>>()
        };
        assert_eq!(ids(&first), ["9", "8"]);
        assert_eq!(
            first["meta"],
            json!({"space_id": "support-bot", "next_cursor": "02"})
        );
        assert!(first.get("receipt").is_none(), "{first}");
        let (status, last) = get(&state, "/v1/sessions?limit=2&cursor=02").await;
        assert_eq!(status, StatusCode::OK, "{last}");
        assert_eq!(ids(&last), ["7"]);
        assert_eq!(last["meta"], json!({"space_id": "support-bot"}));
        let requests = pages(&handle, Opcode::SessionListReq, |r: SessionListRequest| {
            (r.limit, r.cursor, r.act_as)
        });
        assert_eq!(requests, [(2, vec![]), (2, vec![2])]);
    }

    #[tokio::test]
    async fn spaces_page_with_the_cursor_the_previous_page_returned() {
        let (addr, handle) = spawn_scripted_mock(Script::default()).await;
        let state = delegated_state(addr);
        let (status, first) = get(&state, "/v1/spaces?limit=1").await;
        assert_eq!(status, StatusCode::OK, "{first}");
        assert_eq!(first["data"][0]["space_id"], "acme:prod", "{first}");
        assert_eq!(first["data"].as_array().map(Vec::len), Some(1));
        assert_eq!(
            first["meta"],
            json!({"next_cursor": "01", "cross_shard_complete": true})
        );
        let (status, last) = get(&state, "/v1/spaces?limit=1&cursor=01").await;
        assert_eq!(status, StatusCode::OK, "{last}");
        assert_eq!(last["data"][0]["space_id"], NAMED_KEY_SPACE, "{last}");
        assert_eq!(last["meta"], json!({"cross_shard_complete": true}));
        let (status, all) = get(&state, "/v1/spaces").await;
        assert_eq!(status, StatusCode::OK, "{all}");
        assert_eq!(all["data"].as_array().map(Vec::len), Some(2));
        let requests: Vec<_> = handle
            .frames
            .lock()
            .expect("frame log")
            .iter()
            .filter(|frame| frame.opcode == Opcode::SpaceListReq.as_u16())
            .map(|frame| {
                let r: SpaceListRequest =
                    from_cbor_bytes(request_body(frame)).expect("decode space list");
                (r.limit, r.cursor)
            })
            .collect();
        assert_eq!(requests, [(1, vec![]), (1, vec![1]), (50, vec![])]);
    }

    #[tokio::test]
    async fn spaces_by_ids_list_only_the_named_spaces_of_the_namespace() {
        let (addr, handle) = spawn_scripted_mock(Script::default()).await;
        let state = delegated_state(addr);
        let path = format!("/v1/spaces?ids={NAMED_KEY_SPACE},elsewhere&limit=5");
        let (status, page) = get(&state, &path).await;
        assert_eq!(status, StatusCode::OK, "{page}");
        let listed: Vec<_> = page["data"]
            .as_array()
            .expect("data")
            .iter()
            .map(|row| row["space_id"].as_str().expect("space_id").to_owned())
            .collect();
        assert_eq!(listed, [NAMED_KEY_SPACE]);
        assert_eq!(page["meta"], json!({"cross_shard_complete": true}));

        let (status, first) = get(&state, "/v1/spaces?ids=acme:prod,elsewhere&limit=1").await;
        assert_eq!(status, StatusCode::OK, "{first}");
        assert_eq!(first["data"][0]["space_id"], "acme:prod", "{first}");
        let (status, next) = get(
            &state,
            "/v1/spaces?ids=acme:prod,elsewhere&limit=1&cursor=01",
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{next}");
        assert_eq!(next["data"], json!([]), "{next}");

        let requests: Vec<_> = handle
            .frames
            .lock()
            .expect("frame log")
            .iter()
            .filter(|frame| frame.opcode == Opcode::SpaceListReq.as_u16())
            .map(|frame| {
                let r: SpaceListRequest =
                    from_cbor_bytes(request_body(frame)).expect("decode space list");
                let actor = r.act_as.expect("delegated identity");
                assert_eq!(
                    (actor.namespace.as_str(), actor.space.as_str()),
                    ("acme", "support-bot")
                );
                (r.limit, r.cursor, r.spaces)
            })
            .collect();
        let named = |ids: &[&str]| ids.iter().map(|id| (*id).to_owned()).collect::<Vec<_>>();
        assert_eq!(
            requests,
            [
                (5, vec![], named(&[NAMED_KEY_SPACE, "elsewhere"])),
                (1, vec![], named(&["acme:prod", "elsewhere"])),
                (1, vec![1], named(&["acme:prod", "elsewhere"])),
            ]
        );
    }

    #[tokio::test]
    async fn spaces_by_ids_refuse_a_bad_filter_before_dispatch() {
        let (addr, handle) = spawn_scripted_mock(Script::default()).await;
        let state = delegated_state(addr);
        let too_many: Vec<String> = (0..=200).map(|i| format!("s{i}")).collect();
        let too_many = format!("ids={}", too_many.join(","));
        for (query, detail) in [
            (
                "ids=",
                "ids: must contain comma-separated non-blank space ids",
            ),
            (
                "ids=a,,b",
                "ids: must contain comma-separated non-blank space ids",
            ),
            (
                "ids=a,%20",
                "ids: must contain comma-separated non-blank space ids",
            ),
            ("ids=a,b,a", "ids: must not name a space twice"),
            (too_many.as_str(), "ids: must name at most 200 spaces"),
        ] {
            let path = format!("/v1/spaces?{query}");
            let (got, headers, problem) =
                send_with_headers(state.clone(), "GET", &path, None).await;
            assert_eq!(got, StatusCode::BAD_REQUEST, "{query}: {problem}");
            assert_eq!(headers["content-type"], "application/problem+json");
            assert_eq!(problem["code"], "request.invalid", "{query}");
            assert_eq!(problem["instance"], "/v1/spaces", "{query}");
            assert_eq!(problem["detail"], detail, "{query}");
        }
        assert_eq!(handle.opcodes(), Vec::<u16>::new());
    }

    #[tokio::test]
    async fn entity_types_page_with_the_cursor_the_previous_page_returned() {
        let (addr, handle) = spawn_scripted_mock(Script::default()).await;
        let state = delegated_state(addr);
        let (status, first) = get(&state, "/v1/entity-types?limit=2").await;
        assert_eq!(status, StatusCode::OK, "{first}");
        assert_eq!(
            first,
            json!({
                "data": [
                    {"entity_type_id": 1, "type_qname": "acme:Device", "declared": true,
                     "created_at_unix_nanos": 5},
                    {"entity_type_id": 2, "type_qname": "brain:Organization", "declared": false,
                     "created_at_unix_nanos": 5}
                ],
                "meta": {"next_cursor": "02"}
            })
        );
        let (status, last) = get(&state, "/v1/entity-types?limit=2&cursor=02").await;
        assert_eq!(status, StatusCode::OK, "{last}");
        assert_eq!(last["data"][0]["type_qname"], "brain:Person", "{last}");
        assert_eq!(last["data"].as_array().map(Vec::len), Some(1));
        assert_eq!(last["meta"], json!({}));
        let requests = pages(
            &handle,
            Opcode::EntityTypeListReq,
            |r: EntityTypeListRequest| (r.limit, r.cursor, r.act_as),
        );
        assert_eq!(requests, [(2, vec![]), (2, vec![2])]);
    }

    #[tokio::test]
    async fn extractors_page_with_the_cursor_the_previous_page_returned() {
        let (addr, handle) = spawn_scripted_mock(Script::default()).await;
        let state = delegated_state(addr);
        let (status, first) = get(&state, "/v1/extractors?limit=2").await;
        assert_eq!(status, StatusCode::OK, "{first}");
        let names = |page: &serde_json::Value| {
            page["data"]
                .as_array()
                .expect("data")
                .iter()
                .map(|row| row["name"].as_str().expect("name").to_owned())
                .collect::<Vec<_>>()
        };
        assert_eq!(names(&first), ["llm", "pattern"]);
        assert_eq!(first["data"][0]["kind"], "llm");
        assert_eq!(first["meta"], json!({"next_cursor": "02"}));
        let (status, last) = get(&state, "/v1/extractors?limit=2&cursor=02").await;
        assert_eq!(status, StatusCode::OK, "{last}");
        assert_eq!(names(&last), ["zone"]);
        assert_eq!(last["meta"], json!({}));
        let (status, all) = get(&state, "/v1/extractors").await;
        assert_eq!(status, StatusCode::OK, "{all}");
        assert_eq!(names(&all), ["llm", "pattern", "zone"]);
        let requests = pages(
            &handle,
            Opcode::ExtractorListReq,
            |r: ExtractorListRequest| (r.limit, r.cursor, r.act_as),
        );
        assert_eq!(requests, [(2, vec![]), (2, vec![2]), (50, vec![])]);
    }

    #[tokio::test]
    async fn list_cursors_refuse_bad_paging_before_dispatch() {
        let (addr, handle) = spawn_scripted_mock(Script::default()).await;
        let state = delegated_state(addr);
        for route in [
            "/v1/sessions",
            "/v1/spaces",
            "/v1/entity-types",
            "/v1/extractors",
        ] {
            for (query, status, code, detail) in [
                (
                    "limit=0",
                    400,
                    "request.invalid",
                    "limit: must be in 1..=1000",
                ),
                (
                    "limit=1001",
                    400,
                    "request.invalid",
                    "limit: must be in 1..=1000",
                ),
                (
                    "limit=ten",
                    400,
                    "request.invalid",
                    "limit: must be an unsigned integer",
                ),
                (
                    "cursor=zz",
                    400,
                    "request.invalid",
                    "cursor: must be a hex continuation token",
                ),
                (
                    "cursor=",
                    400,
                    "request.invalid",
                    "cursor: must be a hex continuation token",
                ),
                (
                    "cursor=abc",
                    400,
                    "request.invalid",
                    "cursor: must be a hex continuation token",
                ),
                (
                    "offset=2",
                    422,
                    "validation.failed",
                    "unknown field `offset`",
                ),
            ] {
                let path = format!("{route}?{query}");
                let (got, headers, problem) =
                    send_with_headers(state.clone(), "GET", &path, None).await;
                assert_eq!(got.as_u16(), status, "{path}: {problem}");
                assert_eq!(headers["content-type"], "application/problem+json");
                assert_eq!(problem["code"], code, "{path}");
                assert_eq!(problem["instance"], route, "{path}");
                let text = problem["detail"].as_str().expect("detail");
                assert!(text.contains(detail), "{path}: {text}");
            }
        }
        assert_eq!(handle.opcodes(), Vec::<u16>::new());
    }
}
