//! HTTP problem responses and native error translation.

use crate::app::telemetry::set_request_id;
use crate::dto::receipt::ReceiptDto;
use axum::Json;
use axum::extract::{MatchedPath, Request};
use axum::http::{HeaderValue, Method, StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use brain_db_sdk::wire::types::{ErrorCategoryWire, ErrorCodeWire, MemoryLifecycleReason};
use brain_db_sdk::{BrainError, Receipt, ServerRequestId};
use chrono::{DateTime, Datelike, SecondsFormat, Utc};
use serde::Serialize;

/// A structured HTTP problem.
#[derive(Debug)]
pub struct ApiError {
    status: StatusCode,
    code: &'static str,
    message: String,
    internal: Option<Box<str>>,
    retry_after_ms: Option<u32>,
    engine_code: Option<&'static str>,
    details: Option<Box<brain_db_sdk::wire::types::ErrorDetails>>,
    receipt: Option<Box<(ServerRequestId, Receipt)>>,
    quota_reset_at: Option<Box<DateTime<Utc>>>,
    field: Option<Box<FieldIssue>>,
}

/// The one input field a problem names, rendered as its `errors[]` entry.
#[derive(Debug)]
struct FieldIssue {
    field: String,
    code: &'static str,
    message: String,
}

impl FieldIssue {
    /// The field a serde refusal names: a missing or an unknown one.
    fn from_serde(message: &str) -> Option<Self> {
        const RULES: [(&str, &str, &str); 2] = [
            ("missing field `", "required", "is required"),
            (
                "unknown field `",
                "unknown",
                "is not a field of this request",
            ),
        ];
        RULES.iter().find_map(|(marker, code, text)| {
            let at = message.find(marker)?;
            let (name, _) = message[at + marker.len()..].split_once('`')?;
            (!name.is_empty()).then(|| Self {
                field: name.to_owned(),
                code,
                message: (*text).to_owned(),
            })
        })
    }
}

/// The platform problem document (RFC 9457): a URI `type`, the registry
/// `code` clients branch on, the matched route as `instance` and the request
/// id as `trace_id`, with the engine's own verdict alongside when it has one.
#[derive(Serialize)]
struct Problem<'a> {
    #[serde(rename = "type")]
    kind: String,
    title: &'a str,
    status: u16,
    code: &'a str,
    detail: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    instance: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    trace_id: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    errors: Option<[ProblemFieldError<'a>; 1]>,
    #[serde(skip_serializing_if = "Option::is_none")]
    engine_code: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    expected: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    actual: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    lifecycle_reason: Option<MemoryLifecycleReason>,
    #[serde(skip_serializing_if = "Option::is_none")]
    receipt: Option<ReceiptDto>,
    #[serde(flatten)]
    quota_reset: Option<QuotaResetBody>,
}

#[derive(Serialize)]
struct ProblemFieldError<'a> {
    field: &'a str,
    code: &'a str,
    message: &'a str,
}

/// The problem-type URI for a registry code.
fn type_uri(code: &str) -> String {
    format!(
        "https://errors.arc-labs.ai/{}",
        code.replace('.', "/").replace('_', "-")
    )
}

/// The monthly allowance's reset instant on a `quota.exceeded` problem:
/// `null` when the reset is unknown.
#[derive(Serialize)]
struct QuotaResetBody {
    resets_at: Option<String>,
}

tokio::task_local! {
    /// The correlation id for the request being served.
    static REQUEST_ID: String;
    /// The route template the request matched, or its path before routing.
    static INSTANCE: String;
    /// Set while serving `PUT /v1/llm-credential`, whose refusals are redacted.
    static CREDENTIAL_PUT: ();
}

/// Carry the request's correlation id and path for the duration of the request, so error logs
/// and problems quote the id the caller was handed, including refusals made before routing.
pub async fn capture_request_id(req: Request, next: Next) -> axum::response::Response {
    let instance = req.uri().path().to_owned();
    let id = req
        .headers()
        .get(crate::REQUEST_ID_HEADER)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned);
    let run = INSTANCE.scope(instance, next.run(req));
    match id {
        Some(id) => REQUEST_ID.scope(id, run).await,
        None => run.await,
    }
}

fn current_request_id() -> Option<String> {
    REQUEST_ID.try_with(String::clone).ok()
}

fn current_instance() -> Option<String> {
    INSTANCE.try_with(String::clone).ok()
}

const CREDENTIAL_PUT_PATH: &str = "/v1/llm-credential";

/// How Brain begins its refusal of a request in a space that was never created.
const SPACE_NOT_FOUND: &str = "space not found";

/// Scope a routed request's problem context: the matched route template as
/// `instance` and the request id as `trace_id`. A request without an
/// `x-request-id` is given one, which the response echoes. A host that mounts
/// these handlers on its own router applies this as a route layer.
pub async fn problem_context(mut req: Request, next: Next) -> Response {
    use tower_http::request_id::{MakeRequestId, MakeRequestUuid, RequestId};

    let instance = req.extensions().get::<MatchedPath>().map_or_else(
        || req.uri().path().to_owned(),
        |path| path.as_str().to_owned(),
    );
    let credential_put = req.method() == Method::PUT && instance == CREDENTIAL_PUT_PATH;
    let header = req
        .headers()
        .get(crate::REQUEST_ID_HEADER)
        .filter(|value| value.to_str().is_ok_and(|id| !id.is_empty()))
        .cloned()
        .or_else(|| {
            MakeRequestUuid
                .make_request_id(&req)
                .map(RequestId::into_header_value)
        });
    let id = header
        .as_ref()
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned);
    if let Some(value) = &header {
        req.headers_mut()
            .insert(crate::REQUEST_ID_HEADER, value.clone());
    }
    let routed = INSTANCE.scope(instance, async move {
        match id {
            Some(id) => REQUEST_ID.scope(id, next.run(req)).await,
            None => next.run(req).await,
        }
    });
    let mut response = if credential_put {
        CREDENTIAL_PUT.scope((), routed).await
    } else {
        routed.await
    };
    if let Some(value) = header {
        response
            .headers_mut()
            .entry(crate::REQUEST_ID_HEADER)
            .or_insert(value);
    }
    response
}

fn retry_after_secs(ms: u32) -> u32 {
    ms.div_ceil(1000).max(1)
}

