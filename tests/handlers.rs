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
    ErrorResponse, EvidenceRefWire, ForgetResponse, GenericRelationIdentity, GenericRelationSlot,
    GenericRelationView, GetCapabilitiesResponse, GraphEdge, GraphEdgeKindWire,
    GraphFetchResponseFrame, GraphNode, GraphNodeKindWire, HelloPayload, InferenceKind,
    InferenceStep, LinkResponse, MatchedStatement, MemoryEdgeWire, MemoryInspectRequest,
    MemoryInspectResponse, MemoryKindWire, MemoryListItem, MemoryListResponseFrame, MemoryResult,
    Modality, OpenRelationLabel, PingRequest, PlanResponseFrame, PlanStatus, PlanStep, Polarity,
    PongResponse, ReasonResponseFrame, ReasonStatus, RecallRequest, RecallResponseFrame,
    Recurrence, RelationCreateRequest, RelationGetResponse, RelationIdentity,
    RelationListFromResponseFrame, RelationListToResponseFrame, RelationSupersedeRequest,
    RelationTraverseResponseFrame, RelationView, ResolutionOutcomeWire, RetrieverNameWire,
    SchemaGetResponse, SchemaRederivationState, SchemaRederivationStatus, SchemaReplaceRequest,
    SchemaReplaceResponse, SchemaScope, SchemaUploadRequest, SchemaUploadResponse,
    SchemaValidateRequest, SchemaValidateResponse, SchemaValidationErrorWire, ServerFeatures,
    SessionCreateResponse, SessionDeleteResponse, SessionListResponse, SessionView, SourceContext,
    SpaceCreateResponse, SpaceDeleteResponse, SpaceListResponse, SpacePermissions, SpaceView,
    StatementCreateRequest, StatementCreateResponse, StatementGetResponse, StatementKindWire,
    StatementListResponseFrame, StatementObjectWire, StatementValueWire, StatementView, TimePoint,
    TimePrecision, TransitionKind, TraversalPathWire, TraversalStepWire, TypedRelationIdentity,
    TypedRelationView, UnlinkResponse, WelcomePayload, Zone,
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
const DERIVATION_GENERATION: u64 = 9_007_199_254_740_993;
const ASSERTION_INGESTED_AT: u64 = 9_007_199_254_740_995;
const SCHEMA_GENERATION: [u8; 32] = [0xab; 32];
const ASSERTION_UTTERANCE: &str = "Checked 5 racks Tuesday; rechecked 2 racks Thursday.";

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

fn declared_relation_identity() -> TypedRelationIdentity {
    TypedRelationIdentity {
        relation_id: seeded_wire_id(0x10),
        relation_type: "tenant:knows".into(),
        assertion_id: None,
        open_label: None,
    }
}

fn open_relation_identity() -> TypedRelationIdentity {
    TypedRelationIdentity {
        relation_id: seeded_wire_id(0x2f),
        relation_type: "brain:related_to".into(),
        assertion_id: None,
        open_label: Some(OpenRelationLabel {
            text: "worked alongside".into(),
            definition: "collaborated with on assigned work".into(),
        }),
    }
}

fn generic_relation_identity() -> GenericRelationIdentity {
    GenericRelationIdentity {
        assertion_id: AssertionId {
            memory_id: INSPECT_MEMORY_ID,
            generation: DERIVATION_GENERATION,
            ordinal: 1,
        },
        ordinal: 0,
        slot: GenericRelationSlot::Participant,
        base_form: "work alongside".into(),
        definition: "collaborate with on assigned work".into(),
        lang: "en".into(),
    }
}

fn sample_relation_view() -> RelationView {
    RelationView::Typed(TypedRelationView {
        identity: declared_relation_identity(),
        chain_root: seeded_wire_id(0x10),
        from_entity: seeded_wire_id(0x11),
        to_entity: seeded_wire_id(0x12),
        polarity: Polarity::Negative,
        modality: Modality::Scheduled,
        recurrence: Recurrence::Single,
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
    })
}

