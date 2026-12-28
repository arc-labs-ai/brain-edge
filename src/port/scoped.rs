//! Carrying a tenant identity that is not the connection's own.
//!
//! Two deployments authenticate to Brain in two different ways, and this is
//! the seam between them.
//!
//! **Self-host** forwards the caller's own bearer token, so the Brain
//! connection *is* the tenant. Brain reads the identity off the connection and
//! `act_as` stays unset — the historical behaviour, and still the default.
//!
//! **The hosted gateway** authenticates one shared service principal and
//! multiplexes every tenant over it, so the connection says nothing about who
//! is calling. There the identity rides on the request as `act_as`, and Brain
//! resolves the effective namespace and space from that before its handler
//! runs.
//!
//! Which of the two applies is decided by the injected
//! [`CredentialResolver`](super::CredentialResolver) — never by the request.
//! That is the security property worth stating plainly: a client cannot ask to
//! act as someone else, because handlers overwrite `act_as` with what the
//! resolver returned, discarding whatever the body carried. The self-host
//! default resolves to `None`, so a deployment that plugs in nothing is
//! unreachable by this path at all.
//!
//! The overwrite covers the whole selector, the `subject` field included. A
//! subject reaches Brain only by riding on the identity the resolver built
//! from [`SUBJECT_HEADER`](super::SUBJECT_HEADER); one that arrives in a
//! request body is discarded exactly as a forged namespace is.

use brain_db_sdk::wire::types::{
    ActAs, EmbedCredentialDeleteRequest, EmbedCredentialGetRequest, EmbedCredentialPutRequest,
    EncodeRequest, EncodeVectorDirectRequest, EntityCreateRequest, EntityGetRequest,
    EntityListRequest, EntityMergeRequest, EntityRenameRequest, EntityResolveRequest,
    EntityTombstoneRequest, EntityTypeListRequest, EntityUnmergeRequest, EntityUpdateRequest,
    ExtractorListRequest, ForgetRequest, GetCapabilitiesRequest, GraphFetchRequest, LinkRequest,
    LlmCredentialDeleteRequest, LlmCredentialGetRequest, LlmCredentialPutRequest,
    LlmCredentialVerifyRequest, MaterializeProceduralRequest, MemoryFeedbackRequest,
    MemoryGetRequest, MemoryHistoryRequest, MemoryInspectRequest, MemoryListRequest,
    MemoryRelatedRequest, MemorySimilarRequest, MemorySpeakersRequest, MemorySupersedeRequest,
    PlanRequest, QueryExplainRequest, QueryTraceRequest, ReasonRequest, RecallRequest,
    ReceiptLookupRequest, ReextractRequest, RelationCreateRequest, RelationGetRequest,
    RelationListFromRequest, RelationListToRequest, RelationSupersedeRequest,
    RelationTombstoneRequest, RelationTraverseRequest, RestoreRequest, SchemaDropRequest,
    SchemaGetRequest, SchemaListRequest, SchemaReplaceRequest, SchemaUploadRequest,
    SchemaValidateRequest, SessionCreateRequest, SessionDeleteRequest, SessionGetRequest,
    SessionListRequest, SpaceCreateRequest, SpaceDeleteRequest, SpaceListRequest,
    SpaceStateRequest, SpaceStatusRequest, StatementCreateRequest, StatementGetRequest,
    StatementHistoryRequest, StatementListRequest, StatementResolveConflictRequest,
    StatementRetierRequest, StatementRetractRequest, StatementSupersedeRequest,
    StatementTombstoneRequest, StatementVoidRequest, SubscribeRequest, TxnAbortRequest,
    TxnBeginRequest, TxnCommitRequest, UnlinkRequest,
};

/// A wire request that can be run on behalf of a tenant other than the one the
/// connection authenticated as.
///
/// Implemented for every request type in the protocol that carries an `act_as`
/// field. The blanket [`ResolvedCredential::scope`] is the only intended
/// caller, so a handler cannot set the identity to anything but what the
/// resolver returned.
///
/// [`ResolvedCredential::scope`]: super::ResolvedCredential::scope
pub trait Scoped {
    /// Overwrite `act_as` with the resolved identity and preserve the request payload.
    fn set_act_as(&mut self, act_as: Option<ActAs>);
}