/// The snake_case name of a Brain error code.
#[must_use]
pub fn engine_code_slug(code: ErrorCodeWire) -> &'static str {
    match code {
        ErrorCodeWire::InvalidArgument => "invalid_argument",
        ErrorCodeWire::InvalidInspectCursor => "invalid_inspect_cursor",
        ErrorCodeWire::StaleInspectCursor => "stale_inspect_cursor",
        ErrorCodeWire::InspectRowTooLarge => "inspect_row_too_large",
        ErrorCodeWire::SpaceRequired => "space_required",
        ErrorCodeWire::ExactSpaceUnsupported => "exact_space_unsupported",
        ErrorCodeWire::BadSessionId => "bad_session_id",
        ErrorCodeWire::PredicateNotInSchema => "predicate_not_in_schema",
        ErrorCodeWire::RelationTypeNotInSchema => "relation_type_not_in_schema",
        ErrorCodeWire::MemoryNotFound => "memory_not_found",
        ErrorCodeWire::ContextNotFound => "context_not_found",
        ErrorCodeWire::SubscriptionNotFound => "subscription_not_found",
        ErrorCodeWire::SnapshotNotFound => "snapshot_not_found",
        ErrorCodeWire::TxnNotFound => "txn_not_found",
        ErrorCodeWire::IdempotencyConflict => "idempotency_conflict",
        ErrorCodeWire::TransactionConflict => "transaction_conflict",
        ErrorCodeWire::TransactionTimeout => "transaction_timeout",
        ErrorCodeWire::StreamIdInUse => "stream_id_in_use",
        ErrorCodeWire::SubscriptionLsnTooOld => "subscription_lsn_too_old",
        ErrorCodeWire::CardinalityViolation => "cardinality_violation",
        ErrorCodeWire::LlmCredentialMissing => "llm_credential_missing",
        ErrorCodeWire::LlmCredentialBaseUrlKeyRequired => "llm_credential_base_url_key_required",
        ErrorCodeWire::OutOfSlots => "out_of_slots",
        ErrorCodeWire::OutOfDisk => "out_of_disk",
        ErrorCodeWire::OutOfMemory => "out_of_memory",
        ErrorCodeWire::RateLimited => "rate_limited",
        ErrorCodeWire::StreamLimitExceeded => "stream_limit_exceeded",
        ErrorCodeWire::TransactionLimitExceeded => "transaction_limit_exceeded",
        ErrorCodeWire::TransactionTooLarge => "transaction_too_large",
        ErrorCodeWire::Unauthenticated => "unauthenticated",
        ErrorCodeWire::NotAuthenticated => "not_authenticated",
        ErrorCodeWire::SessionExpired => "session_expired",
        ErrorCodeWire::PermissionDenied => "permission_denied",
        ErrorCodeWire::AdminPermissionRequired => "admin_permission_required",
        ErrorCodeWire::ActAsDenied => "act_as_denied",
        ErrorCodeWire::BadMagic => "bad_magic",
        ErrorCodeWire::BadHeaderCrc => "bad_header_crc",
        ErrorCodeWire::BadPayloadCrc => "bad_payload_crc",
        ErrorCodeWire::BadOpcode => "bad_opcode",
        ErrorCodeWire::BadFrame => "bad_frame",
        ErrorCodeWire::OversizePayload => "oversize_payload",
        ErrorCodeWire::ReservedFieldNonZero => "reserved_field_non_zero",
        ErrorCodeWire::MalformedPayload => "malformed_payload",
        ErrorCodeWire::NoSuchAuthMethod => "no_such_auth_method",
        ErrorCodeWire::AuthBackendUnavailable => "auth_backend_unavailable",
        ErrorCodeWire::WrongShard => "wrong_shard",
        ErrorCodeWire::Internal => "internal",
        ErrorCodeWire::StorageError => "storage_error",
        ErrorCodeWire::IndexError => "index_error",
        ErrorCodeWire::EmbeddingError => "embedding_error",
        ErrorCodeWire::MetadataError => "metadata_error",
        ErrorCodeWire::Cancelled => "cancelled",
        ErrorCodeWire::ShardUnavailable => "shard_unavailable",
        ErrorCodeWire::Overloaded => "overloaded",
        ErrorCodeWire::Restarting => "restarting",
        ErrorCodeWire::Maintenance => "maintenance",
        ErrorCodeWire::RetrieverDegraded => "retriever_degraded",
        ErrorCodeWire::LlmCredentialUnavailable => "llm_credential_unavailable",
        ErrorCodeWire::ShardStorageFaulted => "shard_storage_faulted",
        ErrorCodeWire::UnrecoverableInternal => "unrecoverable_internal",
        ErrorCodeWire::VectorSpaceMismatch => "vector_space_mismatch",
        ErrorCodeWire::EntityNotFound => "entity_not_found",
        ErrorCodeWire::EntityTypeMismatch => "entity_type_mismatch",
        ErrorCodeWire::EntityAmbiguous => "entity_ambiguous",
        ErrorCodeWire::EntityMergeConflict => "entity_merge_conflict",
        ErrorCodeWire::StatementNotFound => "statement_not_found",
        ErrorCodeWire::StatementObjectTypeMismatch => "statement_object_type_mismatch",
        ErrorCodeWire::StatementContradictsExisting => "statement_contradicts_existing",
        ErrorCodeWire::QueryTimeout => "query_timeout",
        ErrorCodeWire::QueryOverBudget => "query_over_budget",
        ErrorCodeWire::ExtractorDisabled => "extractor_disabled",
        ErrorCodeWire::ExtractorBudgetExceeded => "extractor_budget_exceeded",
        ErrorCodeWire::ExtractionFailed => "extraction_failed",
    }
}

fn exhausted_status_and_code(wire_code: ErrorCodeWire) -> (StatusCode, &'static str) {
    match wire_code {
        ErrorCodeWire::RateLimited => (StatusCode::TOO_MANY_REQUESTS, "rate_limited"),
        ErrorCodeWire::OutOfSlots | ErrorCodeWire::OutOfDisk | ErrorCodeWire::OutOfMemory => {
            (StatusCode::SERVICE_UNAVAILABLE, "engine.unavailable")
        }
        // Engine ceilings use resource.exhausted. Known conditions carry an
        // engine_code that identifies the ceiling.
        _ => (StatusCode::TOO_MANY_REQUESTS, "resource.exhausted"),
    }
}

fn status_and_code(
    category: ErrorCategoryWire,
    wire_code: ErrorCodeWire,
) -> (StatusCode, &'static str) {
    match category {
        ErrorCategoryWire::Authentication => (StatusCode::UNAUTHORIZED, "auth.invalid_key"),
        ErrorCategoryWire::Authorization => (StatusCode::FORBIDDEN, "auth.forbidden"),
        ErrorCategoryWire::Unavailable => (StatusCode::SERVICE_UNAVAILABLE, "engine.unavailable"),
        ErrorCategoryWire::ResourceExhausted => exhausted_status_and_code(wire_code),
        ErrorCategoryWire::Validation if wire_code == ErrorCodeWire::SpaceRequired => {
            (StatusCode::BAD_REQUEST, "scope.space_required")
        }
        ErrorCategoryWire::Validation if wire_code == ErrorCodeWire::InvalidInspectCursor => {
            (StatusCode::BAD_REQUEST, "request.invalid_inspect_cursor")
        }
        // The engine parsed the request and refused its arguments.
        ErrorCategoryWire::Validation => (StatusCode::BAD_REQUEST, "request.invalid"),
        ErrorCategoryWire::NotFound => (StatusCode::NOT_FOUND, "resource.not_found"),
        ErrorCategoryWire::Conflict => (StatusCode::CONFLICT, "resource.conflict"),
        // The deployment itself is broken and no retry can clear
        // it; an operator has to repair it first. A 503 would be
        // worse than unhelpful here — it invites exactly the retry
        // that can never succeed — so the status says "upstream
        // fault" and the code carries the part a client acts on.
        ErrorCategoryWire::OperatorIntervention => {
            (StatusCode::BAD_GATEWAY, "engine.operator_intervention")
        }
        ErrorCategoryWire::Protocol | ErrorCategoryWire::Internal => {
            (StatusCode::BAD_GATEWAY, "engine.error")
        }
    }
}

fn from_brain_server(
    category: ErrorCategoryWire,
    wire_code: ErrorCodeWire,
    message: &str,
    details: Option<&brain_db_sdk::wire::types::ErrorDetails>,
) -> ApiError {
    let (status, code) = status_and_code(category, wire_code);
    let code = if category == ErrorCategoryWire::Conflict
        && wire_code != ErrorCodeWire::IdempotencyConflict
    {
        match details.and_then(|details| details.lifecycle_reason) {
            Some(MemoryLifecycleReason::AlreadySuperseded) => "memory.already_superseded",
            Some(MemoryLifecycleReason::Forgotten) => "memory.forgotten",
            Some(MemoryLifecycleReason::HardForgotten) => "memory.hard_forgotten",
            Some(MemoryLifecycleReason::RestoreWindowClosed) => "memory.restore_window_closed",
            None => code,
        }
    } else {
        code
    };
    // Brain's own message is about THIS caller's request, so it is
    // returned as-is for the statuses that describe the request.
    // The 5xx arms are the edge reporting its own trouble.
    let internal = if status.is_server_error() {
        Some(format!("brain {category:?}: {message}").into())
    } else {
        None
    };
    let field = if wire_code == ErrorCodeWire::InvalidInspectCursor {
        details
            .and_then(|details| details.field.clone())
            .map(|field| {
                Box::new(FieldIssue {
                    field,
                    code: "invalid_inspect_cursor",
                    message: "does not match this inspect collection".into(),
                })
            })
    } else {
        None
    };
    ApiError {
        status,
        code,
        message: if internal.is_some() {
            "the memory engine returned an error".to_string()
        } else {
            message.to_string()
        },
        internal,
        retry_after_ms: None,
        details: details.cloned().map(Box::new),
        receipt: None,
        quota_reset_at: None,
        engine_code: Some(engine_code_slug(wire_code)),
        field,
    }
}

impl ApiError {
    /// The query parameter does not contain an encoded inspect cursor.
    pub fn invalid_inspect_cursor(field: &str) -> Self {
        let mut error = Self::bad_request(format!("invalid inspect cursor for {field}"));
        error.code = "request.invalid_inspect_cursor";
        error.field = Some(Box::new(FieldIssue {
            field: format!("cursors.{field}"),
            code: "invalid_inspect_cursor",
            message: "must contain an unpadded base64url inspect cursor".into(),
        }));
        error
    }

    /// A malformed native cursor is an input error on the inspect route.
    #[must_use]
    pub fn with_inspect_cursors(mut self) -> Self {
        if self.engine_code == Some("malformed_payload") {
            self.status = StatusCode::BAD_REQUEST;
            self.code = "request.invalid_inspect_cursor";
            self.message = "invalid inspect cursor encoding".into();
            self.internal = None;
        }
        self
    }

