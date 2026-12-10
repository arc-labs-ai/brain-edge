//! Translation between HTTP headers and Brain operation envelopes.

use axum::Json;
use axum::http::{HeaderMap, HeaderValue};
use axum::response::{IntoResponse, Response};
use brain_db_sdk::{
    Answered, BrainError, CallOptions, ConnectionInfo, Receipt, ServerRequestId, TraceContext,
};
use serde::Serialize;

use crate::{ApiError, ResolvedCredential};

/// Resolve transport headers against the effective Brain identity.
pub fn call_options(
    headers: &HeaderMap,
    identity: &ResolvedCredential,
    connection: &ConnectionInfo,
) -> Result<CallOptions, ApiError> {
    let idempotency_key = if let Some(key) = headers.get("idempotency-key") {
        let bytes = key.as_bytes();
        if bytes.is_empty() || bytes.len() > 255 || !bytes.iter().all(u8::is_ascii_graphic) {
            return Err(ApiError::bad_request(
                "Idempotency-Key must contain 1–255 visible ASCII bytes",
            ));
        }
        let key = key
            .to_str()
            .map_err(|_| ApiError::bad_request("invalid Idempotency-Key"))?;
        let storage_id = crate::dto::uuid_string(&identity.space_id(connection));
        Some(brain_db_sdk::idempotency::native_key(
            identity.namespace(connection),
            identity.space_name().unwrap_or(&storage_id),
            key,
        ))
    } else {
        None
    };
    let trace_context = headers.get("traceparent").map(|parent| {
        let bytes = parent.as_bytes();
        let traceparent = if bytes.is_ascii() {
            bytes.try_into().unwrap_or([b'0'; 55])
        } else {
            [b'0'; 55]
        };
        let tracestate = headers
            .get("tracestate")
            .filter(|state| state.as_bytes().len() <= 512)
            .and_then(|state| state.to_str().ok())
            .map(str::to_owned);
        TraceContext {
            traceparent,
            tracestate,
        }
    });
    Ok(CallOptions {
        idempotency_key,
        trace_context,
    })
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
#[derive(Debug)]
pub struct ReceiptJson<T> {
    value: T,
    metadata: Metadata,
}

#[derive(Serialize)]
struct Body<'a, T> {
    #[serde(flatten)]
    value: T,
    receipt: &'a Receipt,
    #[serde(skip_serializing_if = "Option::is_none")]
    trace_id: Option<String>,
}

impl<T: Serialize> IntoResponse for ReceiptJson<T> {
    fn into_response(self) -> Response {
        let mut response = Json(Body {
            value: self.value,
            receipt: &self.metadata.receipt,
            trace_id: self.metadata.trace_id.map(|id| crate::dto::hex_encode(&id)),
        })
        .into_response();
        self.metadata.apply_headers(response.headers_mut());
        response
    }
}
