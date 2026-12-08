//! Session-lifecycle handlers: provision / list / erase.
//!
//! Scoped to the caller's effective space like the space verbs, but a session
//! has an id of its own, so create and delete name one.

use std::time::Instant;

use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::Json;

use crate::app::extract::{ApiJson, ApiQuery};
use crate::dto::session::{
    CreateSessionBody, DeleteSessionQuery, ListSessionsQuery, ListSessionsResponseDto,
    SessionErasedDto, SessionProvisionDto, delete_session_request,
};
use crate::error::ApiError;
use crate::port::{Op, Outcome};
use crate::state::EdgeState;

/// `POST /v1/sessions` — provision a session in the caller's space
/// (`SESSION_CREATE`). Idempotent on the client-chosen id; `201` on a real
/// create, `200` otherwise.
pub async fn create(
    State(state): State<EdgeState>,
    headers: HeaderMap,
    ApiJson(body): ApiJson<CreateSessionBody>,
) -> Result<(StatusCode, Json<SessionProvisionDto>), ApiError> {
    let mut req = body.to_request();
    let ident = state.resolve(&headers).await?;
    state.admit(Op::CreateSession, &ident).await?;
    ident.scope(&mut req);
    let client = state.client_for(&ident.credential).await?;

    let started = Instant::now();
    let out = client.create_session(&req).await;
    state.record(
        Op::CreateSession,
        &ident,
        Outcome::of(&out),
        started.elapsed(),
    );
    let resp = out.map_err(|e| ApiError::from_brain(&e))?;
    let status = if resp.created {
        StatusCode::CREATED
    } else {
        StatusCode::OK
    };
    Ok((
        status,
        Json(SessionProvisionDto::for_identity(&ident, resp)),
    ))
}

/// `GET /v1/sessions` — the sessions in the caller's space (`SESSION_LIST`).
pub async fn list(
    State(state): State<EdgeState>,
    headers: HeaderMap,
    ApiQuery(query): ApiQuery<ListSessionsQuery>,
) -> Result<Json<ListSessionsResponseDto>, ApiError> {
    let mut req = query.to_request();
    let ident = state.resolve(&headers).await?;
    state.admit(Op::ListSessions, &ident).await?;
    ident.scope(&mut req);
    let client = state.client_for(&ident.credential).await?;

    let started = Instant::now();
    let out = client.list_sessions(&req).await;
    state.record(
        Op::ListSessions,
        &ident,
        Outcome::of(&out),
        started.elapsed(),
    );
    let resp = out.map_err(|e| ApiError::from_brain(&e))?;
    Ok(Json(ListSessionsResponseDto::for_identity(&ident, resp)))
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
) -> Result<Json<SessionErasedDto>, ApiError> {
    let mut req = delete_session_request(id, &query);
    let ident = state.resolve(&headers).await?;
    state.admit(Op::DeleteSession, &ident).await?;
    ident.scope(&mut req);
    let client = state.client_for(&ident.credential).await?;

    let started = Instant::now();
    let out = client.delete_session(&req).await;
    state.record(
        Op::DeleteSession,
        &ident,
        Outcome::of(&out),
        started.elapsed(),
    );
    let resp = out.map_err(|e| ApiError::from_brain(&e))?;
    Ok(Json(SessionErasedDto::for_identity(&ident, resp)))
}