macro_rules! impl_scoped {
    ($($t:ty),+ $(,)?) => {
        $(
            impl Scoped for $t {
                fn set_act_as(&mut self, act_as: Option<ActAs>) {
                    self.act_as = act_as;
                }
            }
        )+
    };
}

// Every wire request with an `act_as` field must be scoped. Hosted requests
// without a selector run as the shared service principal.
//
// Both directions of drift are caught. Naming a type here that has no
// `act_as` field fails to compile. A type that grows an `act_as` and is not
// named here fails `every_request_carrying_act_as_is_scoped` in
// `tests/ports.rs`, which reads the SDK's wire types and this list and
// refuses any request type present in the first and absent from the second.
impl_scoped!(
    EncodeRequest,
    EncodeVectorDirectRequest,
    EntityCreateRequest,
    EntityGetRequest,
    EntityListRequest,
    EntityResolveRequest,
    ForgetRequest,
    GetCapabilitiesRequest,
    GraphFetchRequest,
    LinkRequest,
    MemoryGetRequest,
    MemoryHistoryRequest,
    MemoryInspectRequest,
    MemoryListRequest,
    MemoryRelatedRequest,
    MemorySimilarRequest,
    MemorySpeakersRequest,
    MemorySupersedeRequest,
    RestoreRequest,
    ReextractRequest,
    PlanRequest,
    ReasonRequest,
    RecallRequest,
    RelationCreateRequest,
    RelationGetRequest,
    RelationListFromRequest,
    RelationListToRequest,
    RelationTraverseRequest,
    SchemaDropRequest,
    SchemaGetRequest,
    SchemaListRequest,
    SchemaReplaceRequest,
    SchemaUploadRequest,
    SchemaValidateRequest,
    SessionCreateRequest,
    SessionDeleteRequest,
    SessionGetRequest,
    SessionListRequest,
    SpaceCreateRequest,
    SpaceDeleteRequest,
    SpaceListRequest,
    SpaceStateRequest,
    SpaceStatusRequest,
    ReceiptLookupRequest,
    StatementCreateRequest,
    StatementGetRequest,
    StatementListRequest,
    SubscribeRequest,
    TxnBeginRequest,
    // Commit and abort restate the identity fixed at begin; Brain routes them
    // to that (namespace, space) and refuses one the caller may not act as.
    TxnCommitRequest,
    TxnAbortRequest,
    UnlinkRequest,
    // The sixteen that gained a selector when the protocol grew one for them.
    EntityUpdateRequest,
    EntityRenameRequest,
    EntityMergeRequest,
    EntityUnmergeRequest,
    EntityTombstoneRequest,
    StatementSupersedeRequest,
    StatementTombstoneRequest,
    StatementRetractRequest,
    StatementHistoryRequest,
    RelationSupersedeRequest,
    RelationTombstoneRequest,
    EntityTypeListRequest,
    ExtractorListRequest,
    QueryExplainRequest,
    QueryTraceRequest,
    MaterializeProceduralRequest,
    LlmCredentialPutRequest,
    LlmCredentialGetRequest,
    LlmCredentialDeleteRequest,
    LlmCredentialVerifyRequest,
    // Currency-moving statement verbs and the embedder-credential registry,
    // each carrying a selector from the moment it entered the protocol.
    StatementResolveConflictRequest,
    StatementVoidRequest,
    StatementRetierRequest,
    EmbedCredentialPutRequest,
    EmbedCredentialGetRequest,
    EmbedCredentialDeleteRequest,
);

// A request whose fields are private keeps its bounds through its own setter.
// `every_request_carrying_act_as_is_scoped` in `tests/ports.rs` accepts an
// `impl Scoped for` here in place of a name in `impl_scoped!`.
impl Scoped for MemoryFeedbackRequest {
    fn set_act_as(&mut self, act_as: Option<ActAs>) {
        Self::set_act_as(self, act_as);
    }
}