fn sample_memory_result(tag: u8, text: &str) -> MemoryResult {
    MemoryResult {
        speaker: None,
        memory_id: u128::from(tag),
        text: text.into(),
        similarity_score: 0.9,
        confidence: 0.8,
        salience: 0.5,
        kind: MemoryKindWire::Semantic,
        space_id: [tag; 16],
        session_id: 0,
        ingested_at: 1,
        last_accessed_at_unix_nanos: 1,
        edges: None,
        contributing_retrievers: vec![],
        matched_statements: vec![],
        exchange: vec![brain_db_sdk::wire::types::ExchangeMember {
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
        access_count: 0,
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
        identity: RelationIdentity::Typed(open_relation_identity()),
        from: seeded_wire_id(0x31),
        to: seeded_wire_id(0x32),
        polarity: Polarity::Positive,
        modality: Modality::Actual,
        recurrence: Recurrence::Recurring,
        depth: 1,
    }
}

fn sample_memory_list_item(tag: u8) -> MemoryListItem {
    MemoryListItem {
        memory_id: u128::from_be_bytes(seeded_wire_id(tag)),
        space_id: [0; 16],
        session_id: 0,
        text: "row".into(),
        kind: 1,
        state: 0,
        ingested_at: 10,
        created_at: (tag == 0xc1).then_some(SOURCE_MINUTE),
        last_accessed_at_unix_nanos: 11,
        salience: 0.5,
        access_count: 2,
        source_request_id: [0; 16],
        statement_count: 1,
        entity_count: 2,
        relation_count: 3,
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

/// What the mock Brain was actually asked to recall.
///
/// The edge forwards `max_results` verbatim and applies no ceiling of its own,
/// so the only way to hold that forwarding is to read the request the engine
/// received rather than the answer it gave — a mock's canned reply is the same
/// whatever was asked.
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
    subscription: Option<SettlementFeed>,
    credential: Option<brain_db_sdk::wire::types::LlmCredentialView>,
    verification: Option<brain_db_sdk::wire::types::VerifyOutcome>,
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
        } else if f.opcode == Opcode::SpaceStatusReq.as_u16() {
            let payload = answered_payload(
                f.opcode,
                f.stream_id,
                ReceiptOutcome::Ok,
                &to_cbor_bytes(&settlement_snapshot()),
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
        speaker: Some("Ada".into()),
        similarity_score: 0.0,
        fused_score: 0.0635,
        rerank_score: Some(4.25),
        contributing_retrievers: vec![RetrieverNameWire::Statement],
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
            created_at: None,
            promoted_assertion: None,
            ingested_at: 1,
            speaker: Some("Ada".into()),
            matched: true,
        }],
        ..sample_memory_result(0xAA, "first hit")
    }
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
        AssertionFillerView, AssertionValueView, Citation, QuantityRefView, QuantitySpans,
        QuantityUnit, QuantityValue, QuantityView, Span, StructuralSlot,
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
            approximate: false,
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
        label: None,
        question: None,
        purpose: None,
    }
}

fn asserted_event_row(
    event: brain_db_sdk::wire::types::PromotedAssertion,
) -> brain_db_sdk::wire::types::AssertionInspectRow {
    use brain_db_sdk::wire::types::{
        AssertionFallbackView, AssertionFillerView, AssertionId, AssertionKind, AssertionLinkView,
        AssertionPredicateView, AssertionTimeBound, AssertionTimeExplanation, AssertionTimeView,
        AssertionValueView, AttributionView, Citation, LinkKind, PredicateResolution, Recurrence,
        Span, StructuralSlot,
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
        predicate: AssertionPredicateView {
            base_form: base_form.into(),
            definition: definition.into(),
            text: Some(ASSERTION_UTTERANCE[start as usize..predicate_end as usize].into()),
            span: Some(Span {
                start,
                end: predicate_end,
            }),
            lang: "en".into(),
            resolution: PredicateResolution::Open,
        },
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
                    }),
                    anchor: time.anchor,
                })),
                citation: Citation::Span(time_span),
                schema_role: None,
                label: None,
                question: None,
                purpose: None,
            },
        ],
        polarity: Polarity::Positive,
        modality: Modality::Actual,
        recurrence: Recurrence::Single,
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

