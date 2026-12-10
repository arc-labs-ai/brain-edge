//! Statement-graph handlers: get / list, and the authoring half —
//! create / supersede / tombstone / retract / history.

use axum::extract::{Path, State};
use axum::http::HeaderMap;
use axum::http::StatusCode;

use crate::app::extract::{ApiJson, ApiQuery};
use crate::app::telemetry::{ReceiptJson, call_options, split_answer};
use crate::dto::statement::{
    CreateStatementBody, CreateStatementResponseDto, GetStatementQuery, ListStatementsQuery,
    ListStatementsResponseDto, RetractStatementResponseDto, StatementDetailDto,
    StatementHistoryQuery, StatementHistoryResponseDto, StatementRetireQuery,
    SupersedeStatementBody, SupersedeStatementResponseDto, TombstoneStatementResponseDto,
    get_request_from, split_list_frames,
};
use crate::error::ApiError;
use crate::state::EdgeState;

/// `GET /v1/statements/{id}` — fetch one statement by id.
pub async fn get(
    State(state): State<EdgeState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    ApiQuery(query): ApiQuery<GetStatementQuery>,
) -> Result<ReceiptJson<StatementDetailDto>, ApiError> {
    let mut req = get_request_from(&id, &query).map_err(ApiError::bad_request)?;
    let ident = state.resolve(&headers).await?;
    ident.scope(&mut req);
    let client = state.client_for(&ident.credential).await?;

    let options = call_options(&headers, &ident, client.connection())?;
    let out = client.get_statement(&req, &options).await;
    let (resp, metadata) = split_answer(out)?;

    Ok(metadata.json(StatementDetailDto::from(resp.statement)))
}

/// `GET /v1/statements` — enumerate statements in the caller's graph.
pub async fn list(
    State(state): State<EdgeState>,
    headers: HeaderMap,
    ApiQuery(query): ApiQuery<ListStatementsQuery>,
) -> Result<ReceiptJson<ListStatementsResponseDto>, ApiError> {
    let mut req = query.to_request().map_err(ApiError::bad_request)?;
    let ident = state.resolve(&headers).await?;
    ident.scope(&mut req);
    let client = state.client_for(&ident.credential).await?;

    // The streamed frames rather than the flattened views: the resume cursor
    // only exists on a frame, and without it a page past the first is
    // unreachable.
    let options = call_options(&headers, &ident, client.connection())?;
    let out = client.list_statements_frames(&req, &options).await;
    let (frames, metadata) = split_answer(out)?;
    let (views, next_cursor) = split_list_frames(frames);

    Ok(metadata.json(ListStatementsResponseDto::from_views(views, next_cursor)))
}

/// `POST /v1/statements` — assert a claim (`STATEMENT_CREATE`).
///
/// Brain may recognise the claim as a revision of an existing one and
/// supersede it automatically; `auto_superseded` says when it did, so a
/// caller is not left to discover that its "new" statement replaced something.
pub async fn create(
    State(state): State<EdgeState>,
    headers: HeaderMap,
    ApiJson(body): ApiJson<CreateStatementBody>,
) -> Result<(StatusCode, ReceiptJson<CreateStatementResponseDto>), ApiError> {
    let mut req = body.to_request().map_err(ApiError::bad_request)?;
    let ident = state.resolve(&headers).await?;
    ident.scope(&mut req);
    let client = state.client_for(&ident.credential).await?;

    let options = call_options(&headers, &ident, client.connection())?;
    let out = client.create_statement(&req, &options).await;
    let (resp, metadata) = split_answer(out)?;
    Ok((
        StatusCode::CREATED,
        metadata.json(CreateStatementResponseDto::from(resp)),
    ))
}

