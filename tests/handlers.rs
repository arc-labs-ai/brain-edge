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
    ActAs, AuthOkPayload, AuthPayload, Capabilities, EdgeDirectionWire, EdgeKindWire,
    EncodeRequest, EncodeResponse, EncodeStageArtifact, EntityCreateRequest, EntityCreateResponse,
    EntityGetResponse, EntityListItem, EntityListResponseFrame, EntityResolveResponse, EntityView,
    ErrorCategoryWire, ErrorCodeWire, ErrorDetails, ErrorResponse, EvidenceRefWire, ForgetMode,
    ForgetRequest, ForgetResponse, GetCapabilitiesResponse, GraphEdge, GraphEdgeKindWire,
    GraphFetchResponseFrame, GraphNode, GraphNodeKindWire, HelloPayload, InferenceKind,
    InferenceStep, Known, LinkResponse, MatchedQuestion, MatchedQuestionSourceWire,
    MatchedStatement, MemoryEdgeWire, MemoryGetRequest, MemoryGetResponse, MemoryHistoryEntry,
    MemoryHistoryKind, MemoryHistoryRequest, MemoryHistoryResponse, MemoryInspectRequest,
    MemoryInspectResponse, MemoryKindWire, MemoryLifecycleReason, MemoryLifecycleWire,
    MemoryListDirWire, MemoryListItem, MemoryListPipelineWire, MemoryListRequest,
    MemoryListResponseFrame, MemoryListSortWire, MemoryListStateWire, MemoryListTotalWire,
    MemoryPipelineCauseWire, MemoryPipelineDetailWire, MemoryPipelineStageRecordWire,
    MemoryPipelineStageStateWire, MemoryPipelineStageWire, MemoryPipelineWire, MemoryRelatedGroup,
    MemoryRelatedGroupKind, MemoryRelatedItem, MemoryRelatedRequest, MemoryRelatedResponse,
    MemoryResult, MemoryRowCounts, MemorySimilarItem, MemorySimilarRequest, MemorySimilarResponse,
    MemorySourceWire, MemorySupersedeRequest, MemorySupersedeResponse, PingRequest,
    PlanResponseFrame, PlanStatus, PlanStep, PongResponse, ReasonResponseFrame, ReasonStatus,
    RecallRequest, RecallResponseFrame, ReextractOutcome, ReextractRequest, ReextractResponse,
    RelationCreateRequest, RelationGetResponse, RelationListFromResponseFrame,
    RelationListToResponseFrame, RelationSupersedeRequest, RelationTraverseResponseFrame,
    RelationView, ResolutionOutcomeWire, RestoreOutcome, RestoreRequest, RestoreResponse,
    RetrieverNameWire, SchemaGetResponse, SchemaReplaceRequest, SchemaReplaceResponse, SchemaScope,
    SchemaUploadRequest, SchemaUploadResponse, SchemaValidateRequest, SchemaValidateResponse,
    ServerFeatures, SessionCreateResponse, SessionDeleteResponse, SessionGetRequest,
    SessionListResponse, SessionView, SpaceCreateResponse, SpaceDeleteResponse, SpaceListResponse,
    SpacePermissions, SpaceView, StatementCreateRequest, StatementCreateResponse,
    StatementGetResponse, StatementKindWire, StatementListResponseFrame, StatementObjectWire,
    StatementValueWire, StatementView, TransitionKind, TraversalPathWire, TraversalStepWire,
    UnlinkResponse, WelcomePayload,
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
fn id16(seed: u8) -> [u8; 16] {
    [seed; 16]
}