fn traced_assertions(
    memory_id: u128,
    empty: bool,
    request: &MemoryInspectRequest,
) -> brain_db_sdk::wire::types::AssertionInspectView {
    use brain_db_sdk::wire::types::{
        AdmissionDiagnostic, AdmissionDiagnosticKind, AdmissionDisposition, AdmissionReason,
        AdmitReceiptRowView, AdmitReceiptView, AssertionInspectView, ComposeDisposition,
        ComposeReason, ComposeReceiptRowView, ComposeReceiptView, ComposeRefusal, DetectFailure,
        DetectReceiptView, InspectPage, InspectReceiptView,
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
        compose: ComposeReceiptView::Completed {
            used: empty_inspect_page(),
            unused: empty_inspect_page(),
            outcomes: InspectPage::new(
                (0..returned)
                    .map(|ordinal| ComposeReceiptRowView {
                        ordinal,
                        outcome: if ordinal == 2 {
                            ComposeDisposition::Rejected(ComposeRefusal {
                                reason: ComposeReason::InvalidEdtf,
                                path: "facts[1].time.value".parse().unwrap(),
                            })
                        } else {
                            ComposeDisposition::Decoded
                        },
                    })
                    .collect(),
                total,
                (!empty).then_some(InspectCursor::new([2; 52])),
            )
            .expect("valid compose outcomes"),
        },
        admit: AdmitReceiptView::Completed {
            outcomes: InspectPage::new(
                (0..returned)
                    .map(|ordinal| AdmitReceiptRowView {
                        ordinal,
                        disposition: if ordinal == 2 {
                            AdmissionDisposition::Dropped(AdmissionReason::ComposeRejected(
                                ComposeReason::InvalidEdtf,
                            ))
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
                        if ordinal < 2 {
                            AdmissionDiagnostic::new(
                                2,
                                AdmissionDiagnosticKind::StringifiedFieldRepaired,
                                Some("facts[1].time".parse().unwrap()),
                            )
                        } else {
                            AdmissionDiagnostic::new(
                                ordinal,
                                AdmissionDiagnosticKind::UnresolvedTimeAnchor,
                                None,
                            )
                        }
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
        memory_id: INSPECT_MEMORY_ID,
        text: ASSERTION_UTTERANCE.into(),
        created_at: Some(SOURCE_MINUTE),
        ingested_at: ASSERTION_INGESTED_AT,
        promoted_assertion: Some(assertion.clone()),
        exchange: vec![
            ExchangeMember {
                memory_id: INSPECT_MEMORY_ID,
                text: ASSERTION_UTTERANCE.into(),
                created_at: Some(SOURCE_MINUTE),
                promoted_assertion: Some(assertion),
                ingested_at: ASSERTION_INGESTED_AT,
                speaker: None,
                matched: true,
            },
            ExchangeMember {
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
        memory_id: UNRESOLVED_MEMORY_ID,
        promoted_assertion: Some(assertion.clone()),
        exchange: vec![brain_db_sdk::wire::types::ExchangeMember {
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
                pending_stages: vec![brain_db_sdk::wire::types::StageKind::Extractor],
                has_active_schema: true,
                trace,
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
            evidence_complete: true,
            // Brain's ranking order: the first hit was found by the
            // statement lane only, so its semantic cosine is 0 while its
            // fused score leads.
            memories: vec![first_hit, second_hit],
            is_final: true,
            cumulative_count: 2,
            estimated_remaining: Some(0),
            trace: request.trace.then(|| Box::new(sample_recall_trace())),
        },
    )
    .await;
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
                    RelationView::Generic(GenericRelationView {
                        identity: generic_relation_identity(),
                        from_entity: seeded_wire_id(0x11),
                        to_entity: seeded_wire_id(0x12),
                        polarity: Polarity::Positive,
                        modality: Modality::Actual,
                        recurrence: Recurrence::Recurring,
                    }),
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

/// Memory-verb ops beyond encode/recall: list (streamed), forget, inspect.
async fn dispatch_memory_ops(sock: &mut TcpStream, f: &Frame) {
    let sid = f.stream_id;
    let op = f.opcode;

    if op == Opcode::MemoryListReq.as_u16() {
        // Two frames: the first non-final, the tail EOS-final with a cursor.
        send_stream_frame(
            sock,
            Opcode::MemoryListResp,
            sid,
            &MemoryListResponseFrame {
                items: vec![sample_memory_list_item(0xC1)],
                next_cursor: Vec::new(),
                cumulative_count: 1,
                is_final: false,
            },
            false,
        )
        .await;
        send_stream_frame(
            sock,
            Opcode::MemoryListResp,
            sid,
            &MemoryListResponseFrame {
                items: vec![sample_memory_list_item(0xC2)],
                next_cursor: vec![0x2a, 0xff],
                cumulative_count: 2,
                is_final: true,
            },
            true,
        )
        .await;
    } else if op == Opcode::ForgetReq.as_u16() {
        send_frame(
            sock,
            Opcode::ForgetResp,
            sid,
            &ForgetResponse {
                memory_id: 12345,
                was_already_forgotten: false,
                edges_removed: 3,
            },
        )
        .await;
    } else if op == Opcode::MemoryInspectReq.as_u16() {
        dispatch_memory_inspect(sock, f).await;
    } else {
        dispatch_reasoning_ops(sock, f).await;
    }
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
                }),
                retry_after_ms: None,
            }
        })
}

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

    let has_assertions = matches!(
        request.memory_id,
        INSPECT_MEMORY_ID | EMPTY_INSPECT_MEMORY_ID | CAPPED_INSPECT_MEMORY_ID
    );
    let source_context = has_assertions.then(inspection_source);
    let assertion_inspect = (request.trace && has_assertions).then(|| {
        traced_assertions(
            request.memory_id,
            request.memory_id == EMPTY_INSPECT_MEMORY_ID,
            &request,
        )
    });
    send_frame(
        sock,
        Opcode::MemoryInspectResp,
        f.stream_id,
        &MemoryInspectResponse {
            memory_id: if has_assertions {
                request.memory_id
            } else {
                u128::from_be_bytes(seeded_wire_id(0x2a))
            },
            text: if has_assertions {
                ASSERTION_UTTERANCE
            } else {
                "remembered text"
            }
            .into(),
            artifact: EncodeStageArtifact {
                vector: vec![0.1, 0.2, 0.3],
                record: has_assertions.then(|| brain_db_sdk::wire::types::EncodeStageRecord {
                    memory_id: request.memory_id,
                    kind: 1,
                    salience: 0.5,
                    ingested_at: ASSERTION_INGESTED_AT,
                    created_at: Some(SOURCE_MINUTE),
                    vector_dim: 3,
                    text_len: u32::try_from(ASSERTION_UTTERANCE.len()).expect("bounded fixture"),
                    lsn: 2,
                }),
                keyword_fields: Vec::new(),
                graph: None,
                receipt: None,
            },
            // Both directions, and one edge with an annotation: the read side
            // of `POST /v1/links`, which had no HTTP reader at all until
            // MEMORY_INSPECT started returning it.
            edges: vec![
                MemoryEdgeWire {
                    kind: EdgeKindWire::Caused,
                    direction: EdgeDirectionWire::Outgoing,
                    peer: 77,
                    weight: 0.5,
                    created_at_unix_nanos: 1_000,
                    annotation: Some("manually asserted".into()),
                },
                MemoryEdgeWire {
                    kind: EdgeKindWire::Supports,
                    direction: EdgeDirectionWire::Incoming,
                    peer: 78,
                    weight: 0.25,
                    created_at_unix_nanos: 1_001,
                    annotation: None,
                },
            ],
            // A whole view: the total matches what the frame carries, so the
            // route has nothing to flag as cut.
            edge_total_count: Some(2),
            edges_truncated: false,
            source_context,
            assertion_inspect,
            diagnostics: None,
        },
    )
    .await;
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
            edges: vec![
                GraphEdge {
                    from_id: seeded_wire_id(0x07),
                    to_id: seeded_wire_id(0x08),
                    kind: GraphEdgeKindWire::Relation,
                    label: "tenant:knows".into(),
                    relation: Some(RelationIdentity::Typed(declared_relation_identity())),
                    polarity: Some(Polarity::Positive),
                    modality: Some(Modality::Permitted),
                    recurrence: Some(Recurrence::Single),
                },
                GraphEdge {
                    from_id: seeded_wire_id(0x07),
                    to_id: seeded_wire_id(0x08),
                    kind: GraphEdgeKindWire::Relation,
                    label: "brain:related_to".into(),
                    relation: Some(RelationIdentity::Typed(open_relation_identity())),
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
                counts: brain_db_sdk::wire::types::Known::Unknown {
                    reason: brain_db_sdk::wire::types::UnknownReason::Rebuilding,
                },
                stored_bytes: brain_db_sdk::wire::types::Known::Unknown {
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
            }
        }
    }
}

/// Every session response from `state`, as `(status, body)`, in the order
/// provision, list, erase.
async fn session_responses(state: EdgeState) -> Vec<(StatusCode, serde_json::Value)> {
    vec![
        send(
            state.clone(),
            "POST",
            "/v1/sessions",
            Some(r#"{"session_id":9}"#),
        )
        .await,
        send(state.clone(), "GET", "/v1/sessions", None).await,
        send(state, "DELETE", "/v1/sessions/9", None).await,
    ]
}

#[tokio::test]
async fn session_mutations_use_fresh_native_request_identity() {
    let state = mock_state().await;
    for (method, path, body, expected) in [
        (
            "POST",
            "/v1/sessions",
            r#"{"session_id":9}"#,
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

    for (method, path, request, op) in [
        ("POST", "/v1/recall", Some(RECALL_BODY), "recall"),
        ("GET", "/v1/memories", None, "memory_list"),
    ] {
        let (status, headers, body) =
            send_with_headers(mock_state().await, method, path, request).await;
        assert_eq!(status, StatusCode::OK, "{path}: {body}");
        let id = headers["brain-server-request-id"].to_str().unwrap();
        assert_eq!(id.len(), 32);
        assert_eq!(body["receipt"]["server_request_id"], id);
        assert_eq!(body["receipt"]["op"], op);
        assert_eq!(body["receipt"]["outcome"], json!({"kind": "ok"}));
    }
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

/// The edge forwards the caller's `max_results` verbatim and applies no
/// ceiling of its own.
///
/// What the engine then does with it is the engine's business; what this holds
/// is that the number arrives unaltered, so a short answer is never the edge's
/// doing.
#[tokio::test]
async fn recall_forwards_max_results_verbatim() {
    let (status, sent) = recall_sent(r#"{"query":"dark mode","max_results":25}"#).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(sent.len(), 1, "exactly one recall reached Brain");
    assert_eq!(
        sent[0].max_results, 25,
        "the caller asked for 25 and the edge must pass 25, not a bound of its own",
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
async fn relation_list_from_preserves_declared_and_assertion_projected_edges() {
    let state = mock_state().await;
    let (status, body) = send(
        state,
        "GET",
        "/v1/entities/11111111-1111-1111-1111-111111111111/relations?direction=from",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["count"], 2);
    let rels = body["relations"].as_array().expect("relations array");
    assert_eq!(
        rels[0]["label"],
        json!({"typed": {"relation_type": "tenant:knows"}})
    );
    assert_eq!(
        rels[1]["label"],
        json!({"generic": {
            "slot": "participant",
            "base_form": "work alongside",
            "definition": "collaborate with on assigned work",
            "lang": "en"
        }})
    );
    assert_eq!(
        rels[1]["assertion_id"],
        json!({
            "memory_id": INSPECT_MEMORY_ID.to_string(),
            "generation": DERIVATION_GENERATION.to_string(),
            "ordinal": 1
        })
    );
    assert_eq!(rels[1]["ordinal"], 0);
    assert_eq!(rels[1]["recurrence"], "recurring");
    assert!(rels[1].get("relation_id").is_none());
    assert!(rels[1].get("chain_root").is_none());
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
async fn memory_http_contract_list_preserves_both_clocks_across_frames() {
    // Two streamed frames; the client flattens both items and the tail cursor
    // is surfaced as hex.
    let state = mock_state().await;
    let (status, body) = send(state, "GET", "/v1/memories?limit=2", None).await;
    assert_eq!(status, StatusCode::OK);
    let items = body["items"].as_array().expect("items array");
    assert_eq!(items.len(), 2);
    assert_eq!(items[0]["relation_count"], 3);
    assert_eq!(body["next_cursor"], "2aff");
    assert_eq!(body["cumulative_count"], 2);
    assert_eq!(body["is_final"], true);
    for (row, tag) in items.iter().zip([0xc1, 0xc2]) {
        let mut expected = json!({
                "memory_id": u128::from_be_bytes([tag; 16]).to_string(),
                "space_id": "11000000-0000-0000-0000-00000000002a",
                "session_id": 0, "text": "row", "kind": "semantic", "state": "active",
                "ingested_at": "10",
                "last_accessed_at_unix_nanos": 11, "salience": 0.5, "access_count": 2,
                "source_request_id": "00000000000000000000000000000000",
                "statement_count": 1, "entity_count": 2, "relation_count": 3
        });
        if tag == 0xc1 {
            expected["created_at"] = source_minute_json();
        }
        assert_eq!(*row, expected);
    }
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
async fn memory_inspect_returns_artifact_bundle() {
    let state = mock_state().await;
    let (status, body) = send(state, "GET", "/v1/memories/42/inspect", None).await;
    assert_eq!(status, StatusCode::OK);
    // No `found` in the body: a 200 IS the "found" answer, and an absent
    // memory never reaches this shape — it is a 404 from the error frame.
    assert!(body.get("found").is_none(), "{body}");
    assert_eq!(body["text"], "remembered text");
    let vector = body["artifact"]["vector"].as_array().expect("vector array");
    assert_eq!(vector.len(), 3);

    // `artifact.graph` is the extractor's write-time graph; `edges` is the
    // memory-to-memory graph asserted through `/v1/links`. Different things,
    // and this route is the only HTTP reader of the second one.
    let edges = body["edges"].as_array().expect("edges array");
    assert_eq!(edges.len(), 2);
    assert_eq!(edges[0]["kind"], "caused");
    assert_eq!(edges[0]["direction"], "outgoing");
    assert_eq!(edges[0]["peer"], "77");
    assert_eq!(edges[0]["annotation"], "manually asserted");
    assert_eq!(edges[1]["kind"], "supports");
    assert_eq!(edges[1]["direction"], "incoming");
    assert_eq!(edges[1]["peer"], "78");
    // Omitted, not null, when there is no annotation.
    assert!(edges[1].get("annotation").is_none());

    // The route carries the engine's true edge total and says plainly whether
    // the view was cut, so a caller never mistakes a capped list for the set.
    assert_eq!(body["edge_total_count"], 2);
    assert_eq!(body["edges_truncated"], false);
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
    assert_eq!(
        inspected["artifact"]["record"]["created_at"],
        source_minute_json()
    );
    assert_eq!(
        inspected["artifact"]["record"]["ingested_at"],
        "9007199254740995"
    );
    assert_eq!(inspected["artifact"]["record"]["memory_id"], memory_id);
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
        "explanation": {"precision": "Thursday identifies a day", "anchor": "Two days after the first check"}
    });
    let quantity = json!({
        "value": {"value": "2"}, "unit": {"text": "racks", "code": null},
        "property": "count", "of": null, "approximate": false,
        "subset_of": {"assertion": target, "ordinal": 0}, "inferred": false, "derived": false,
        "spans": {"value": {"start": 35, "end": 36}, "unit": {"start": 37, "end": 42}, "of": null}
    });
    assert_eq!(earlier["time"]["value"], "2022-11-08");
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
                "span": {"start": 25, "end": 34}, "lang": "en", "resolution": "open"
            },
            "roles": [],
            "circumstances": [
                {"slot": "quantity", "value": {"quantity": quantity}, "citation": {"span": {"start": 35, "end": 42}}},
                {"slot": "time", "value": {"time": time}, "citation": {"span": {"start": 43, "end": 51}}}
            ],
            "polarity": "positive", "modality": "actual", "recurrence": "single",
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
async fn inspect_receipt_keeps_refusal_paths_repeated_repairs_and_total() {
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
            "reason": "invalid_edtf", "path": "facts[1].time.value"
        }}})
    );
    assert_eq!(
        receipt["admit"]["completed"]["outcomes"]["rows"][2],
        json!({"ordinal": 2, "disposition": {"dropped": {"compose_rejected": "invalid_edtf"}}})
    );
    let diagnostics = &receipt["admit"]["completed"]["diagnostics"];
    let repaired =
        json!({"ordinal": 2, "kind": "stringified_field_repaired", "path": "facts[1].time"});
    assert_eq!(diagnostics["rows"][0], repaired);
    assert_eq!(diagnostics["rows"][1], repaired);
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
    assert_eq!(
        edges[0]["label"],
        json!({"typed": {"relation_type": "tenant:knows"}})
    );
    assert_eq!(
        edges[1]["label"],
        json!({"typed": {
            "relation_type": "brain:related_to",
            "open_label": {"text": "worked alongside", "definition": "collaborated with on assigned work"}
        }})
    );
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
    assert_eq!(
        steps[0]["label"],
        json!({"typed": {
            "relation_type": "brain:related_to",
            "open_label": {"text": "worked alongside", "definition": "collaborated with on assigned work"}
        }})
    );
    assert_eq!(steps[0]["recurrence"], "recurring");
    assert_eq!(steps[0]["polarity"], "positive");
    assert_eq!(steps[0]["modality"], "actual");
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
    assert_eq!(
        body["label"],
        json!({"typed": {"relation_type": "tenant:knows"}})
    );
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
    let (status, mut body) = send(
        mock_state().await,
        "POST",
        "/v1/memories",
        Some(r#"{"text":"remember this","wait":"derived"}"#),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    body.as_object_mut()
        .unwrap()
        .remove("receipt")
        .expect("receipt");
    assert_eq!(
        body,
        json!({
            "memory_id": "12345", "was_deduplicated": false, "salience": 0.42,
            "kind": "semantic", "ingested_at": "1700000000", "auto_edges_added": 2,
            "lsn": 1, "space_id": "11000000-0000-0000-0000-00000000002a", "session_id": 17,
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
            "memory_id": "170", "text": "first hit", "creator": "Ada", "similarity_score": 0.0,
            "confidence": 0.8, "salience": 0.5, "kind": "semantic",
            "space_id": null, "session_id": 0,
            "ingested_at": "1", "last_accessed_at_unix_nanos": 1,
            "edges": null, "contributing_retrievers": ["statement"], "fused_score": 0.0635,
            "matched_statements": [
                {"text": "Settings uses dark mode", "subject": "Settings", "event_at_unix_nanos": 1_000_000_001_u64},
                {"text": "Dark mode reduces glare", "subject": "Dark mode", "event_at_unix_nanos": null}
            ],
            "exchange": [{
                "memory_id": "170", "text": "first hit",
                "ingested_at": "1", "creator": "Ada", "matched": true
            }],
            "rerank_score": 4.25, "salience_initial": 0.5, "access_count": 0,
            "lsn": 1, "flags": 0, "consolidated_at_unix_nanos": null,
            "edges_out_count": 0, "edges_in_count": 0
        })
    );
    assert_eq!(body["memories"][1]["matched_statements"], json!([]));
    assert_eq!(body["memories"][1]["creator"], json!(null));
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

const SETTLEMENT_FIELDS: [(&str, u64); 11] = [
    ("accepted_write_lsn", u64::MAX),
    ("settled_through_lsn", 9_007_199_254_740_993),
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
    }
}

#[tokio::test]
async fn settlement_status_http_uses_the_addressed_actor() {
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
    for (field, expected) in SETTLEMENT_FIELDS {
        assert_eq!(json[field], expected.to_string(), "{field}");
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

#[tokio::test]
async fn settlement_subscribe_http_refuses_invalid_resume_header_before_opening() {
    let (addr, script) = spawn_scripted_mock(Script::refusing(&recall_denied())).await;
    let state = EdgeState::with_resolver(config(addr), Arc::new(SluggedResolver));
    let request = Request::builder()
        .uri(format!("/v1/subscribe?from_cursor={CURSOR_GENERATION}:1"))
        .header("last-event-id", "invalid cursor")
        .body(Body::empty())
        .expect("subscribe request");
    let response = tokio::time::timeout(
        Duration::from_secs(5),
        brain_edge::app::router(state).oneshot(request),
    )
    .await
    .expect("subscribe refusal deadline")
    .expect("router response");
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        response.headers()["content-type"],
        "application/problem+json"
    );
    assert!(script.opcodes().is_empty(), "invalid cursor reached Brain");
}

#[tokio::test]
async fn settlement_subscribe_http_maps_recall_refusal_before_opening() {
    let (addr, script) = spawn_scripted_mock(Script::refusing(&recall_denied())).await;
    let state = EdgeState::with_resolver(config(addr), Arc::new(SluggedResolver));
    let (status, headers, json) = send_with_headers(state, "GET", "/v1/subscribe", None).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{json}");
    assert_eq!(headers["content-type"], "application/problem+json");
    assert_eq!(json["engine_code"], "permission_denied");
    assert_eq!(script.opcodes(), [Opcode::SubscribeReq.as_u16()]);
}

const JOURNAL_GENERATION: [u8; 16] = [0x11; 16];
const CURSOR_GENERATION: &str = "11111111-1111-1111-1111-111111111111";
const JOURNAL_START: u64 = 9_007_199_254_740_993;

fn journal_cursor(position: u64) -> brain_db_sdk::wire::types::SubscriptionCursor {
    brain_db_sdk::wire::types::SubscriptionCursor {
        generation: JOURNAL_GENERATION,
        position,
    }
}

async fn reply_to_settlement_feed(sock: &mut TcpStream, request: &Frame, feed: SettlementFeed) {
    use brain_db_sdk::wire::types::{
        EventType, LaggedEvent, LifecycleEvent, LifecycleState, SubscriptionEvent,
        SubscriptionJournalEvent, UnsubscribeRequest, UnsubscribeResponse,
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

    let lifecycle = |position, state| {
        SubscriptionJournalEvent::Lifecycle(LifecycleEvent {
            cursor: journal_cursor(position),
            write_lsn: u64::MAX,
            member: 2,
            attempt: JOURNAL_START,
            state,
        })
    };
    for (event_type, journal, flags) in [
        (
            EventType::Lifecycle,
            lifecycle(JOURNAL_START + 1, LifecycleState::Accepted),
            0,
        ),
        (
            EventType::Lagged,
            SubscriptionJournalEvent::Lagged(LaggedEvent {
                cursor: journal_cursor(JOURNAL_START + 3),
                first_missed: JOURNAL_START + 2,
                last_missed: JOURNAL_START + 3,
            }),
            0,
        ),
        (
            EventType::Lifecycle,
            lifecycle(JOURNAL_START + 4, LifecycleState::Settled),
            FLAG_EOS,
        ),
    ] {
        let event = SubscriptionEvent {
            event_type,
            memory_id: 0,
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
async fn settlement_subscribe_http_projects_finite_lifecycle_lag_and_close() {
    tokio::time::timeout(Duration::from_secs(5), async {
        let (mut body, script) = open_settlement_feed(SettlementFeed::Finite).await;
        let (name, id, data) = next_settlement_sse(&mut body)
            .await
            .expect("opening receipt");
        assert_eq!(name, "receipt");
        assert_eq!(id, None);
        assert_eq!(data["receipt"]["op"], "subscribe");

        for (position, name, data) in [
            (
                JOURNAL_START + 1,
                "lifecycle",
                json!({
                    "position": (JOURNAL_START + 1).to_string(),
                    "write_lsn": u64::MAX.to_string(), "member": 2,
                    "attempt": JOURNAL_START.to_string(), "state": {"state": "accepted"}
                }),
            ),
            (
                JOURNAL_START + 3,
                "lagged",
                json!({
                    "first_missed": (JOURNAL_START + 2).to_string(),
                    "last_missed": (JOURNAL_START + 3).to_string()
                }),
            ),
            (
                JOURNAL_START + 4,
                "lifecycle",
                json!({
                    "position": (JOURNAL_START + 4).to_string(),
                    "write_lsn": u64::MAX.to_string(), "member": 2,
                    "attempt": JOURNAL_START.to_string(), "state": {"state": "settled"}
                }),
            ),
        ] {
            let id = format!("{CURSOR_GENERATION}:{position}");
            assert_eq!(
                next_settlement_sse(&mut body).await,
                Some((name.into(), Some(id), data))
            );
        }
        let (name, id, data) = next_settlement_sse(&mut body).await.expect("close frame");
        assert_eq!(name, "closed");
        assert_eq!(id, None);
        assert_eq!(
            data,
            json!({
                "final_cursor": format!("{CURSOR_GENERATION}:{}", JOURNAL_START + 4),
                "reason": "ended"
            })
        );
        assert_eq!(next_settlement_sse(&mut body).await, None);
        assert_managed_unsubscribe(&script);
    })
    .await
    .expect("finite subscription deadline");
}

#[tokio::test]
async fn settlement_subscribe_http_disconnect_cleans_up_idle_feed() {
    tokio::time::timeout(Duration::from_secs(5), async {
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
    .expect("idle disconnect cleanup deadline");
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