    /// A `401` for a credential that was presented and refused.
    pub fn unauthorized(message: impl Into<String>) -> Self {
        Self {
            status: StatusCode::UNAUTHORIZED,
            code: "auth.invalid_key",
            message: message.into(),
            internal: None,
            retry_after_ms: None,
            details: None,
            receipt: None,
            quota_reset_at: None,
            engine_code: None,
            field: None,
        }
    }

    /// A `429` for a spent monthly allowance with an unknown reset instant.
    ///
    /// Same status as a rate limit, a different code: a rate limit clears in
    /// seconds, this clears by upgrading or waiting for the period.
    pub fn quota_exceeded(message: impl Into<String>) -> Self {
        Self {
            status: StatusCode::TOO_MANY_REQUESTS,
            code: "quota.exceeded",
            message: message.into(),
            internal: None,
            retry_after_ms: None,
            details: None,
            receipt: None,
            quota_reset_at: None,
            engine_code: None,
            field: None,
        }
    }

    /// A `429` for a spent monthly allowance with a known UTC reset instant.
    /// An instant outside the RFC 3339 year range is rendered as unknown.
    pub fn quota_exceeded_at(message: impl Into<String>, reset_at: DateTime<Utc>) -> Self {
        let mut error = Self::quota_exceeded(message);
        if (0..=9999).contains(&reset_at.year()) {
            error.quota_reset_at = Some(Box::new(reset_at));
        }
        error
    }

    /// A `429` for a caller the engine is throttling.
    ///
    /// A different code from `quota.exceeded` and the distinction is the point:
    /// this one clears in seconds and a backoff is the right response, while a
    /// spent plan allowance clears only by upgrading or waiting out the period.
    pub fn rate_limited(message: impl Into<String>) -> Self {
        Self {
            status: StatusCode::TOO_MANY_REQUESTS,
            code: "rate_limited",
            message: message.into(),
            internal: None,
            retry_after_ms: None,
            details: None,
            receipt: None,
            quota_reset_at: None,
            engine_code: None,
            field: None,
        }
    }

    /// A `401` for a request that presented no credential.
    pub fn missing_key(message: impl Into<String>) -> Self {
        let mut error = Self::unauthorized(message);
        error.code = "auth.missing_key";
        error
    }

    /// A `403` for a credential that is valid but not permitted here.
    ///
    /// Distinct from `401`, which says the caller is unknown. Both exist
    /// because a host's resolver can reach either verdict and collapsing them
    /// tells a tenant to go fix the wrong thing.
    pub fn forbidden(message: impl Into<String>) -> Self {
        Self {
            status: StatusCode::FORBIDDEN,
            code: "auth.forbidden",
            message: message.into(),
            internal: None,
            retry_after_ms: None,
            details: None,
            receipt: None,
            quota_reset_at: None,
            engine_code: None,
            field: None,
        }
    }

    /// A `503` for a dependency that is down but expected back.
    ///
    /// The identity store is the case this exists for: a host's resolver that
    /// cannot reach its key store must say so honestly, because answering
    /// `401` would tell a tenant their key is bad and send them to rotate a
    /// key that is fine. Retryable, and in every SDK's retry list.
    pub fn unavailable(message: impl Into<String>) -> Self {
        Self {
            status: StatusCode::SERVICE_UNAVAILABLE,
            code: "auth.unavailable",
            message: message.into(),
            internal: None,
            retry_after_ms: None,
            details: None,
            receipt: None,
            quota_reset_at: None,
            engine_code: None,
            field: None,
        }
    }

    /// A `501` for a capability this edge was not configured with.
    ///
    /// Used when BYOK is requested but no key-encryption key is set: the edge
    /// declines rather than falling back to storing a provider key in the
    /// clear. `501` rather than `503` because it will not start working on
    /// retry — it needs configuration.
    pub fn not_implemented(message: impl Into<String>) -> Self {
        Self {
            status: StatusCode::NOT_IMPLEMENTED,
            code: "not_implemented",
            message: message.into(),
            internal: None,
            retry_after_ms: None,
            details: None,
            receipt: None,
            quota_reset_at: None,
            engine_code: None,
            field: None,
        }
    }

    /// A `409` for a request that conflicts with the tenant's current state.
    pub fn conflict(message: impl Into<String>) -> Self {
        Self {
            status: StatusCode::CONFLICT,
            code: "resource.conflict",
            message: message.into(),
            internal: None,
            retry_after_ms: None,
            details: None,
            receipt: None,
            quota_reset_at: None,
            engine_code: None,
            field: None,
        }
    }

    /// A `502` when an upstream the edge depends on could not be reached.
    ///
    /// The detail is deliberately thin. An upstream error can embed the
    /// request URL and its headers, and a header on a credential-bearing call
    /// carries a tenant's provider key.
    pub fn bad_gateway(message: impl Into<String>) -> Self {
        Self {
            status: StatusCode::BAD_GATEWAY,
            code: "upstream.error",
            message: message.into(),
            internal: None,
            retry_after_ms: None,
            details: None,
            receipt: None,
            quota_reset_at: None,
            engine_code: None,
            field: None,
        }
    }

    /// A `409 llm_credential.missing` — this namespace has no provider key.
    ///
    /// Shares the code the data plane returns for the same condition (see
    /// `from_brain`), so one code means one thing whichever surface produced
    /// it, and a client's handling works against both.
    pub fn llm_credential_missing(message: impl Into<String>) -> Self {
        Self {
            status: StatusCode::CONFLICT,
            code: "llm_credential.missing",
            message: message.into(),
            internal: None,
            retry_after_ms: None,
            details: None,
            receipt: None,
            quota_reset_at: None,
            engine_code: None,
            field: None,
        }
    }

    /// A `404` for a resource this tenant has not created.
    pub fn not_found(message: impl Into<String>) -> Self {
        Self {
            status: StatusCode::NOT_FOUND,
            code: "resource.not_found",
            message: message.into(),
            internal: None,
            retry_after_ms: None,
            details: None,
            receipt: None,
            quota_reset_at: None,
            engine_code: None,
            field: None,
        }
    }

    /// A `413` for a body past this deployment's cap.
    ///
    /// The message names the actual size and the cap, because the cap is
    /// configurable: told only "too large", a caller cannot tell whether to
    /// split the payload in two or in twenty.
    pub fn payload_too_large(message: impl Into<String>) -> Self {
        Self {
            status: StatusCode::PAYLOAD_TOO_LARGE,
            code: "request.payload_too_large",
            message: message.into(),
            internal: None,
            retry_after_ms: None,
            details: None,
            receipt: None,
            quota_reset_at: None,
            engine_code: None,
            field: None,
        }
    }

    /// A `422` for a schema document the validator refused.
    ///
    /// Its own code rather than `bad_request` because the request's SHAPE was
    /// fine — the document's content is what has to change — and a client
    /// branches on that difference.
    ///
    /// This envelope carries one message, so it names the error count and the
    /// first error with its position. `POST /v1/schema/validate` returns the
    /// full per-line list and is the endpoint to drive an editor from.
    pub fn schema_rejected(message: impl Into<String>) -> Self {
        Self {
            status: StatusCode::UNPROCESSABLE_ENTITY,
            code: "schema.rejected",
            message: message.into(),
            internal: None,
            retry_after_ms: None,
            details: None,
            receipt: None,
            quota_reset_at: None,
            engine_code: None,
            field: None,
        }
    }

    /// A `400` for a malformed request the edge itself rejects.
    pub fn bad_request(message: impl Into<String>) -> Self {
        Self::local_bad_request("request.malformed", message)
    }

    /// A request field refused before dispatch to Brain.
    pub fn invalid_field(field: &str, message: &str) -> Self {
        Self::local_bad_request("request.invalid", format!("{field}: {message}"))
    }

    /// A delegated memory write without its end-user header.
    pub fn missing_subject_header() -> Self {
        Self::local_bad_request(
            "scope.subject_required",
            "X-Brain-Subject is required for delegated memory writes",
        )
    }

    /// A malformed HTTP idempotency key.
    pub fn invalid_idempotency_key() -> Self {
        Self::local_bad_request(
            "idempotency_key.invalid",
            "Idempotency-Key must contain 1–255 visible ASCII bytes",
        )
    }

    /// A malformed HTTP trace context.
    pub fn invalid_trace_context() -> Self {
        Self::local_bad_request("trace_context.invalid", "Invalid trace context")
    }