fn sample_entity_view() -> EntityView {
    EntityView {
        entity_id: id16(0x07),
        entity_type_id: 1,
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

fn sample_relation_view() -> RelationView {
    RelationView {
        relation_id: id16(0x10),
        chain_root: id16(0x10),
        relation_type: "brain:knows".into(),
        from_entity: id16(0x11),
        to_entity: id16(0x12),
        properties_blob: Vec::new(),
        evidence: EvidenceRefWire::Inline(Vec::new()),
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
        flags: 0,
    }
}

fn sample_memory_result(tag: u8, text: &str) -> MemoryResult {
    MemoryResult {
        speaker: None,
        memory_id: u128::from(tag),
        text: text.into(),
        similarity_score: 0.9,
        confidence: 0.8,
        salience_now: 0.5,
        kind: MemoryKindWire::Semantic,
        space_id: [tag; 16],
        session_id: 0,
        created_at_unix_nanos: 1,
        session_ordinal: None,
        lifecycle: MemoryLifecycleWire::Current,
        counts: Known::Unknown {
            reason: brain_db_sdk::wire::types::UnknownReason::Unavailable,
        },
        pipeline: MemoryPipelineWire::Settled,
        matched_question: None,
        edges: None,
        contributing_retrievers: vec![],
        matched_statements: vec![],
        exchange: vec![brain_db_sdk::wire::types::ExchangeMember {
            memory_id: u128::from(tag),
            text: text.into(),
            occurred_at_unix_nanos: None,
            created_at_unix_nanos: 1,
            speaker: None,
            matched: true,
        }],
        fused_score: 0.7,
        rerank_score: None,
        salience_initial: 0.5,
        lsn: 1,
        flags: 0,
        consolidated_at_unix_nanos: None,
        occurred_at_unix_nanos: None,
        edges_out_count: 0,
        edges_in_count: 0,
        graph: None,
    }
}

fn sample_statement_view() -> StatementView {
    StatementView {
        statement_id: id16(0x20),
        kind: StatementKindWire::Fact,
        subject: id16(0x21),
        subject_pending_audit_id: [0; 16],
        predicate: "brain:works_at".into(),
        object: StatementObjectWire::Value(StatementValueWire::Text("Acme".into())),
        confidence: 0.95,
        evidence: EvidenceRefWire::Inline(Vec::new()),
        extractor_id: 0,
        extracted_at_unix_nanos: 1,
        schema_version: 1,
        valid_from_unix_nanos: 10,
        valid_to_unix_nanos: 0,
        event_at_unix_nanos: 5,
        version: 1,
        superseded_by: [0; 16],
        supersedes: [0; 16],
        chain_root: id16(0x20),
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
        relation_id: id16(0x30),
        from: id16(0x31),
        to: id16(0x32),
        relation_type: "brain:knows".into(),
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
        created_at_unix_nanos: 10,
        occurred_at_unix_nanos: 8,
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
    space_status: Option<SpaceStatusResponse>,
    space_state: Option<SpaceStateResponse>,
}

#[derive(Clone, Copy)]
enum SettlementFeed {
    Finite,
    Idle,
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
            let request: RestoreRequest =
                from_cbor_bytes(request_body(&f)).expect("decode restore");
            let outcome = if script.restored.swap(true, Ordering::SeqCst) {
                RestoreOutcome::AlreadyActive
            } else {
                RestoreOutcome::Restored
            };
            send_frame(
                &mut sock,
                Opcode::RestoreResp,
                f.stream_id,
                &RestoreResponse {
                    memory_id: request.memory_id,
                    outcome,
                },
            )
            .await;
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
            replaced: false,
        },
    )
    .await;
}

fn statement_recall_hit() -> MemoryResult {
    MemoryResult {
        speaker: Some("Ada".into()),
        similarity_score: 0.0,
        fused_score: 0.0635,
        rerank_score: Some(4.25),
        contributing_retrievers: vec![RetrieverNameWire::Statement],
        matched_question: Some(MatchedQuestion {
            ordinal: 2,
            source: MatchedQuestionSourceWire::Hyde,
            text: "How do I enable dark mode?".into(),
        }),
        matched_statements: vec![
            MatchedStatement {
                text: "Settings uses dark mode".into(),
                subject: "Settings".into(),
                event_at_unix_nanos: Some(1_000_000_001),
            },
            MatchedStatement {
                text: "Dark mode reduces glare".into(),
                subject: "Dark mode".into(),
                event_at_unix_nanos: None,
            },
        ],
        exchange: vec![brain_db_sdk::wire::types::ExchangeMember {
            memory_id: 170,
            text: "first hit".into(),
            occurred_at_unix_nanos: None,
            created_at_unix_nanos: 1,
            speaker: Some("Ada".into()),
            matched: true,
        }],
        session_id: WIDE_SESSION_ID,
        ..sample_memory_result(0xAA, "first hit")
    }
}

async fn dispatch(sock: &mut TcpStream, f: &Frame) {
    let sid = f.stream_id;
    let op = f.opcode;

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
    } else if op == Opcode::EncodeReq.as_u16() {
        let request: EncodeRequest = from_cbor_bytes(request_body(f)).expect("decode encode");
        send_frame(
            sock,
            Opcode::EncodeResp,
            sid,
            &EncodeResponse {
                memory_id: 12345,
                was_deduplicated: false,
                salience: 0.42,
                auto_edges_added: 2,
                lsn: 1,
                space_id: id16(0x31),
                session_id: 17,
                kind: MemoryKindWire::Semantic,
                created_at_unix_nanos: 1_700_000_000,
                edges_out_count: 2,
                embedding_model_fp: id16(0x42),
                pending_stages: vec![brain_db_sdk::wire::types::StageKind::Extractor],
                has_active_schema: true,
                trace: (!request.wait.is_ack()).then(sample_encode_trace),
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
                evidence_complete: true,
                // Brain's ranking order: the first hit was found by the
                // statement lane only, so its semantic cosine is 0 while its
                // fused score leads.
                memories: vec![
                    statement_recall_hit(),
                    MemoryResult {
                        speaker: None,
                        similarity_score: 0.977,
                        fused_score: 0.0312,
                        rerank_score: None,
                        ..sample_memory_result(0xBB, "second hit")
                    },
                ],
                is_final: true,
                cumulative_count: 2,
                estimated_remaining: Some(0),
                trace: from_cbor_bytes::<RecallRequest>(request_body(f))
                    .expect("decode recall")
                    .trace
                    .then(|| Box::new(sample_recall_trace())),
            },
        )
        .await;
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
                duplicate_candidates: vec![id16(0x09)],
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
                resolved_entity: id16(0x07),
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
                items: vec![sample_relation_view()],
                next_cursor: Vec::new(),
                cumulative_count: 1,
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
async fn dispatch_memory_ops(sock: &mut TcpStream, f: &Frame) {
    let sid = f.stream_id;
    let op = f.opcode;

    if op == Opcode::MemoryGetReq.as_u16() {
        dispatch_memory_detail(sock, f, None).await;
        return;
    }
    if op == Opcode::MemoryListReq.as_u16() {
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
            None if req.ids == [1, 2] => {
                let mut sourced = sample_memory_list_item(
                    MemoryLifecycleWire::Current,
                    MemoryPipelineWire::Settled,
                );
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
        send_frame(sock, Opcode::MemoryListResp, sid, &page).await;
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
                items: vec![
                    item(MAX_LIFECYCLE_TEST_MEMORY_ID - (1 << 16), Some([0x12; 16])),
                    item(MAX_LIFECYCLE_TEST_MEMORY_ID - (1 << 16), Some([0x34; 16])),
                ],
                next_cursor: vec![0xca, 0xfe],
            },
            MemoryRelatedGroup {
                group: MemoryRelatedGroupKind::SameExchange,
                count: 2,
                items: vec![item(7 << 16, None)],
                next_cursor: vec![0x01, 0xff],
            },
        ]
    } else {
        vec![MemoryRelatedGroup {
            group: MemoryRelatedGroupKind::SharedEntity,
            count: 3,
            items: vec![item(8 << 16, Some([0x12; 16]))],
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
                },
                MemoryHistoryEntry {
                    at: cutoff + 2,
                    change: MemoryHistoryKind::Linked,
                    object_id: None,
                    by_memory: None,
                    actor: None,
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
            occurred_at: Some(8),
            stored_at: 10,
            supersedes: Some(u128::MAX - 1),
            superseded_by: None,
            pipeline: Known::Exact {
                value: MemoryPipelineDetailWire {
                    settled: true,
                    stages: vec![
                        MemoryPipelineStageRecordWire {
                            stage: MemoryPipelineStageWire::Extraction,
                            state: MemoryPipelineStageStateWire::Failed { cause: failed },
                            attempt: 2,
                            at: Some(12),
                        },
                        MemoryPipelineStageRecordWire {
                            stage: MemoryPipelineStageWire::EntityResolution,
                            state: MemoryPipelineStageStateWire::Skipped,
                            attempt: 0,
                            at: None,
                        },
                    ],
                },
            },
        },
    )
    .await;
}

/// Reasoning + memory-graph edge ops: plan, reason (both streamed), link, unlink.
/// The `MEMORY_INSPECT` arm of the mock engine.
///
/// Its own function because it answers two ways, which is the point of it:
/// memory 99 is answered with a `MemoryNotFound` error frame and everything
/// else reads back as present. The edge turns the first into a `404` through
/// the ordinary category mapping and the second into a `200`, and both
/// directions need covering.
async fn dispatch_memory_inspect(sock: &mut TcpStream, f: &Frame) {
    let request: MemoryInspectRequest = from_cbor_bytes(request_body(f)).expect("decode inspect");
    if request.memory_id == 99 {
        send_refusal(
            sock,
            f,
            &to_cbor_bytes(&ErrorResponse {
                code: ErrorCodeWire::MemoryNotFound,
                category: ErrorCategoryWire::NotFound,
                message: "memory 99 does not exist".into(),
                details: None,
                retry_after_ms: None,
            }),
        )
        .await;
        return;
    }

    if request.memory_id == 98 {
        send_refusal(
            sock,
            f,
            &to_cbor_bytes(&ErrorResponse {
                code: ErrorCodeWire::RateLimited,
                category: ErrorCategoryWire::ResourceExhausted,
                message: "memory inspection is rate limited".into(),
                details: None,
                retry_after_ms: Some(1500),
            }),
        )
        .await;
        return;
    }
    if request.memory_id == 97 {
        send_refusal(
            sock,
            f,
            &to_cbor_bytes(&ErrorResponse {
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
            }),
        )
        .await;
        return;
    }

    send_frame(
        sock,
        Opcode::MemoryInspectResp,
        f.stream_id,
        &inspect_fixture(&request),
    )
    .await;
}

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
        statements: Some(section(inspect_statement_fixture(request.as_of, range))),
        entities: Some(section(InspectEntityWire {
            id: id16(2),
            name: Some("Ada".into()),
            type_qname: "brain:Person".into(),
            aliases: vec!["Ada Lovelace".into()],
        })),
        relations: request.as_of.map(|_| {
            section(InspectRelationWire {
                id: id16(4),
                subject: id16(2),
                predicate: "visited".into(),
                object: id16(3),
                valid_from: 100,
                valid_to: Some(150),
                state: InspectRelationStateWire::Superseded,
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
        })),
        exchange: Some(section(ExchangeMember {
            memory_id: request.memory_id,
            text: "remembered text".into(),
            occurred_at_unix_nanos: None,
            created_at_unix_nanos: 100,
            speaker: Some("Ada".into()),
            matched: true,
        })),
        pending: if request.as_of.is_none() {
            vec![MemoryInspectSectionName::Relations]
        } else {
            Vec::new()
        },
    }
}

fn inspect_statement_fixture(
    as_of: Option<u64>,
    range: brain_db_sdk::wire::types::InspectTextRangeWire,
) -> brain_db_sdk::wire::types::InspectStatementWire {
    use brain_db_sdk::wire::types::{
        ClaimStateWire, InspectOccurrenceTimeWire, InspectOccurrenceWire, InspectStatementWire,
        StatementKindWire, StatementObjectWire,
    };

    InspectStatementWire {
        id: id16(1),
        subject: id16(2),
        predicate: "visited".into(),
        object: StatementObjectWire::EntityRef(id16(3)),
        kind: StatementKindWire::Event,
        confidence: 0.75,
        state: if as_of.is_some() {
            ClaimStateWire::Superseded
        } else {
            ClaimStateWire::Current
        },
        valid_from: 100,
        valid_to: None,
        superseded_by: None,
        templated_questions: vec!["Where did Ada go?".into()],
        occurrence: Some(InspectOccurrenceWire {
            kind: "visit".into(),
            actor: Some("Ada".into()),
            object: None,
            place: Some("London".into()),
            time: Some(InspectOccurrenceTimeWire {
                value: Some(100),
                precision: "day".into(),
                raw: Some("Monday".into()),
            }),
            reporter: None,
            role_ranges: std::iter::once(("actor".into(), vec![range])).collect(),
        }),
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
        send_frame(
            sock,
            Opcode::LinkResp,
            sid,
            &LinkResponse {
                source: 100,
                target: 200,
                kind: EdgeKindWire::Caused,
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

/// Typed-graph reads/writes: graph fetch (streamed), entity create, entity list
/// (streamed), relation traverse (streamed).
async fn dispatch_typed_ops(sock: &mut TcpStream, f: &Frame) {
    let sid = f.stream_id;
    let op = f.opcode;

    if op == Opcode::GraphFetchReq.as_u16() {
        // Two frames: node in the first, edge in the tail (EOS + cursor).
        send_stream_frame(
            sock,
            Opcode::GraphFetchResp,
            sid,
            &GraphFetchResponseFrame {
                nodes: vec![GraphNode {
                    id: id16(0x07),
                    kind: GraphNodeKindWire::Entity,
                    label: "Alice".into(),
                    type_qname: "brain:Person".into(),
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
                edges: vec![GraphEdge {
                    from_id: id16(0x07),
                    to_id: id16(0x08),
                    kind: GraphEdgeKindWire::Relation,
                    label: "brain:knows".into(),
                }],
                next_cursor: vec![0x2a, 0xff],
                is_final: true,
            },
            true,
        )
        .await;
    } else if op == Opcode::EntityCreateReq.as_u16() {
        send_frame(
            sock,
            Opcode::EntityCreateResp,
            sid,
            &EntityCreateResponse {
                entity_id: id16(0x07),
            },
        )
        .await;
    } else if op == Opcode::StatementCreateReq.as_u16() {
        send_frame(
            sock,
            Opcode::StatementCreateResp,
            sid,
            &StatementCreateResponse {
                statement_id: id16(0x20),
                auto_superseded: [0; 16],
                chain_root: id16(0x20),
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
        send_frame(
            sock,
            Opcode::SchemaUploadResp,
            sid,
            &SchemaUploadResponse {
                namespace: "people".into(),
                schema_version: 3,
                validation_errors: Vec::new(),
            },
        )
        .await;
    } else if op == Opcode::SchemaValidateReq.as_u16() {
        let request: SchemaValidateRequest =
            from_cbor_bytes(request_body(f)).expect("decode schema validation request");
        assert_eq!(request.scope, None);
        send_frame(
            sock,
            Opcode::SchemaValidateResp,
            sid,
            &SchemaValidateResponse {
                namespace: "people".into(),
                would_be_version: 4,
                validation_errors: Vec::new(),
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

/// The SPACE_LIST answer for the `acme` namespace: one space named by the
/// control-plane id a key bound by name carries, and one by a slug.
fn space_list_response() -> SpaceListResponse {
    let view = |space: &str| SpaceView {
        space: space.into(),
        created_at_unix_nanos: 1_700_000_000,
        last_active_unix_nanos: 1_700_000_001,
        memory_count: 3,
        session_count: 1,
    };
    SpaceListResponse {
        spaces: vec![view("acme:prod"), view(NAMED_KEY_SPACE)],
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
            &space_list_response(),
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
        send_frame(
            sock,
            Opcode::SessionListResp,
            f.stream_id,
            &SessionListResponse {
                space_id: SESSION_BRAIN_SPACE,
                sessions: vec![SessionView {
                    session_id: 9,
                    created_at_unix_nanos: 1,
                    last_active_unix_nanos: 2,
                    title: None,
                    memory_count: 0,
                }],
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
    let list = send(state.clone(), "GET", "/v1/sessions", None).await;
    let erase = send(state, "DELETE", "/v1/sessions/9", None).await;
    assert_eq!(provision.1["session_id"], "9", "{}", provision.1);
    assert_eq!(list.1["sessions"][0]["session_id"], "9", "{}", list.1);
    assert_eq!(erase.1["session_id"], "9", "{}", erase.1);
    vec![provision, list, erase]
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
async fn memories_session_refuses_invalid_and_foreign_ids() {
    let (addr, script) = spawn_scripted_mock(Script::default()).await;
    let state = mock_state_for(addr);
    for id in ["abc", "+42", "-1", "08", "18446744073709551616", "%FF"] {
        let path = format!("/v1/sessions/{id}");
        let (status, headers, body) = send_with_headers(state.clone(), "GET", &path, None).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{id}: {body}");
        assert_eq!(headers["content-type"], "application/problem+json");
        assert_eq!(body["code"], "request.invalid");
        assert!(
            body["detail"].as_str().unwrap().starts_with("id:"),
            "{body}"
        );
        assert_eq!(body["trace_id"], headers["x-request-id"].to_str().unwrap());
    }
    assert!(script.opcodes().is_empty());

    for id in [91, u64::MAX] {
        let path = format!("/v1/sessions/{id}");
        let (status, headers, body) = send_with_headers(state.clone(), "GET", &path, None).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{id}: {body}");
        assert_eq!(headers["content-type"], "application/problem+json");
        assert_eq!(body["code"], "resource.not_found");
        assert_eq!(body["instance"], "/v1/sessions/{id}");
        assert_eq!(body["trace_id"], headers["x-request-id"].to_str().unwrap());
        assert_eq!(
            body["detail"],
            format!("session not found: session {id} does not exist")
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
    let question = json!({"ordinal": 2, "source": "hyde", "text": "How do I enable dark mode?"});
    assert_eq!(first["memory_id"], "170");
    assert_eq!(first["session_id"], WIDE_SESSION_DECIMAL);
    assert_eq!(first.get("session_ordinal"), Some(&serde_json::Value::Null));
    assert_eq!(second["session_id"], "0");
    assert_eq!(first["score"], 4.25);
    assert_eq!(second["score"], second["fused_score"]);
    assert_eq!(first["speaker"], "Ada");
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
        assert!(!id.is_empty());
        assert_eq!(body["trace_id"], id);
        assert!(body.get("retry_after").is_none(), "{body}");
        assert_eq!(script.opcodes(), [Opcode::RecallReq.as_u16()]);
    }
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
async fn relation_list_from_side() {
    let state = mock_state().await;
    let (status, body) = send(
        state,
        "GET",
        "/v1/entities/11111111-1111-1111-1111-111111111111/relations?direction=from",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["count"], 1);
    let rels = body["relations"].as_array().expect("relations array");
    assert_eq!(rels[0]["relation_type"], "brain:knows");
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
async fn relation_list_to_side() {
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
}

#[tokio::test]
async fn memories_history_projects_order_cursor_and_truncation() {
    let (addr, script) = spawn_scripted_mock(Script::default()).await;
    let state = EdgeState::with_resolver(config(addr), Arc::new(DelegatingResolver));
    let memory_id = u128::MAX & !u128::from(u16::MAX);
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
                    "actor": "34343434-3434-3434-3434-343434343434"
                },
                {"at": cutoff + 2, "change": "linked"}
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
        assert!(!request_id.is_empty());
        assert_eq!(body["trace_id"], request_id);
        assert!(
            body["detail"].as_str().expect("detail").starts_with(field),
            "{body}"
        );
    }
    assert!(script.opcodes().is_empty());

    for id in [65_536, 131_072] {
        let path = format!("/v1/memories/{id}/history?limit=1");
        let (status, headers, body) = send_with_headers(state.clone(), "GET", &path, None).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{path}: {body}");
        assert_eq!(headers["content-type"], "application/problem+json");
        assert_eq!(body["code"], "resource.not_found");
        assert_eq!(body["instance"], "/v1/memories/{id}/history");
        assert!(body.get("data").is_none());
        assert!(body.get("meta").is_none());
        let request_id = headers["x-request-id"].to_str().expect("request ID");
        assert!(!request_id.is_empty());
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
    assert!(!request_id.is_empty());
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
async fn memories_related_projects_exact_counts_and_continuations() {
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
    let items = entity["items"].as_array().expect("entity items");
    assert_eq!(items.len(), 2);
    for (item, via) in items.iter().zip([
        "12121212-1212-1212-1212-121212121212",
        "34343434-3434-3434-3434-343434343434",
    ]) {
        assert_eq!(
            item["memory_id"],
            (MAX_LIFECYCLE_TEST_MEMORY_ID - (1 << 16)).to_string()
        );
        assert_eq!(item["space_id"], "support-bot");
        assert_eq!(item["via"], via);
        assert_eq!(item["session_id"], WIDE_SESSION_DECIMAL);
        assert_eq!(item["session_ordinal"], 4);
    }
    assert_eq!(entity["next_cursor"], "cafe");
    assert_eq!(groups[1]["group"], "same_exchange");
    assert_eq!(groups[1]["count"], 2);
    assert_eq!(groups[1]["next_cursor"], "01ff");
    assert_eq!(
        groups[1]["items"][0]["memory_id"],
        (7_u128 << 16).to_string()
    );
    assert!(groups[1]["items"][0].get("via").is_none());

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
async fn memories_list_forwards_filters_and_projects_partial_page() {
    let (addr, script) = spawn_scripted_mock(Script::default()).await;
    let state = EdgeState::with_resolver(config(addr), Arc::new(DelegatingResolver));
    let uri = format!(
        "/v1/memories?q=%20Grace%2B%20&kinds=semantic%2Cepisodic&state=superseded&pipeline=processing&speaker=Grace+Hopper&entity=12121212-1212-1212-1212-121212121212&session=7&ids=1,{}&created_from=3&created_to=10&sort=created&dir=asc&cursor=0102&limit=100",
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
            created_from: Some(3),
            created_to: Some(10),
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
                    "created_at_unix_nanos": 10,
                    "occurred_at_unix_nanos": 8,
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
        ("created_from=2&created_to=1", "created_to"),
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
    assert!(script.opcodes().is_empty());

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

    let mut stale = invalid_argument("stale_cursor: filters changed between pages");
    stale.details = Some(ErrorDetails {
        field: Some("cursor".into()),
        expected: None,
        actual: None,
        lifecycle_reason: None,
    });
    let (addr, script) = spawn_scripted_mock(Script::refusing(&stale)).await;
    let (status, headers, body) = send_with_headers(
        mock_state_for(addr),
        "GET",
        "/v1/memories?q=changed&cursor=2aff",
        None,
    )
    .await;
    assert_list_invalid(status, &headers, &body);
    assert_eq!(body["detail"], stale.message);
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
    assert!(!id.is_empty());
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
    assert_eq!(body["occurred_at"], 8);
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
            "settled": true,
            "stages": [
                {"stage":"extraction","state":"failed","cause":"permanent_provider_failure","attempt":2,"at":12},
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
    assert_eq!(statement["state"], "current");
    assert_eq!(statement["templated_questions"][0], "Where did Ada go?");
    assert_eq!(statement["occurrence"]["time"]["raw"], "Monday");
    assert_eq!(
        statement["occurrence"]["role_ranges"]["actor"][0]["end"],
        10
    );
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
    assert_eq!(body["sections"]["relations"]["items"][0]["valid_to"], 150);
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
async fn graph_fetch_flattens_nodes_and_edges() {
    // Two frames: a node in the first, an edge in the tail (EOS + cursor).
    let state = mock_state().await;
    let (status, body) = send(state, "GET", "/v1/graph?limit=10", None).await;
    assert_eq!(status, StatusCode::OK);
    let nodes = body["nodes"].as_array().expect("nodes array");
    assert_eq!(nodes.len(), 1);
    assert_eq!(nodes[0]["kind"], "entity");
    assert_eq!(nodes[0]["id"], "07070707-0707-0707-0707-070707070707");
    let edges = body["edges"].as_array().expect("edges array");
    assert_eq!(edges.len(), 1);
    assert_eq!(edges[0]["kind"], "relation");
    assert_eq!(edges[0]["label"], "brain:knows");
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
async fn entity_traverse_flattens_paths() {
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
    assert_eq!(steps[0]["relation_type"], "brain:knows");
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
    assert_eq!(body["tombstone_reason"], "none");
}

#[tokio::test]
async fn relation_get_returns_detail() {
    let state = mock_state().await;
    let (status, body) = send(
        state,
        "GET",
        "/v1/relations/10101010-1010-1010-1010-101010101010",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["relation_type"], "brain:knows");
    assert_eq!(body["from_entity"], "11111111-1111-1111-1111-111111111111");
    assert_eq!(body["to_entity"], "12121212-1212-1212-1212-121212121212");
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
async fn delegated_encode_requires_subject_before_forwarding() {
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

/// A subject named in the request body is not a subject. The resolver's
/// identity replaces `act_as` wholesale, so the body's claim never reaches
/// Brain — and because the edge's own JSON shapes have no `act_as` field, it
/// is not even deserialized.
#[tokio::test]
async fn a_body_supplied_subject_is_discarded() {
    let (status, _body, seen) = encode_with_headers(
        r#"{"text":"a memory","subject":"victim","act_as":{"namespace":"victim-ns","space":"victim-space","subject":"victim","grant":4294967295}}"#,
        &[("x-brain-subject", "end-user-42")],
    )
    .await;

    assert_eq!(status, StatusCode::OK);
    let act_as = seen
        .first()
        .expect("one encode")
        .act_as
        .clone()
        .expect("the delegated identity");
    assert_eq!(
        act_as.subject, "end-user-42",
        "the body's subject must not displace the header's"
    );
    assert_eq!(
        act_as.namespace, "acme",
        "the forged namespace must not survive"
    );
    assert_eq!(act_as.grant, 0, "the forged grant must not survive");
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
            options[0].client_request_id.as_ref().map(|id| id.as_str()),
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
        assert!(handle.opcodes().is_empty());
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
        options[0].client_request_id.as_ref().map(|id| id.as_str()),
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
        "speaker": "Grace",
        "session": WIDE_SESSION_DECIMAL,
        "occurred_at_unix_nanos": u64::MAX,
        "client_request_id": source,
    });
    let minimal = json!({"text": "replacement"});
    for (body, session, speaker, occurred, request_id) in [
        (
            explicit,
            WIDE_SESSION_ID,
            Some("Grace"),
            Some(u64::MAX),
            Some(source.as_str()),
        ),
        (minimal, 0, None, None, None),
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
        assert_eq!(request.speaker.as_deref(), speaker);
        assert_eq!(request.session_id, session);
        assert_eq!(request.occurred_at_unix_nanos, occurred);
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
            options[0].client_request_id.as_ref().map(|id| id.as_str()),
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
    assert!(handle.opcodes().is_empty());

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
        assert!(handle.opcodes().is_empty());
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
    assert!(handle.opcodes().is_empty());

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
        assert!(handle.opcodes().is_empty());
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

const RELATION_PROPERTIES_BODY: &str = r#"{"relation_type":"brain:knows","from_entity":"11111111-1111-1111-1111-111111111111","to_entity":"12121212-1212-1212-1212-121212121212","properties":"0a0b"}"#;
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
async fn relation_properties_space_refusal_uses_the_engine_code() {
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
            let properties = if opcode == Opcode::RelationCreateReq {
                sent::<RelationCreateRequest>(&handle, opcode).properties_blob
            } else {
                sent::<RelationSupersedeRequest>(&handle, opcode)
                    .new_relation
                    .properties_blob
            };
            assert_eq!(properties, vec![0x0a, 0x0b], "{path}");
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
    if status != StatusCode::UNPROCESSABLE_ENTITY {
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
    assert_eq!(native.api_key, "fixture-key");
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

#[tokio::test]
async fn put_without_model_uses_provider_default() {
    assert_credential_registered(
        r#"{"provider":" OpenAI ","api_key":"fixture-key"}"#,
        brain_edge::config::ProviderDefaultModels::default(),
        "openai",
        "gpt-4o-mini",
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
async fn passthrough_encode_preserves_optional_speaker() {
    for (body, expected) in [
        (r#"{"text":"remember this","speaker":"Ada"}"#, Some("Ada")),
        (r#"{"text":"remember this"}"#, None),
    ] {
        let (status, _, requests) =
            encode_with_headers(body, &[("x-brain-subject", "end-user-42")]).await;
        assert_eq!(status, StatusCode::OK);
        let [request] = requests.as_slice() else {
            panic!("expected one ENCODE");
        };
        assert_eq!(request.speaker.as_deref(), expected);
        assert_eq!(request.text, "remember this");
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
            "kind": "semantic", "created_at_unix_nanos": 1_700_000_000, "auto_edges_added": 2,
            "lsn": "1", "space_id": "11000000-0000-0000-0000-00000000002a", "session_id": "17",
            "edges_out_count": 2, "embedding_model_fp": "42424242424242424242424242424242",
            "pending_stages": ["extractor"], "has_active_schema": true,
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
    assert_eq!(body["claims"], json!([]));
    assert!(body.get("claims_next_cursor").is_none(), "{body}");
    assert_eq!(body["evidence_complete"], true);
    assert_eq!(body["is_final"], true);
    assert_eq!(body["cumulative_count"], 2);
    assert_eq!(body["estimated_remaining"], 0);
    assert_eq!(body["trace"]["total_latency_ms"], 1.5);
    assert_eq!(
        body["trace"]["occurrence"],
        json!({"seeds": 2, "admissions": 1, "visited": 9, "cap": "peers"})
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
    // The hit lives in a space that is not the request's own and that no
    // name Brain lists derives, so its space is unnamed rather than Brain's
    // storage id.
    assert_eq!(
        body["memories"][0],
        json!({
            "memory_id": "170", "text": "first hit", "speaker": "Ada", "similarity_score": 0.0,
            "confidence": 0.8, "salience_now": 0.5, "kind": "semantic", "score": 4.25,
            "lifecycle": {"state": "current"}, "pipeline": {"state": "settled"},
            "counts": {"state": "unknown", "reason": "unavailable"}, "session_ordinal": null,
            "matched_question": {"ordinal": 2, "source": "hyde", "text": "How do I enable dark mode?"},
            "space_id": null, "session_id": WIDE_SESSION_DECIMAL,
            "created_at_unix_nanos": 1,
            "edges": null, "contributing_retrievers": ["statement"], "fused_score": 0.0635,
            "matched_statements": [
                {"text": "Settings uses dark mode", "subject": "Settings", "event_at_unix_nanos": 1_000_000_001_u64},
                {"text": "Dark mode reduces glare", "subject": "Dark mode", "event_at_unix_nanos": null}
            ],
            "exchange": [{
                "memory_id": "170", "text": "first hit", "occurred_at_unix_nanos": null,
                "created_at_unix_nanos": 1, "speaker": "Ada", "matched": true
            }],
            "rerank_score": 4.25, "salience_initial": 0.5,
            "lsn": "1", "flags": 0, "consolidated_at_unix_nanos": null,
            "occurred_at_unix_nanos": null, "edges_out_count": 0, "edges_in_count": 0
        })
    );
    assert_eq!(body["memories"][1]["matched_statements"], json!([]));
    assert_eq!(body["memories"][1]["speaker"], json!(null));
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
            "memory_id": "170", "text": null, "occurred_at_unix_nanos": null,
            "created_at_unix_nanos": 1, "speaker": "Ada", "matched": true
        }])
    );
}

fn sample_recall_trace() -> brain_db_sdk::wire::types::RecallTrace {
    serde_json::from_value(json!({
        "occurrence": {"seeds": 2, "admissions": 1, "visited": 9, "cap": "peers"},
        "diagnostics": {"lexical_terms":["kettl"],"scorer_promotions":[{"scorer":"claim:lexical","memory_ids":[170]}],"scores":[{"memory_id":170,"before_weight":0.5,"after_weight":0.25,"rank_before_diversity":0,"rank_after_diversity":1}],"graph_seed_ids":[170],"graph_peer_ids":[170],"graph_truncations":1},
        "retrievers": [], "space_reads": [],
        "filter_chain": {
            "before": 2, "after_type": 2, "after_temporal": 2, "after_confidence": 2,
            "after_tombstone": 2, "after_supersession": 2, "after_as_of": 2, "after_limit": 2,
            "dropped_by_type": [], "dropped_by_temporal": [], "dropped_by_confidence": [],
            "dropped_by_tombstone": [], "dropped_by_supersession": [],
            "dropped_by_as_of": [], "dropped_by_limit": []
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
        "embed": {"cue_latency_ms": 1.25, "query_latency_ms": 0.0, "query_reused_cue": true}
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

const SPACE_STATUS_COUNTS: [(&str, u64); 9] = [
    ("extraction_pending", 1),
    ("entity_resolution_pending", 2),
    ("statement_indexing_pending", 3),
    ("lexical_publication_pending", 4),
    ("statement_vectors_queued", 5),
    ("statement_vectors_in_flight", 6),
    ("auto_edges_pending", 7),
    ("temporal_edges_pending", 8),
    ("failed_writes", 0),
];

fn settlement_snapshot() -> brain_db_sdk::wire::types::SpaceStatusResponse {
    brain_db_sdk::wire::types::SpaceStatusResponse {
        accepted_write_lsn: u64::MAX,
        settled_through_lsn: JOURNAL_START,
        settled: false,
        extraction_pending: 1,
        entity_resolution_pending: 2,
        statement_indexing_pending: 3,
        lexical_publication_pending: 4,
        statement_vectors_queued: 5,
        statement_vectors_in_flight: 6,
        auto_edges_pending: 7,
        temporal_edges_pending: 8,
        failed_writes: 0,
        first_failure: None,
        latest_failure: None,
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

    let response = brain_edge::app::router(state)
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
    assert_eq!(json["accepted_write_lsn"], u64::MAX.to_string());
    assert_eq!(json["settled_through_lsn"], JOURNAL_START.to_string());
    for (field, expected) in SPACE_STATUS_COUNTS {
        assert_eq!(json[field].as_u64(), Some(expected), "{field}");
    }
    for field in ["first_failure", "latest_failure"] {
        assert_eq!(json.get(field), Some(&serde_json::Value::Null), "{field}");
    }
    assert_eq!(json["receipt"]["op"], "space_status");
    assert_eq!(
        json["receipt"]["server_request_id"],
        headers["brain-server-request-id"]
            .to_str()
            .expect("request ID")
    );

    assert_eq!(script.opcodes(), [Opcode::SpaceStatusReq.as_u16()]);
    let frame = &script.frames()[0];
    let request: brain_db_sdk::wire::types::SpaceStatusRequest =
        from_cbor_bytes(request_body(frame)).expect("status request");
    let actor = request.act_as.expect("delegated actor");
    assert_eq!(actor.namespace, "acme");
    assert_eq!(actor.space, NAMED_KEY_SPACE);
    assert_eq!(actor.subject, "");
    assert_eq!(actor.grant, 0);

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
        let state = EdgeState::with_resolver(config(addr), Arc::new(SluggedResolver));
        let (status, body) = send(state, "GET", "/v1/spaces/notes/status", None).await;

        assert_eq!(status, StatusCode::OK, "{stage_name}/{cause_name}: {body}");
        for field in ["first_failure", "latest_failure"] {
            assert_eq!(body[field]["stage"], stage_name, "{field}");
            assert_eq!(body[field]["cause"], cause_name, "{field} for {stage_name}");
        }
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
); 8] {
    use brain_db_sdk::wire::types::{
        EventType, LaggedEvent, LifecycleEvent, LifecycleFailureCause, LifecycleObligation,
        LifecycleStage, LifecycleState, RestoredEvent, SubscriptionJournalEvent, SupersededEvent,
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
            EventType::Lifecycle,
            lifecycle(JOURNAL_START + 9, LifecycleState::Settled),
            FLAG_EOS,
        ),
    ]
}

async fn reply_to_settlement_feed(sock: &mut TcpStream, request: &Frame, feed: SettlementFeed) {
    use brain_db_sdk::wire::types::{SubscriptionEvent, UnsubscribeRequest, UnsubscribeResponse};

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

    for (event_type, journal, flags) in settlement_journal_frames() {
        let event = SubscriptionEvent {
            event_type,
            memory_id: None,
            session_id: 0,
            text: String::new(),
            kind: MemoryKindWire::Episodic,
            salience: 0.0,
            timestamp_unix_nanos: 0,
            lsn: 0,
            graph_payload: None,
            edge_payload: None,
            stage_kind: None,
            stage_outcome: None,
            stage_payload: None,
            journal: Some(Box::new(journal)),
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

#[tokio::test]
async fn memories_subscribe_projects_and_resumes_lifecycle_events() {
    tokio::time::timeout(Duration::from_secs(5), async {
        let (mut body, script) = open_settlement_feed(SettlementFeed::Finite).await;
        let (name, id, data) = next_settlement_sse(&mut body)
            .await
            .expect("opening receipt");
        assert_eq!((name.as_str(), id), ("receipt", None));
        assert_eq!(data["receipt"]["op"], "subscribe");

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
        for (position, name, data) in [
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
            (
                JOURNAL_START + 9,
                "lifecycle",
                lifecycle(JOURNAL_START + 9, json!({"state": "settled"})),
            ),
        ] {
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
