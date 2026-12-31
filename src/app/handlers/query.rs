//! Query-plan introspection: explain / trace.
//!
//! Explain is free — Brain plans the query and returns the plan without
//! running it. Trace is not: it runs the query and reports what happened.
//! Two verbs rather than one with a flag, because the difference is whether
//! work is done.

use axum::extract::State;
use axum::http::HeaderMap;

use crate::app::extract::ApiJson;
use crate::app::telemetry::{ReceiptJson, call_options, split_answer};
use crate::dto::query::{QueryBody, QueryExplainResponseDto, QueryTraceResponseDto};
use crate::error::ApiError;
use crate::state::EdgeState;

/// `POST /v1/query/explain` — the plan Brain would run, and its estimated
/// cost (`QUERY_EXPLAIN`). Does not execute the query.
pub async fn explain(
    State(state): State<EdgeState>,
    headers: HeaderMap,
    ApiJson(body): ApiJson<QueryBody>,
) -> Result<ReceiptJson<QueryExplainResponseDto>, ApiError> {
    let mut req = body.to_explain().map_err(ApiError::bad_request)?;
    let ident = state.resolve(&headers).await?;
    ident.scope(&mut req);
    let client = state.client_for(&ident.credential).await?;

    let options = call_options(&headers, &ident, client.connection())?;
    let out = client.query_explain(&req, &options).await;
    let (resp, metadata) = split_answer(out)?;
    Ok(metadata.json(QueryExplainResponseDto::from(resp)))
}

/// `POST /v1/query/trace` — run the query and report what happened, with the
/// measured latency (`QUERY_TRACE`).
pub async fn trace(
    State(state): State<EdgeState>,
    headers: HeaderMap,
    ApiJson(body): ApiJson<QueryBody>,
) -> Result<ReceiptJson<QueryTraceResponseDto>, ApiError> {
    let mut req = body.to_trace().map_err(ApiError::bad_request)?;
    let ident = state.resolve(&headers).await?;
    ident.scope(&mut req);
    let client = state.client_for(&ident.credential).await?;

    let options = call_options(&headers, &ident, client.connection())?;
    let out = client.query_trace(&req, &options).await;
    let (resp, metadata) = split_answer(out)?;
    Ok(metadata.json(QueryTraceResponseDto::from(resp)))
}