    fn local_bad_request(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            status: StatusCode::BAD_REQUEST,
            code,
            message: message.into(),
            internal: None,
            retry_after_ms: None,
            details: None,
            receipt: None,
            quota_reset_at: None,
            engine_code: None,
            field: None,
        }
    }

    /// A refused request body or query string, at the status the extractor
    /// chose.
    ///
    /// The status is NOT normalised: axum separates a body that is not JSON
    /// (`400`) from one that is JSON but not this shape (`422`) from one sent
    /// without a JSON content type (`415`), and those are three different
    /// things for the caller to fix. Only the envelope is made uniform.
    pub fn invalid_input(status: StatusCode, message: impl Into<String>) -> Self {
        let message = message.into();
        let (code, field) = match status {
            StatusCode::UNPROCESSABLE_ENTITY => (
                "validation.failed",
                FieldIssue::from_serde(&message).map(Box::new),
            ),
            StatusCode::UNSUPPORTED_MEDIA_TYPE => ("request.unsupported_media", None),
            StatusCode::PAYLOAD_TOO_LARGE => ("request.payload_too_large", None),
            _ => ("request.malformed", None),
        };
        Self {
            status,
            code,
            message,
            internal: None,
            retry_after_ms: None,
            details: None,
            receipt: None,
            quota_reset_at: None,
            engine_code: None,
            field,
        }
    }

    /// Refuse an unsupported credential provider.
    pub fn credential_provider_invalid(
        error: crate::dto::llm_credential::UnsupportedProvider,
    ) -> Self {
        let message = error.to_string();
        let mut problem = Self::invalid_input(StatusCode::UNPROCESSABLE_ENTITY, message.clone());
        problem.field = Some(Box::new(FieldIssue {
            field: "provider".to_owned(),
            code: "unsupported",
            message,
        }));
        problem
    }

    /// Refuse a provider endpoint under the deployment URL policy.
    pub fn credential_base_url(error: crate::provider::BaseUrlError) -> Self {
        Self::credential_url_problem(error.code(), "base_url", error.detail())
    }

    /// A `409 llm_credential.base_url_key_required`: a keyless credential
    /// update found no installed credential, or one with a different provider
    /// or API prefix. A stored key is never sent to a new destination, so the
    /// caller must supply the key again.
    fn credential_base_url_key_required() -> Self {
        const CODE: &str = "llm_credential.base_url_key_required";
        const DETAIL: &str =
            "re-enter the provider key to register a credential or change its provider or API URL";
        let mut problem = Self::conflict(DETAIL);
        problem.code = CODE;
        problem.engine_code = Some("llm_credential_base_url_key_required");
        problem.field = Some(Box::new(FieldIssue {
            field: "api_key".to_owned(),
            code: CODE,
            message: DETAIL.to_owned(),
        }));
        problem
    }

    fn credential_url_problem(code: &'static str, field: &str, detail: &'static str) -> Self {
        let mut problem = Self::invalid_input(StatusCode::UNPROCESSABLE_ENTITY, detail);
        problem.code = code;
        problem.field = Some(Box::new(FieldIssue {
            field: field.to_owned(),
            code,
            message: detail.to_owned(),
        }));
        problem
    }

    /// Translate the native reply to a credential PUT.
    ///
    /// A namespace with no created space cannot hold a credential yet: that
    /// is a `409 space.not_created`, which a caller clears by creating a space.
    pub fn from_llm_credential_put(err: &BrainError) -> Self {
        let space_missing = matches!(
            err,
            BrainError::Server {
                code: ErrorCodeWire::InvalidArgument,
                category: ErrorCategoryWire::Validation,
                message,
                ..
            } if message.starts_with(SPACE_NOT_FOUND)
        );
        if space_missing {
            let mut refused = Self::conflict(
                "this namespace has no space yet; create a space before registering a provider key",
            );
            refused.code = "space.not_created";
            refused.engine_code = Some("invalid_argument");
            return refused;
        }
        let mut mapped = Self::from_brain(err);
        if matches!(
            err,
            BrainError::Server {
                code: ErrorCodeWire::Internal,
                category: ErrorCategoryWire::Internal,
                ..
            }
        ) {
            mapped.code = "llm_credential.store_failed";
        }
        mapped
    }

    /// Map a Brain client error to the matching HTTP status. Transport faults and
    /// unavailable/exhausted verdicts are `503`; auth verdicts `401`/`403`;
    /// validation/not-found/conflict map directly; anything else is `502`.
    pub fn from_brain(err: &BrainError) -> Self {
        let hint = match err {
            BrainError::Server { retry_after_ms, .. } => *retry_after_ms,
            _ => None,
        };
        let mapped = match err {
            BrainError::Io(_) | BrainError::Closed | BrainError::Timeout(_) => Self {
                status: StatusCode::SERVICE_UNAVAILABLE,
                code: "engine.unavailable",
                // The OS error text describes the edge's own connectivity, not
                // the caller's request.
                message: "the memory engine is unavailable; retry shortly".to_string(),
                internal: Some(format!("brain unavailable: {err}").into()),
                retry_after_ms: None,
                details: None,
                receipt: None,
                quota_reset_at: None,
                engine_code: None,
                field: None,
            },
            // BYOK credential verdicts are matched on the CODE before the
            // category fan-out below, because the category alone cannot carry
            // them: `Conflict` is also an ordinary idempotency conflict, and
            // telling an operator to register a provider key they already hold
            // is worse than a generic error.
            BrainError::Server {
                code: ErrorCodeWire::LlmCredentialMissing,
                message,
                ..
            } => Self {
                // 409, deliberately NOT 503. The SDK retry lists are
                // `(0, 503)` — a 503 here would make every client retry
                // forever against a tenant that simply has not registered a
                // key. This condition cannot self-heal, so it must be a 4xx.
                status: StatusCode::CONFLICT,
                code: "llm_credential.missing",
                message: message.clone(),
                internal: None,
                retry_after_ms: None,
                details: None,
                receipt: None,
                quota_reset_at: None,
                engine_code: Some("llm_credential_missing"),
                field: None,
            },
            BrainError::Server {
                code: ErrorCodeWire::LlmCredentialBaseUrlKeyRequired,
                ..
            } => Self::credential_base_url_key_required(),
            BrainError::Server {
                code: ErrorCodeWire::LlmCredentialUnavailable,
                message,
                ..
            } => Self {
                // 503 so clients DO retry: the key exists and resolving it
                // briefly failed. Collapsing this into the 409 above would
                // permanently fail writes for a healthy tenant.
                status: StatusCode::SERVICE_UNAVAILABLE,
                code: "llm_credential.unavailable",
                message: "the LLM credential is temporarily unavailable".to_string(),
                internal: Some(format!("brain credential unavailable: {message}").into()),
                retry_after_ms: None,
                details: None,
                receipt: None,
                quota_reset_at: None,
                engine_code: Some("llm_credential_unavailable"),
                field: None,
            },
            BrainError::Server {
                code: wire_code,
                category,
                message,
                response,
                ..
            } => from_brain_server(*category, *wire_code, message, response.details.as_ref()),
            BrainError::AdminPermissionRequired {
                message, response, ..
            } => from_brain_server(
                response.category,
                response.code,
                message,
                response.details.as_ref(),
            ),
            // Frame-codec faults and protocol violations
            // describe the edge's conversation with Brain, none describe the
            // caller's request.
            other => Self {
                status: StatusCode::BAD_GATEWAY,
                code: "engine.error",
                message: "the memory engine returned an error".to_string(),
                internal: Some(format!("brain error: {other}").into()),
                retry_after_ms: None,
                details: None,
                receipt: None,
                quota_reset_at: None,
                engine_code: None,
                field: None,
            },
        };
        // An operator-intervention refusal never clears on its own, so it
        // never carries a retry hint.
        let hint = hint.filter(|_| mapped.code != "engine.operator_intervention");
        let mapped = mapped.with_retry_after_ms(hint);
        match (err.server_request_id(), err.receipt()) {
            (Some(id), Some(receipt)) => mapped.with_receipt(id, receipt.clone()),
            _ => mapped,
        }
    }
}

impl ApiError {
    /// A `500` for a fault the edge itself could not classify.
    #[must_use]
    pub fn internal(detail: impl Into<String>) -> Self {
        Self {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            code: "server.error",
            message: "internal error".to_string(),
            internal: Some(detail.into().into_boxed_str()),
            retry_after_ms: None,
            details: None,
            receipt: None,
            quota_reset_at: None,
            engine_code: None,
            field: None,
        }
    }

    /// Attach the engine's backoff hint to this response.
    #[must_use]
    pub fn with_retry_after_ms(mut self, ms: Option<u32>) -> Self {
        self.retry_after_ms = ms;
        self
    }

