//! Translation between HTTP headers and Brain operation envelopes.

use axum::Json;
use axum::http::{HeaderMap, HeaderValue};
use axum::response::{IntoResponse, Response};
use brain_db_sdk::wire::types::ClientRequestId;
use brain_db_sdk::{
    Answered, BrainError, CallOptions, ConnectionInfo, Receipt, ServerRequestId, TraceContext,
};
use opentelemetry::trace::TraceContextExt;
use serde::Serialize;
use tracing_opentelemetry::OpenTelemetrySpanExt;

use crate::dto::receipt::ReceiptDto;
use crate::wire_text::{Hex, UuidText};
use crate::{ApiError, ResolvedCredential};

/// Resolve transport headers against the effective Brain identity.
pub fn call_options(
    headers: &HeaderMap,
    identity: &ResolvedCredential,
    connection: &ConnectionInfo,
) -> Result<CallOptions, ApiError> {
    call_options_with_client_request_id(headers, identity, connection, None)
}

/// Resolve transport headers and forward an explicitly supplied memory write ID.
pub fn call_options_with_client_request_id(
    headers: &HeaderMap,
    identity: &ResolvedCredential,
    connection: &ConnectionInfo,
    client_request_id: Option<ClientRequestId>,
) -> Result<CallOptions, ApiError> {
    let idempotency_key = if let Some(key) = headers.get("idempotency-key") {
        let bytes = key.as_bytes();
        if bytes.is_empty() || bytes.len() > 255 || !bytes.iter().all(u8::is_ascii_graphic) {
            return Err(ApiError::invalid_idempotency_key());
        }
        let key = key
            .to_str()
            .map_err(|_| ApiError::invalid_idempotency_key())?;
        let storage_id = UuidText::render(&identity.space_id(connection));
        Some(brain_db_sdk::idempotency::native_key(
            identity.namespace(connection),
            identity.space_name().unwrap_or(&storage_id),
            key,
        ))
    } else {
        None
    };
    let inbound = trace_context(headers)?;
    let trace_context = active_trace_context().or(inbound);
    Ok(CallOptions {
        idempotency_key,
        trace_context,
        client_request_id,
        timeout_ms: None,
    })
}

fn active_trace_context() -> Option<TraceContext> {
    let context = tracing::Span::current().context();
    let span = context.span();
    let ids = span.span_context();
    if !ids.is_valid() {
        return None;
    }

    let parent = format!(
        "00-{}-{}-{:02x}",
        ids.trace_id(),
        ids.span_id(),
        u8::from(ids.is_sampled())
    );
    let state = ids.trace_state().header();
    Some(TraceContext {
        traceparent: parent
            .into_bytes()
            .try_into()
            .expect("fixed-width W3C traceparent"),
        tracestate: (!state.is_empty()).then_some(state),
    })
}

fn trace_context(headers: &HeaderMap) -> Result<Option<TraceContext>, ApiError> {
    let state = headers.get("tracestate");
    let Some(parent) = headers.get("traceparent") else {
        return if state.is_some() {
            Err(ApiError::invalid_trace_context())
        } else {
            Ok(None)
        };
    };
    let traceparent: [u8; 55] = parent
        .as_bytes()
        .try_into()
        .map_err(|_| ApiError::invalid_trace_context())?;
    let trace_id = &traceparent[3..35];
    let parent_id = &traceparent[36..52];
    let flags = &traceparent[53..];
    if &traceparent[..3] != b"00-"
        || traceparent[35] != b'-'
        || traceparent[52] != b'-'
        || trace_id == b"00000000000000000000000000000000"
        || parent_id == b"0000000000000000"
        || ![trace_id, parent_id, flags]
            .into_iter()
            .flatten()
            .all(|byte| byte.is_ascii_digit() || matches!(byte, b'a'..=b'f'))
    {
        return Err(ApiError::invalid_trace_context());
    }
    let tracestate = state
        .map(|value| {
            let value = value
                .to_str()
                .map_err(|_| ApiError::invalid_trace_context())?;
            if value.len() > 512 {
                return Err(ApiError::invalid_trace_context());
            }
            Ok(value.to_owned())
        })
        .transpose()?;
    Ok(Some(TraceContext {
        traceparent,
        tracestate,
    }))
}

/// The operation metadata emitted alongside the translated body.
#[derive(Debug)]
pub struct Metadata {
    id: ServerRequestId,
    receipt: Receipt,
    trace_id: Option<[u8; 16]>,
}

impl Metadata {
    /// Wrap a translated JSON response.
    pub fn json<T>(self, value: T) -> ReceiptJson<T> {
        ReceiptJson {
            value,
            metadata: self,
        }
    }

    /// Add the operation metadata headers to a response.
    pub fn apply_headers(&self, headers: &mut HeaderMap) {
        set_request_id(headers, self.id);
    }

    /// The receipt for a streaming response's opening event.
    pub fn receipt(&self) -> &Receipt {
        &self.receipt
    }

    /// Attach the native receipt to a refusal translated from a successful wire response.
    pub fn refusal(self, error: ApiError) -> ApiError {
        error.with_receipt(self.id, self.receipt)
    }
}

/// Split the native body from its operation metadata.
pub fn split_answer<T>(answer: Result<Answered<T>, BrainError>) -> Result<(T, Metadata), ApiError> {
    let answer = answer.map_err(|error| ApiError::from_brain(&error))?;
    Ok((
        answer.value,
        Metadata {
            id: answer.server_request_id,
            receipt: answer.receipt,
            trace_id: answer.trace_id,
        },
    ))
}

/// Set the Brain request id on a response.
///
/// # Panics
/// Panics if the server request id formatter emits an invalid HTTP header value.
pub fn set_request_id(headers: &mut HeaderMap, id: ServerRequestId) {
    headers.insert(
        "brain-server-request-id",
        HeaderValue::from_bytes(id.to_string().as_bytes())
            .expect("server request id is lowercase hexadecimal"),
    );
}

/// A translated body with its native receipt.
///
/// The body reports the receipt as [`ReceiptDto`]; the native
/// [`Receipt`] rides on the response's extensions, so an in-process consumer
/// (the hosted gateway's metering) reads Brain's own record rather than
/// parsing the JSON.
#[derive(Debug)]
pub struct ReceiptJson<T> {
    value: T,
    metadata: Metadata,
}

#[derive(Serialize)]
struct Body<T> {
    #[serde(flatten)]
    value: T,
    receipt: ReceiptDto,
    #[serde(skip_serializing_if = "Option::is_none")]
    trace_id: Option<String>,
}

impl<T: Serialize> IntoResponse for ReceiptJson<T> {
    fn into_response(self) -> Response {
        let receipt = match ReceiptDto::try_from(&self.metadata.receipt) {
            Ok(receipt) => receipt,
            Err(error) => {
                let mut response = ApiError::from_brain(&error).into_response();
                self.metadata.apply_headers(response.headers_mut());
                return response;
            }
        };
        let mut response = Json(Body {
            value: self.value,
            receipt,
            trace_id: self.metadata.trace_id.map(|id| Hex::encode(&id)),
        })
        .into_response();
        self.metadata.apply_headers(response.headers_mut());
        response.extensions_mut().insert(self.metadata.receipt);
        response
    }
}