/// `POST /v1/statements/{id}/supersede` — replace a claim with a revised one
/// (`STATEMENT_SUPERSEDE`), keeping both and the link between them.
///
/// Refused with `400` in a space created with `SPACE_CREATE`: a created space's
/// claims are corrected by writing a new memory or creating a new statement.
pub async fn supersede(
    State(state): State<EdgeState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    ApiJson(body): ApiJson<SupersedeStatementBody>,
) -> Result<(StatusCode, ReceiptJson<SupersedeStatementResponseDto>), ApiError> {
    let mut req = body.to_request(&id).map_err(ApiError::bad_request)?;
    let ident = state.resolve(&headers).await?;
    ident.scope(&mut req);
    let client = state.client_for(&ident.credential).await?;

    let options = call_options(&headers, &ident, client.connection())?;
    let out = client.supersede_statement(&req, &options).await;
    let (resp, metadata) = split_answer(out)?;
    Ok((
        StatusCode::CREATED,
        metadata.json(SupersedeStatementResponseDto::from(resp)),
    ))
}

/// `DELETE /v1/statements/{id}` — retire a claim (`STATEMENT_TOMBSTONE`).
///
/// The row stays and reads stop returning it, which is what keeps anything
/// that referenced it interpretable. For withdrawing the content itself, see
/// `retract`.
///
/// Refused with `400` in a space created with `SPACE_CREATE`: a created space's
/// claims are corrected by writing a new memory or creating a new statement.
pub async fn tombstone(
    State(state): State<EdgeState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    ApiQuery(query): ApiQuery<StatementRetireQuery>,
) -> Result<ReceiptJson<TombstoneStatementResponseDto>, ApiError> {
    let mut req = query.to_tombstone(&id).map_err(ApiError::bad_request)?;
    let ident = state.resolve(&headers).await?;
    ident.scope(&mut req);
    let client = state.client_for(&ident.credential).await?;

    let options = call_options(&headers, &ident, client.connection())?;
    let out = client.tombstone_statement(&req, &options).await;
    let (resp, metadata) = split_answer(out)?;
    Ok(metadata.json(TombstoneStatementResponseDto::from(resp)))
}

/// `POST /v1/statements/{id}/retract` — withdraw a claim
/// (`STATEMENT_RETRACT`).
///
/// Stronger than a tombstone: the content is scheduled to be zeroed, and the
/// response says when. A separate verb rather than a flag on DELETE, because
/// the two differ in whether the text survives — not a detail to hide in a
/// query parameter.
///
/// Refused with `400` in a space created with `SPACE_CREATE`, as are
/// `STATEMENT_VOID`, `STATEMENT_RESOLVE_CONFLICT` and `STATEMENT_RETIER`: a
/// created space's claims are corrected by writing a new memory or creating a
/// new statement.
pub async fn retract(
    State(state): State<EdgeState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    ApiQuery(query): ApiQuery<StatementRetireQuery>,
) -> Result<ReceiptJson<RetractStatementResponseDto>, ApiError> {
    let mut req = query.to_retract(&id).map_err(ApiError::bad_request)?;
    let ident = state.resolve(&headers).await?;
    ident.scope(&mut req);
    let client = state.client_for(&ident.credential).await?;

    let options = call_options(&headers, &ident, client.connection())?;
    let out = client.retract_statement(&req, &options).await;
    let (resp, metadata) = split_answer(out)?;
    Ok(metadata.json(RetractStatementResponseDto::from(resp)))
}

/// `GET /v1/statements/{id}/history` — every version of one claim
/// (`STATEMENT_HISTORY`), oldest first.
pub async fn history(
    State(state): State<EdgeState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    ApiQuery(query): ApiQuery<StatementHistoryQuery>,
) -> Result<ReceiptJson<StatementHistoryResponseDto>, ApiError> {
    let mut req = query.to_request(&id).map_err(ApiError::bad_request)?;
    let ident = state.resolve(&headers).await?;
    ident.scope(&mut req);
    let client = state.client_for(&ident.credential).await?;

    let options = call_options(&headers, &ident, client.connection())?;
    let out = client.statement_history_frames(&req, &options).await;
    let (frames, metadata) = split_answer(out)?;
    Ok(metadata.json(StatementHistoryResponseDto::from_frames(frames)))
}