    /// Attach the Brain operation receipt and its request id.
    #[must_use]
    pub fn with_receipt(mut self, id: ServerRequestId, receipt: Receipt) -> Self {
        self.receipt = Some(Box::new((id, receipt)));
        self
    }

    /// Emit the withheld detail to the log, where the request id ties it back
    /// to the response the caller saw. Called once, on the way out.
    fn log_internal(&self, request_id: Option<&str>) {
        if let Some(detail) = &self.internal {
            tracing::warn!(
                status = self.status.as_u16(),
                code = self.code,
                request_id = request_id.unwrap_or("-"),
                detail = %detail,
                "request failed"
            );
        }
    }

    /// The HTTP status this error renders as (test/introspection).
    #[cfg(test)]
    #[must_use]
    pub const fn status(&self) -> StatusCode {
        self.status
    }

    /// The message the caller is told (test/introspection).
    #[cfg(test)]
    #[must_use]
    pub fn message(&self) -> &str {
        &self.message
    }
}

/// The caller-facing message, and only that.
///
/// `internal` is deliberately not printed: it carries the detail that is
/// withheld from a response, and a host that logs an error it got back from
/// the edge should not be the way that detail escapes.
impl std::fmt::Display for ApiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code, self.message)
    }
}

impl std::error::Error for ApiError {}

impl ApiError {
    /// The status, registry code and caller-facing detail this error renders
    /// with. A refusal of `PUT /v1/llm-credential` is redacted: its body
    /// carried a provider key, so no input echo reaches the detail, and an
    /// engine argument refusal is a `422`.
    fn public_view(&self, credential_put: bool) -> (StatusCode, &'static str, &str) {
        if self.status.is_server_error() {
            let detail = if credential_put {
                "the memory engine returned an error"
            } else {
                self.message.as_str()
            };
            return (self.status, self.code, detail);
        }
        if !credential_put || self.code.starts_with("llm_credential.base_url_") {
            return (self.status, self.code, self.message.as_str());
        }
        match (self.status, self.code) {
            (StatusCode::BAD_REQUEST, "request.invalid")
            | (StatusCode::UNPROCESSABLE_ENTITY, _) => (
                StatusCode::UNPROCESSABLE_ENTITY,
                "validation.failed",
                if self.code == "validation.failed" && self.field.is_some() {
                    self.message.as_str()
                } else {
                    "invalid credential input"
                },
            ),
            (StatusCode::BAD_REQUEST, _) => (
                StatusCode::BAD_REQUEST,
                "request.malformed",
                "invalid credential request",
            ),
            (StatusCode::UNSUPPORTED_MEDIA_TYPE, code) => {
                (self.status, code, "request body must be JSON")
            }
            (StatusCode::PAYLOAD_TOO_LARGE, code) => {
                (self.status, code, "request body is too large")
            }
            (StatusCode::UNAUTHORIZED, "auth.missing_key") => {
                (self.status, "auth.missing_key", "tenant key is required")
            }
            (StatusCode::UNAUTHORIZED, code) => (self.status, code, "tenant key was refused"),
            (StatusCode::FORBIDDEN, code) => {
                (self.status, code, "credential registration is forbidden")
            }
            (status, code) => (status, code, self.message.as_str()),
        }
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let receipt = match self
            .receipt
            .as_deref()
            .map(|(_, receipt)| ReceiptDto::try_from(receipt))
            .transpose()
        {
            Ok(receipt) => receipt,
            Err(error) => {
                let mut response = Self::from_brain(&error).into_response();
                if let Some((id, _)) = self.receipt.as_deref() {
                    set_request_id(response.headers_mut(), *id);
                }
                return response;
            }
        };
        let request_id = current_request_id();
        let instance = current_instance();
        let credential_put = CREDENTIAL_PUT.try_with(|()| ()).is_ok();
        let (quota_reset, retry_after) = if self.code == "quota.exceeded" {
            match self.quota_reset_at.as_deref() {
                Some(reset_at) => {
                    let now = DateTime::<Utc>::from(std::time::SystemTime::now());
                    let remaining = reset_at.signed_duration_since(now);
                    let seconds =
                        (remaining.num_seconds() + i64::from(remaining.subsec_nanos() > 0)).max(0);
                    (
                        Some(QuotaResetBody {
                            resets_at: Some(reset_at.to_rfc3339_opts(SecondsFormat::AutoSi, true)),
                        }),
                        Some(HeaderValue::from(seconds)),
                    )
                }
                None => (Some(QuotaResetBody { resets_at: None }), None),
            }
        } else {
            (
                None,
                self.retry_after_ms
                    .map(|ms| HeaderValue::from(retry_after_secs(ms))),
            )
        };
        self.log_internal(request_id.as_deref());
        let details = self.details.as_deref();
        let (status, code, detail) = self.public_view(credential_put);
        let errors = self.field.as_deref().map(|issue| {
            [ProblemFieldError {
                field: &issue.field,
                code: issue.code,
                message: &issue.message,
            }]
        });
        let problem = Problem {
            kind: type_uri(code),
            title: status.canonical_reason().unwrap_or(code),
            status: status.as_u16(),
            code,
            detail,
            instance: instance.as_deref(),
            trace_id: request_id.as_deref(),
            errors,
            engine_code: self.engine_code,
            expected: details.and_then(|detail| detail.expected.as_deref()),
            actual: details.and_then(|detail| detail.actual.as_deref()),
            lifecycle_reason: details.and_then(|detail| detail.lifecycle_reason),
            receipt,
            quota_reset,
        };
        let mut response = (status, Json(problem)).into_response();
        response.headers_mut().insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/problem+json"),
        );
        if let Some((id, receipt)) = self.receipt.map(|boxed| *boxed) {
            set_request_id(response.headers_mut(), id);
            response.extensions_mut().insert(receipt);
        }
        if let Some(value) = retry_after.filter(|_| {
            !credential_put
                || matches!(
                    response.status(),
                    StatusCode::TOO_MANY_REQUESTS | StatusCode::SERVICE_UNAVAILABLE
                )
        }) {
            response.headers_mut().insert(header::RETRY_AFTER, value);
        }
        response
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use brain_db_sdk::wire::types::{ErrorCodeWire, ErrorResponse};

    fn server(category: ErrorCategoryWire, message: &str) -> BrainError {
        BrainError::from_server(ErrorResponse {
            code: ErrorCodeWire::PermissionDenied,
            category,
            message: message.to_string(),
            details: None,
            retry_after_ms: None,
        })
    }

    fn server_with_code(
        code: ErrorCodeWire,
        category: ErrorCategoryWire,
        message: &str,
    ) -> BrainError {
        BrainError::from_server(ErrorResponse {
            code,
            category,
            message: message.to_string(),
            details: None,
            retry_after_ms: None,
        })
    }

    fn server_with_details(
        code: ErrorCodeWire,
        category: ErrorCategoryWire,
        message: &str,
        details: brain_db_sdk::wire::types::ErrorDetails,
        retry_after_ms: Option<u32>,
    ) -> BrainError {
        BrainError::from_server(ErrorResponse {
            code,
            category,
            message: message.to_string(),
            details: Some(details),
            retry_after_ms,
        })
    }

    #[tokio::test]
    async fn credential_put_reply_redacts_store_failure_in_the_problem() {
        let error = server_with_code(
            ErrorCodeWire::Internal,
            ErrorCategoryWire::Internal,
            "credential store: private storage detail",
        );
        assert_eq!(ApiError::from_brain(&error).code, "engine.error");
        let response = REQUEST_ID
            .scope("credential-put-1".into(), async {
                ApiError::from_llm_credential_put(&error).into_response()
            })
            .await;
        assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
        assert!(!response.headers().contains_key(header::RETRY_AFTER));
        let bytes = axum::body::to_bytes(response.into_body(), 4096)
            .await
            .expect("read error body");
        let body: serde_json::Value = serde_json::from_slice(&bytes).expect("error JSON");
        assert_eq!(
            body,
            serde_json::json!({
                "type": "https://errors.arc-labs.ai/llm-credential/store-failed",
                "title": "Bad Gateway",
                "status": 502,
                "code": "llm_credential.store_failed",
                "detail": "the memory engine returned an error",
                "trace_id": "credential-put-1",
                "engine_code": "internal"
            })
        );
    }

    async fn problem_of(error: ApiError) -> (StatusCode, axum::http::HeaderMap, serde_json::Value) {
        let response = error.into_response();
        let status = response.status();
        let headers = response.headers().clone();
        let bytes = axum::body::to_bytes(response.into_body(), 4096)
            .await
            .expect("read error body");
        let body = serde_json::from_slice(&bytes).expect("problem JSON");
        (status, headers, body)
    }

