//! Session handlers in the caller's effective space.

use axum::Json;
use axum::extract::rejection::PathRejection;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use brain_db_sdk::wire::types::SessionGetRequest;

use crate::app::extract::{ApiJson, ApiQuery};
use crate::app::telemetry::{ReceiptJson, call_options, split_answer};
use crate::dto::DecimalU64;
use crate::dto::session::{
    CreateSessionBody, DeleteSessionQuery, ListSessionsQuery, ListSessionsResponseDto,
    SessionDetailDto, SessionErasedDto, SessionProvisionDto, delete_session_request,
};
use crate::error::ApiError;
use crate::state::EdgeState;

/// `POST /v1/sessions` — provision a session in the caller's space
/// (`SESSION_CREATE`). Idempotent on the client-chosen id; `201` on a real
/// create, `200` otherwise.
pub async fn create(
    State(state): State<EdgeState>,
    headers: HeaderMap,
    ApiJson(body): ApiJson<CreateSessionBody>,
) -> Result<(StatusCode, ReceiptJson<SessionProvisionDto>), ApiError> {
    let mut req = body.to_request();
    let ident = state.resolve(&headers).await?;
    ident.scope(&mut req);
    let client = state.client_for(&ident.credential).await?;

    let mut options = call_options(&headers, &ident, client.connection())?;
    options.idempotency_key = None;
    let out = client.create_session(&req, &options).await;
    let (resp, metadata) = split_answer(out)?;
    let status = if resp.created {
        StatusCode::CREATED
    } else {
        StatusCode::OK
    };
    Ok((
        status,
        metadata.json(SessionProvisionDto::for_identity(&ident, resp)),
    ))
}

/// `GET /v1/sessions` — one cursor page of the sessions in the caller's
/// space, most recently active first (`SESSION_LIST`).
pub async fn list(
    State(state): State<EdgeState>,
    headers: HeaderMap,
    ApiQuery(query): ApiQuery<ListSessionsQuery>,
) -> Result<Response, ApiError> {
    let mut req = query.into_request()?;
    let ident = state.resolve(&headers).await?;
    ident.scope(&mut req);
    let client = state.client_for(&ident.credential).await?;

    let options = call_options(&headers, &ident, client.connection())?;
    let (page, metadata) = split_answer(client.list_sessions(&req, &options).await)?;
    let mut response = Json(ListSessionsResponseDto::for_identity(&ident, page)).into_response();
    metadata.apply_headers(response.headers_mut());
    response.extensions_mut().insert(metadata.receipt().clone());
    Ok(response)
}

/// `GET /v1/sessions/{id}` — read one session in the caller's space (`SESSION_GET`).
pub async fn get(
    State(state): State<EdgeState>,
    headers: HeaderMap,
    path: Result<Path<String>, PathRejection>,
) -> Result<Response, ApiError> {
    let Path(id) =
        path.map_err(|_| ApiError::invalid_field("id", "must be a decimal session id"))?;
    let session_id = id
        .parse::<DecimalU64>()
        .map_err(|_| ApiError::invalid_field("id", "must be a decimal session id"))?
        .get();
    let ident = state.resolve(&headers).await?;
    let mut req = SessionGetRequest {
        session_id,
        act_as: None,
    };
    ident.scope(&mut req);
    let client = state.client_for(&ident.credential).await?;

    let options = call_options(&headers, &ident, client.connection())?;
    let (session, metadata) = split_answer(client.session_get(&req, &options).await)?;
    let mut response = Json(SessionDetailDto::from(session)).into_response();
    metadata.apply_headers(response.headers_mut());
    response.extensions_mut().insert(metadata.receipt().clone());
    Ok(response)
}

/// `DELETE /v1/sessions/{id}` — erase a session (`SESSION_DELETE`).
///
/// Soft by default; `?hard=true` is the irreversible form, which has to be
/// asked for by name rather than being what a bare DELETE does.
pub async fn delete(
    State(state): State<EdgeState>,
    headers: HeaderMap,
    Path(id): Path<u64>,
    ApiQuery(query): ApiQuery<DeleteSessionQuery>,
) -> Result<ReceiptJson<SessionErasedDto>, ApiError> {
    let mut req = delete_session_request(id, &query);
    let ident = state.resolve(&headers).await?;
    ident.scope(&mut req);
    let client = state.client_for(&ident.credential).await?;

    let mut options = call_options(&headers, &ident, client.connection())?;
    options.idempotency_key = None;
    let out = client.delete_session(&req, &options).await;
    let (resp, metadata) = split_answer(out)?;
    Ok(metadata.json(SessionErasedDto::for_identity(&ident, resp)))
}