    #[tokio::test]
    async fn monthly_quota_reset_body_and_header_describe_the_same_instant() {
        use chrono::TimeDelta;

        for offset in [
            TimeDelta::days(30) + TimeDelta::milliseconds(500),
            TimeDelta::days(-1),
        ] {
            let reset_at = DateTime::<Utc>::from(std::time::SystemTime::now()) + offset;
            let before = DateTime::<Utc>::from(std::time::SystemTime::now());
            let (status, headers, body) = problem_of(ApiError::quota_exceeded_at(
                "monthly allowance spent",
                reset_at,
            ))
            .await;
            let after = DateTime::<Utc>::from(std::time::SystemTime::now());

            assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
            assert_eq!(body["code"], "quota.exceeded", "{body}");
            let parsed = DateTime::parse_from_rfc3339(
                body["resets_at"].as_str().expect("reset time string"),
            )
            .expect("RFC 3339 reset")
            .to_utc();
            assert_eq!(parsed, reset_at);
            let seconds: i64 = headers[header::RETRY_AFTER]
                .to_str()
                .expect("retry header text")
                .parse()
                .expect("integer retry seconds");
            let expected_at = |now: DateTime<Utc>| {
                let nanos = (parsed - now)
                    .num_nanoseconds()
                    .expect("fixture offset fits in nanoseconds")
                    .max(0);
                (nanos + 999_999_999) / 1_000_000_000
            };
            assert!((expected_at(after)..=expected_at(before)).contains(&seconds));
        }
    }

    #[tokio::test]
    async fn monthly_quota_reset_omits_the_header_when_the_reset_is_unknown() {
        for error in [
            ApiError::quota_exceeded("monthly allowance spent"),
            ApiError::quota_exceeded_at("monthly allowance spent", DateTime::<Utc>::MAX_UTC),
        ] {
            let (status, headers, body) = problem_of(error).await;

            assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
            assert_eq!(body["code"], "quota.exceeded", "{body}");
            assert_eq!(body.get("resets_at"), Some(&serde_json::Value::Null));
            assert!(!headers.contains_key(header::RETRY_AFTER));
        }
    }

    /// A space held above its processing-lag budget past the write's deadline
    /// is refused as overloaded: a retryable 503 whose `Retry-After` is the
    /// engine's hint in whole seconds, rounded up and never zero.
    #[tokio::test]
    async fn processing_lag_overload_is_a_503_with_retry_after_in_whole_seconds() {
        for (hint_ms, seconds) in [(1, "1"), (100, "1"), (1_500, "2"), (60_000, "60")] {
            let error = BrainError::from_server(ErrorResponse {
                code: ErrorCodeWire::Overloaded,
                category: ErrorCategoryWire::Unavailable,
                message: "overloaded: space processing lag exceeds its budget".to_string(),
                details: None,
                retry_after_ms: Some(hint_ms),
            });
            let mapped = ApiError::from_brain(&error);
            assert_eq!(mapped.retry_after_ms, Some(hint_ms));
            let (status, headers, body) = problem_of(mapped).await;
            assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
            assert_eq!(body["engine_code"], "overloaded", "{body}");
            assert_eq!(headers[header::RETRY_AFTER], seconds, "{hint_ms} ms");
        }
    }

    #[tokio::test]
    async fn a_reset_instant_is_rendered_only_on_quota_exceeded() {
        let (_, headers, body) =
            problem_of(ApiError::rate_limited("slow down").with_retry_after_ms(Some(1500))).await;
        assert!(body.get("resets_at").is_none(), "{body}");
        assert_eq!(headers[header::RETRY_AFTER], "2");
    }

    #[test]
    fn credential_put_reply_preserves_other_mappings() {
        for error in [
            server_with_code(
                ErrorCodeWire::InvalidArgument,
                ErrorCategoryWire::Validation,
                "credential store capability is disabled",
            ),
            server_with_code(
                ErrorCodeWire::PermissionDenied,
                ErrorCategoryWire::Authorization,
                "credential write refused",
            ),
            server_with_code(
                ErrorCodeWire::Overloaded,
                ErrorCategoryWire::Unavailable,
                "credential store is busy",
            ),
            server_with_code(
                ErrorCodeWire::StorageError,
                ErrorCategoryWire::Internal,
                "distinct storage fault",
            ),
            server_with_code(
                ErrorCodeWire::Internal,
                ErrorCategoryWire::Protocol,
                "native protocol fault",
            ),
            BrainError::Closed,
            BrainError::Protocol("invalid native reply".into()),
        ] {
            let expected = ApiError::from_brain(&error);
            let actual = ApiError::from_llm_credential_put(&error);
            assert_eq!(actual.status, expected.status);
            assert_eq!(actual.code, expected.code);
            assert_eq!(actual.message, expected.message);
            assert_eq!(actual.internal, expected.internal);
            assert_eq!(actual.engine_code, expected.engine_code);
            assert_eq!(actual.retry_after_ms, expected.retry_after_ms);
        }
    }

    #[test]
    fn a_missing_llm_credential_is_a_409_not_a_503() {
        // The status choice is the contract. Every SDK's retry list is
        // `(0, 503)`, so mapping this to 503 would make clients retry forever
        // against a tenant that has simply not registered a provider key.
        let err = ApiError::from_brain(&server_with_code(
            ErrorCodeWire::LlmCredentialMissing,
            ErrorCategoryWire::Conflict,
            "no provider key registered for acme",
        ));
        assert_eq!(err.status(), StatusCode::CONFLICT);
        assert_eq!(err.code, "llm_credential.missing");
        assert_eq!(err.message(), "no provider key registered for acme");
        assert!(
            err.internal.is_none(),
            "this is about the caller's workspace, not the edge's own trouble"
        );
    }

    #[test]
    fn a_transient_credential_failure_is_a_503_so_clients_retry() {
        let err = ApiError::from_brain(&server_with_code(
            ErrorCodeWire::LlmCredentialUnavailable,
            ErrorCategoryWire::Unavailable,
            "credential store briefly unreachable",
        ));
        assert_eq!(err.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(err.code, "llm_credential.unavailable");
    }

    #[test]
    fn an_ordinary_conflict_is_not_reported_as_a_missing_credential() {
        // `Conflict` also covers idempotency conflicts. Matching on category
        // alone would tell operators to configure a key they already have.
        let err = ApiError::from_brain(&server_with_code(
            ErrorCodeWire::IdempotencyConflict,
            ErrorCategoryWire::Conflict,
            "same request id, different body",
        ));
        assert_eq!(err.status(), StatusCode::CONFLICT);
        assert_eq!(err.code, "resource.conflict");
    }

    #[test]
    fn a_4xx_returns_the_engine_message_because_it_is_about_this_request() {
        // Validation / not-found / conflict describe what the caller asked for,
        // so withholding the detail would only make the API harder to use.
        let err = ApiError::from_brain(&server(ErrorCategoryWire::Validation, "k must be 1..=100"));
        assert_eq!(err.status(), StatusCode::BAD_REQUEST);
        assert_eq!(err.message(), "k must be 1..=100");
        assert!(err.internal.is_none(), "nothing to withhold on a 4xx");
    }

    #[test]
    fn a_5xx_withholds_the_engine_message() {
        // `Internal` is the engine reporting its own trouble. Forwarding that
        // text tells the caller about the edge's conversation with its
        // database rather than about their request.
        let err = ApiError::from_brain(&server(
            ErrorCategoryWire::Internal,
            "shard 7 wal replay failed at lsn 918273",
        ));
        assert_eq!(err.status(), StatusCode::BAD_GATEWAY);
        assert!(
            !err.message().contains("shard 7") && !err.message().contains("lsn"),
            "internal state must not reach the caller, got: {}",
            err.message()
        );
        // Withheld, not discarded: it is logged with the request id.
        assert!(
            err.internal
                .as_deref()
                .unwrap_or_default()
                .contains("wal replay failed"),
            "the detail must still be available to the log"
        );
    }

    #[test]
    fn a_transport_fault_withholds_the_os_error() {
        // The OS text describes the edge's own connectivity to its backend.
        let err = ApiError::from_brain(&BrainError::Io(std::io::Error::from(
            std::io::ErrorKind::ConnectionRefused,
        )));
        assert_eq!(err.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert!(
            !err.message().to_lowercase().contains("refused"),
            "the OS error must not reach the caller, got: {}",
            err.message()
        );
        assert!(err.internal.is_some(), "and must still reach the log");
    }

    #[test]
    fn a_protocol_fault_withholds_the_protocol_detail() {
        // Frame-codec faults and protocol violations are entirely about the
        // edge↔Brain link; a caller can do nothing with them.
        let err = ApiError::from_brain(&BrainError::Protocol(
            "expected WELCOME on stream 0, got 0x00FF".to_string(),
        ));
        assert_eq!(err.status(), StatusCode::BAD_GATEWAY);
        assert!(
            !err.message().contains("WELCOME") && !err.message().contains("0x00FF"),
            "protocol internals must not reach the caller, got: {}",
            err.message()
        );
        assert!(err.internal.is_some());
    }

    #[test]
    fn every_5xx_arm_withholds_something_and_every_4xx_arm_does_not() {
        // Exhaustive over the category table, so a new arm cannot be added
        // without a decision being made about what the caller is told.
        let categories = [
            ErrorCategoryWire::Protocol,
            ErrorCategoryWire::Authentication,
            ErrorCategoryWire::Authorization,
            ErrorCategoryWire::Validation,
            ErrorCategoryWire::NotFound,
            ErrorCategoryWire::Conflict,
            ErrorCategoryWire::ResourceExhausted,
            ErrorCategoryWire::Internal,
            ErrorCategoryWire::Unavailable,
            ErrorCategoryWire::OperatorIntervention,
        ];
        for category in categories {
            let err = ApiError::from_brain(&server(category, "engine detail"));
            assert_eq!(
                err.status().is_server_error(),
                err.internal.is_some(),
                "{category:?}: a 5xx must withhold, a 4xx must not"
            );
        }
    }

    #[test]
    fn a_faulted_space_is_a_502_without_a_retry_hint_from_the_first_call() {
        let err = ApiError::from_brain(&BrainError::from_server(ErrorResponse {
            code: ErrorCodeWire::UnrecoverableInternal,
            category: ErrorCategoryWire::OperatorIntervention,
            message: "this space's storage failed its repair check".to_string(),
            details: None,
            retry_after_ms: Some(1_000),
        }));
        assert_eq!(err.status(), StatusCode::BAD_GATEWAY);
        assert_eq!(err.code, "engine.operator_intervention");
        assert_eq!(err.engine_code, Some("unrecoverable_internal"));
        assert_eq!(err.retry_after_ms, None);
        let response = err.into_response();
        assert!(response.headers().get(header::RETRY_AFTER).is_none());
    }

    #[test]
    fn an_embedding_endpoint_in_another_vector_space_is_a_502_naming_the_mismatch() {
        let err = ApiError::from_brain(&BrainError::from_server(ErrorResponse {
            code: ErrorCodeWire::VectorSpaceMismatch,
            category: ErrorCategoryWire::OperatorIntervention,
            message: "the embedding endpoint answers in another vector space".to_string(),
            details: None,
            retry_after_ms: None,
        }));
        assert_eq!(err.status(), StatusCode::BAD_GATEWAY);
        assert_eq!(err.code, "engine.operator_intervention");
        assert_eq!(err.engine_code, Some("vector_space_mismatch"));
        assert_eq!(err.retry_after_ms, None);
    }

    #[test]
    fn resource_exhaustion_distinguishes_rate_limit_from_capacity() {
        let limited = ApiError::from_brain(&server_with_code(
            ErrorCodeWire::RateLimited,
            ErrorCategoryWire::ResourceExhausted,
            "slow down",
        ));
        assert_eq!(limited.status(), StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(limited.code, "rate_limited");
        assert_eq!(limited.message(), "slow down");
        assert!(limited.internal.is_none());

        let capacity = ApiError::from_brain(&server_with_code(
            ErrorCodeWire::OutOfDisk,
            ErrorCategoryWire::ResourceExhausted,
            "disk full",
        ));
        assert_eq!(capacity.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(capacity.code, "engine.unavailable");
        assert!(capacity.internal.is_some());
    }

    /// Brain's refusals of the graph and statement edits an exact space does
    /// not record, verbatim.
    const EXACT_SPACE_REFUSALS: [&str; 10] = [
        "ENTITY_UPDATE is not supported on an exact space: its graph is written by extraction, ENTITY_CREATE and RELATION_CREATE",
        "ENTITY_RENAME is not supported on an exact space: its graph is written by extraction, ENTITY_CREATE and RELATION_CREATE",
        "ENTITY_MERGE is not supported on an exact space: its graph is written by extraction, ENTITY_CREATE and RELATION_CREATE",
        "ENTITY_UNMERGE is not supported on an exact space: its graph is written by extraction, ENTITY_CREATE and RELATION_CREATE",
        "ENTITY_TOMBSTONE is not supported on an exact space: its graph is written by extraction, ENTITY_CREATE and RELATION_CREATE",
        "RELATION_SUPERSEDE is not supported on an exact space: its graph is written by extraction, ENTITY_CREATE and RELATION_CREATE",
        "RELATION_TOMBSTONE is not supported on an exact space: its graph is written by extraction, ENTITY_CREATE and RELATION_CREATE",
        "STATEMENT_SUPERSEDE is not supported on an exact space: its claims are read through STATEMENT_GET, STATEMENT_LIST, STATEMENT_HISTORY and RECALL",
        "STATEMENT_TOMBSTONE is not supported on an exact space: its claims are read through STATEMENT_GET, STATEMENT_LIST, STATEMENT_HISTORY and RECALL",
        "RELATION_CREATE properties are not supported on an exact space",
    ];

    #[test]
    fn an_exact_space_refusal_is_a_400_carrying_the_engine_message() {
        // The refusal is about the operation the caller chose, so the caller
        // is told which operation and why, with the exact engine code.
        for message in EXACT_SPACE_REFUSALS {
            let err = ApiError::from_brain(&server_with_code(
                ErrorCodeWire::InvalidArgument,
                ErrorCategoryWire::Validation,
                message,
            ));
            assert_eq!(err.status(), StatusCode::BAD_REQUEST, "{message}");
            assert_eq!(err.code, "request.invalid", "{message}");
            assert_eq!(err.message(), message);
            assert_eq!(err.engine_code, Some("invalid_argument"), "{message}");
            assert!(err.internal.is_none(), "{message}: nothing is withheld");
            assert!(err.details.is_none(), "{message}: no field named");
        }
    }

    #[test]
    fn a_never_created_space_is_a_400_and_a_missing_resource_is_a_404() {
        // A read or write against a space that was never created is a
        // request the caller must change (create the space first), not a
        // resource that is absent, so it is a 400 and keeps the message.
        let message =
            "space not found: this space was never created; create it with SPACE_CREATE first";
        let missing_space = ApiError::from_brain(&server_with_code(
            ErrorCodeWire::InvalidArgument,
            ErrorCategoryWire::Validation,
            message,
        ));
        assert_eq!(missing_space.status(), StatusCode::BAD_REQUEST);
        assert_eq!(missing_space.code, "request.invalid");
        assert_eq!(missing_space.message(), message);
        assert_eq!(missing_space.engine_code, Some("invalid_argument"));

        let missing_row = ApiError::from_brain(&server_with_code(
            ErrorCodeWire::MemoryNotFound,
            ErrorCategoryWire::NotFound,
            "memory 99 does not exist",
        ));
        assert_eq!(missing_row.status(), StatusCode::NOT_FOUND);
        assert_eq!(missing_row.code, "resource.not_found");
        assert_eq!(missing_row.message(), "memory 99 does not exist");
        assert_eq!(missing_row.engine_code, Some("memory_not_found"));
    }

    #[tokio::test]
    async fn a_4xx_body_carries_the_engine_code_and_no_request_id() {
        let err = ApiError::from_brain(&server_with_code(
            ErrorCodeWire::InvalidArgument,
            ErrorCategoryWire::Validation,
            EXACT_SPACE_REFUSALS[0],
        ));
        let response = err.into_response();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let bytes = axum::body::to_bytes(response.into_body(), 64 * 1024)
            .await
            .expect("read body");
        let body: serde_json::Value = serde_json::from_slice(&bytes).expect("body is json");
        assert_eq!(body["code"], "request.invalid");
        assert_eq!(body["type"], "https://errors.arc-labs.ai/request/invalid");
        assert_eq!(body["detail"], EXACT_SPACE_REFUSALS[0]);
        assert_eq!(body["engine_code"], "invalid_argument");
        assert!(body.get("request_id").is_none(), "{body}");
        assert!(body.get("errors").is_none(), "{body}");
    }

    async fn routed_problem(
        method: axum::http::Method,
        request_id: Option<&str>,
        error: fn() -> ApiError,
    ) -> (StatusCode, axum::http::HeaderMap, serde_json::Value) {
        use tower::ServiceExt;

        let handler = move || async move { error() };
        let app = axum::Router::new()
            .route("/v1/things/{id}", axum::routing::get(handler))
            .route("/v1/llm-credential", axum::routing::put(handler))
            .route_layer(axum::middleware::from_fn(problem_context));
        let uri = if method == axum::http::Method::PUT {
            "/v1/llm-credential"
        } else {
            "/v1/things/private-id?q=1"
        };
        let mut request = axum::http::Request::builder().method(method).uri(uri);
        if let Some(value) = request_id {
            request = request.header(crate::REQUEST_ID_HEADER, value);
        }
        let response = app
            .oneshot(request.body(axum::body::Body::empty()).expect("request"))
            .await
            .expect("routed");
        let status = response.status();
        let headers = response.headers().clone();
        let bytes = axum::body::to_bytes(response.into_body(), 4096)
            .await
            .expect("read error body");
        (
            status,
            headers,
            serde_json::from_slice(&bytes).expect("problem JSON"),
        )
    }

    #[tokio::test]
    async fn every_routed_refusal_is_a_standard_problem() {
        let (status, headers, body) =
            routed_problem(axum::http::Method::GET, Some("rid-1"), || {
                ApiError::not_found("no such thing")
            })
            .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(headers[header::CONTENT_TYPE], "application/problem+json");
        assert_eq!(
            body,
            serde_json::json!({
                "type": "https://errors.arc-labs.ai/resource/not-found",
                "title": "Not Found",
                "status": 404,
                "code": "resource.not_found",
                "detail": "no such thing",
                "instance": "/v1/things/{id}",
                "trace_id": "rid-1"
            })
        );
    }

    #[tokio::test]
    async fn a_refusal_without_a_request_id_is_given_one_and_echoes_it() {
        let (_, headers, body) = routed_problem(axum::http::Method::GET, None, || {
            ApiError::llm_credential_missing("no provider key")
        })
        .await;
        let echoed = headers[crate::REQUEST_ID_HEADER].to_str().expect("id text");
        assert_ne!(echoed, "");
        assert_eq!(body["trace_id"], echoed);
        assert_eq!(body["code"], "llm_credential.missing");
    }

    #[tokio::test]
    async fn a_credential_put_in_a_namespace_without_a_space_is_a_409() {
        let (status, _, body) = routed_problem(axum::http::Method::PUT, Some("rid-2"), || {
            ApiError::from_llm_credential_put(&server_with_code(
                ErrorCodeWire::InvalidArgument,
                ErrorCategoryWire::Validation,
                "space not found: this space was never created; create it with SPACE_CREATE first",
            ))
        })
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(body["code"], "space.not_created");
        assert_eq!(body["instance"], "/v1/llm-credential");
        assert!(
            body["detail"]
                .as_str()
                .is_some_and(|detail| detail.contains("create a space")),
            "{body}"
        );
    }

    #[tokio::test]
    async fn a_credential_put_argument_refusal_stays_redacted() {
        let (status, _, body) = routed_problem(axum::http::Method::PUT, Some("rid-3"), || {
            ApiError::from_llm_credential_put(&server_with_code(
                ErrorCodeWire::InvalidArgument,
                ErrorCategoryWire::Validation,
                "api key sk-secret is malformed",
            ))
        })
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(body["code"], "validation.failed");
        assert_eq!(body["detail"], "invalid credential input");
        assert!(body.get("errors").is_none(), "{body}");
    }

    #[test]
    fn retry_after_conversion_rounds_up_and_never_returns_zero() {
        assert_eq!(retry_after_secs(1), 1);
        assert_eq!(retry_after_secs(1000), 1);
        assert_eq!(retry_after_secs(1001), 2);
        assert_eq!(retry_after_secs(0), 1);
    }

    #[tokio::test]
    async fn memories_lifecycle_problems_use_typed_native_codes() {
        for (reason, name) in [
            (
                MemoryLifecycleReason::AlreadySuperseded,
                "already_superseded",
            ),
            (MemoryLifecycleReason::Forgotten, "forgotten"),
            (MemoryLifecycleReason::HardForgotten, "hard_forgotten"),
            (
                MemoryLifecycleReason::RestoreWindowClosed,
                "restore_window_closed",
            ),
        ] {
            let error = server_with_details(
                ErrorCodeWire::TransactionConflict,
                ErrorCategoryWire::Conflict,
                "memory lifecycle conflict",
                brain_db_sdk::wire::types::ErrorDetails {
                    field: None,
                    expected: None,
                    actual: None,
                    lifecycle_reason: Some(reason),
                },
                None,
            );
            let response = ApiError::from_brain(&error).into_response();
            assert_eq!(response.status(), StatusCode::CONFLICT);
            let bytes = axum::body::to_bytes(response.into_body(), 64 * 1024)
                .await
                .expect("read body");
            let body: serde_json::Value = serde_json::from_slice(&bytes).expect("body is json");
            assert_eq!(body["code"], format!("memory.{name}"));
            assert_eq!(body["lifecycle_reason"], name);
            assert_eq!(body["engine_code"], "transaction_conflict");
            assert_eq!(body["detail"], "memory lifecycle conflict");
        }
    }

    #[tokio::test]
    async fn memories_lifecycle_problems_preserve_generic_conflicts() {
        let ordinary = server_with_code(
            ErrorCodeWire::TransactionConflict,
            ErrorCategoryWire::Conflict,
            "transaction conflict",
        );
        let with_reason = |code, category, retry_after_ms| {
            server_with_details(
                code,
                category,
                "engine refusal",
                brain_db_sdk::wire::types::ErrorDetails {
                    field: None,
                    expected: None,
                    actual: None,
                    lifecycle_reason: Some(MemoryLifecycleReason::Forgotten),
                },
                retry_after_ms,
            )
        };
        let idempotency = with_reason(
            ErrorCodeWire::IdempotencyConflict,
            ErrorCategoryWire::Conflict,
            None,
        );
        let missing = with_reason(
            ErrorCodeWire::MemoryNotFound,
            ErrorCategoryWire::NotFound,
            None,
        );
        let unavailable = with_reason(
            ErrorCodeWire::ShardUnavailable,
            ErrorCategoryWire::Unavailable,
            Some(1500),
        );

        for (error, status, code, retry_after) in [
            (ordinary, StatusCode::CONFLICT, "resource.conflict", None),
            (idempotency, StatusCode::CONFLICT, "resource.conflict", None),
            (missing, StatusCode::NOT_FOUND, "resource.not_found", None),
            (
                unavailable,
                StatusCode::SERVICE_UNAVAILABLE,
                "engine.unavailable",
                Some("2"),
            ),
            (
                BrainError::Timeout(std::time::Duration::from_secs(1)),
                StatusCode::SERVICE_UNAVAILABLE,
                "engine.unavailable",
                None,
            ),
            (
                BrainError::Closed,
                StatusCode::SERVICE_UNAVAILABLE,
                "engine.unavailable",
                None,
            ),
        ] {
            let response = ApiError::from_brain(&error).into_response();
            assert_eq!(response.status(), status);
            assert_eq!(
                response.headers().get(header::RETRY_AFTER),
                retry_after.map(HeaderValue::from_static).as_ref(),
            );
            let bytes = axum::body::to_bytes(response.into_body(), 64 * 1024)
                .await
                .expect("read body");
            let body: serde_json::Value = serde_json::from_slice(&bytes).expect("body is json");
            assert_eq!(body["code"], code);
        }
    }

    #[tokio::test]
    async fn details_and_retry_hint_reach_the_error_response() {
        let err = ApiError::from_brain(&server_with_details(
            ErrorCodeWire::InvalidArgument,
            ErrorCategoryWire::Validation,
            "text has the wrong length",
            brain_db_sdk::wire::types::ErrorDetails {
                field: Some("text".into()),
                expected: Some("384".into()),
                actual: Some("768".into()),
                lifecycle_reason: None,
            },
            Some(1500),
        ));
        assert_eq!(err.retry_after_ms, Some(1500));
        let response = err.into_response();
        assert_eq!(response.headers()[header::RETRY_AFTER], "2");
        let bytes = axum::body::to_bytes(response.into_body(), 64 * 1024)
            .await
            .expect("read body");
        let body: serde_json::Value = serde_json::from_slice(&bytes).expect("body is json");
        assert_eq!(body["expected"], "384");
        assert_eq!(body["actual"], "768");
        assert_eq!(body["engine_code"], "invalid_argument");
    }
}
