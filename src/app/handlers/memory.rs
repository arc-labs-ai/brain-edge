//! Memory verb handlers: encode / recall / forget.

use axum::extract::{Path, State};
use axum::http::HeaderMap;
use axum::response::Json;
use std::time::Duration;

use brain_db_sdk::wire::types::SpaceListRequest;
use brain_db_sdk::{BrainClient, CallOptions, EncodeBuilder, ForgetBuilder, RecallBuilder};
use tracing::debug;

use crate::app::extract::{ApiJson, ApiQuery};
use crate::app::telemetry::{ReceiptJson, call_options, split_answer};
use crate::dto::memory::{
    EncodeBody, EncodeResponseDto, EncodeVectorBody, ForgetBody, ForgetResponseDto,
    MaterializeProceduralBody, MaterializeProceduralResponseDto, MemoryInspectDto,
    MemoryInspectQuery, MemoryListPageDto, MemoryListQuery, RecallBody, RecallResponseDto,
};
use crate::dto::parse_memory_id;
use crate::error::ApiError;
use crate::port::ResolvedCredential;
use crate::port::space_names::{SpaceNames, foreign_spaces};
use crate::state::EdgeState;

/// Bound on the space-name lookup a namespace-scoped recall makes; past it the
/// recall answers with those spaces unnamed.
const SPACE_NAMES_TIMEOUT: Duration = Duration::from_secs(2);

/// `POST /v1/memories` — store a memory.
pub async fn encode(
    State(state): State<EdgeState>,
    headers: HeaderMap,
    ApiJson(body): ApiJson<EncodeBody>,
) -> Result<ReceiptJson<EncodeResponseDto>, ApiError> {
    let ident = state.resolve(&headers).await?;
    ident.require_encode_subject()?;
    let client = state.client_for(&ident.credential).await?;

    let mut builder = EncodeBuilder::new(body.text)
        .wait(body.wait.into())
        .allow_duplicates(body.allow_duplicates);
    if let Some(source_context) = body.source_context {
        builder = builder.source_context(source_context.into());
    }
    if let Some(sess) = body.session {
        builder = builder.session(sess);
    }
    let mut req = builder.build();
    ident.scope(&mut req);
    let options = call_options(&headers, &ident, client.connection())?;
    let out = client.encode(&req, &options).await;
    let (resp, metadata) = split_answer(out)?;
    let spaces = SpaceNames::of(&ident, client.connection());
    Ok(metadata.json(EncodeResponseDto::new(resp, spaces.own_id().to_owned())))
}

/// `POST /v1/recall` — recall memories for a cue.
pub async fn recall(
    State(state): State<EdgeState>,
    headers: HeaderMap,
    ApiJson(body): ApiJson<RecallBody>,
) -> Result<ReceiptJson<RecallResponseDto>, ApiError> {
    let kind_filter = body.kind_filter().map_err(ApiError::bad_request)?;
    let claims_cursor = body.claims_cursor().map_err(ApiError::bad_request)?;
    let ident = state.resolve(&headers).await?;
    let client = state.client_for(&ident.credential).await?;

    let mut builder = RecallBuilder::new(body.query)
        .include_edges(body.include_edges)
        .include_graph(body.include_graph.unwrap_or(true))
        .include_text(body.include_text.unwrap_or(true));
    if let Some(max) = body.max_results {
        builder = builder.max_results(max);
    }
    if let Some(subject) = body.subject {
        builder = builder.subject(subject);
    }
    if let Some(scope) = body.scope {
        builder = builder.scope(scope.into());
    }
    let mut req = builder.trace(body.include_trace.unwrap_or(false)).build();
    req.confidence_threshold = body
        .confidence_threshold
        .unwrap_or(req.confidence_threshold);
    req.session_filter = body.session_filter;
    req.age_bound_unix_nanos = body.age_bound_unix_nanos;
    req.as_of_record_time_unix_nanos = body.as_of_record_time_unix_nanos;
    req.kind_filter = kind_filter;
    req.salience_floor = body.salience_floor.unwrap_or(req.salience_floor);
    req.want = body.want.map(Into::into);
    req.resolved_cell = body
        .resolved_cell
        .map(TryInto::try_into)
        .transpose()
        .map_err(ApiError::bad_request)?;
    req.claims_cursor = claims_cursor;
    ident.scope(&mut req);
    let options = call_options(&headers, &ident, client.connection())?;
    let out = client.recall_frames(&req, &options).await;
    let (frames, metadata) = split_answer(out)?;
    let mut spaces = SpaceNames::of(&ident, client.connection());
    if foreign_spaces(&frames, spaces.own_storage_id()) {
        spaces = with_namespace_names(spaces, &client, &ident).await;
    }
    Ok(metadata.json(RecallResponseDto::from_frames(
        frames,
        &spaces,
        req.include_text,
    )))
}

/// `spaces` with the other spaces of the request's namespace named, from one
/// space listing made as the request's identity.
///
/// A listing Brain refuses, or one that does not answer within
/// [`SPACE_NAMES_TIMEOUT`], leaves those spaces unnamed: the recall itself
/// already succeeded.
async fn with_namespace_names(
    spaces: SpaceNames,
    client: &BrainClient,
    ident: &ResolvedCredential,
) -> SpaceNames {
    let request = SpaceListRequest {
        limit: 0,
        act_as: ident.act_as.clone(),
    };
    let listing = tokio::time::timeout(
        SPACE_NAMES_TIMEOUT,
        client.list_spaces(&request, &CallOptions::default()),
    )
    .await;
    match listing {
        Ok(Ok(listed)) => spaces.with_listed(
            ident.namespace(client.connection()),
            listed.value.spaces.iter().map(|s| s.space.as_str()),
        ),
        Ok(Err(error)) => {
            debug!(%error, "space names for a namespace recall were refused");
            spaces
        }
        Err(_) => {
            debug!("space names for a namespace recall timed out");
            spaces
        }
    }
}

/// `GET /v1/memories` — paginated enumeration of the caller's memories.
/// Not RECALL: no cue, no ranking. Walks the tenant timeline newest-first and
/// returns a page plus an opaque keyset cursor.
pub async fn list(
    State(state): State<EdgeState>,
    headers: HeaderMap,
    ApiQuery(query): ApiQuery<MemoryListQuery>,
) -> Result<ReceiptJson<MemoryListPageDto>, ApiError> {
    let mut req = query.to_request().map_err(ApiError::bad_request)?;
    let ident = state.resolve(&headers).await?;
    ident.scope(&mut req);
    let client = state.client_for(&ident.credential).await?;

    let options = call_options(&headers, &ident, client.connection())?;
    let out = client.memory_list_frames(&req, &options).await;
    let (frames, metadata) = split_answer(out)?;
    let spaces = SpaceNames::of(&ident, client.connection());
    Ok(metadata.json(MemoryListPageDto::from_frames(frames, spaces.own_id())))
}

/// `GET /v1/memories/{id}/inspect` — one memory's durable write-artifact
/// bundle (embedding vector, stored record, analyzed keyword terms, extracted
/// graph) + its text. An id that does not exist under the caller's scope is a
/// `404`, mapped from Brain's `MemoryNotFound` like every other single-resource
/// read here.
pub async fn inspect(
    State(state): State<EdgeState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    ApiQuery(query): ApiQuery<MemoryInspectQuery>,
) -> Result<ReceiptJson<MemoryInspectDto>, ApiError> {
    let wire_id = parse_memory_id(&id).map_err(ApiError::bad_request)?;
    let ident = state.resolve(&headers).await?;
    let mut req = query.into_request(wire_id)?;
    let client = state.client_for(&ident.credential).await?;

    ident.scope(&mut req);
    let options = call_options(&headers, &ident, client.connection())?;
    let out = client.memory_inspect(&req, &options).await;
    let (resp, metadata) = split_answer(out).map_err(|error| {
        if req.cursors.is_some() {
            error.with_inspect_cursors()
        } else {
            error
        }
    })?;
    Ok(metadata.json(MemoryInspectDto::from(resp)))
}

/// `DELETE /v1/memories` — forget a memory.
pub async fn forget(
    State(state): State<EdgeState>,
    headers: HeaderMap,
    ApiJson(body): ApiJson<ForgetBody>,
) -> Result<ReceiptJson<ForgetResponseDto>, ApiError> {
    let id = body.parse_id().map_err(ApiError::bad_request)?;
    let ident = state.resolve(&headers).await?;
    let client = state.client_for(&ident.credential).await?;

    let mut builder = ForgetBuilder::new(id);
    if body.hard {
        builder = builder.hard();
    }
    let mut req = builder.build();
    ident.scope(&mut req);
    let options = call_options(&headers, &ident, client.connection())?;
    let out = client.forget(&req, &options).await;
    let (resp, metadata) = split_answer(out)?;
    Ok(metadata.json(ForgetResponseDto::from(resp)))
}

/// `POST /v1/memories/vector` — store a memory with a caller-supplied
/// embedding (`ENCODE_VECTOR_DIRECT`).
///
/// Returns the same shape as `POST /v1/memories`: the difference is where the
/// vector came from, not what was stored.
pub async fn encode_vector(
    State(state): State<EdgeState>,
    headers: HeaderMap,
    ApiJson(body): ApiJson<EncodeVectorBody>,
) -> Result<ReceiptJson<EncodeResponseDto>, ApiError> {
    let mut req = body.to_request().map_err(ApiError::bad_request)?;
    let ident = state.resolve(&headers).await?;
    ident.scope(&mut req);
    let client = state.client_for(&ident.credential).await?;

    let options = call_options(&headers, &ident, client.connection())?;
    let out = client.encode_vector_direct(&req, &options).await;
    let (resp, metadata) = split_answer(out)?;
    let spaces = SpaceNames::of(&ident, client.connection());
    Ok(metadata.json(EncodeResponseDto::new(resp, spaces.own_id().to_owned())))
}

/// `POST /v1/procedural/materialize` — render the caller's directives into a
/// system-prompt block (`MATERIALIZE_PROCEDURAL`).
pub async fn materialize_procedural(
    State(state): State<EdgeState>,
    headers: HeaderMap,
    body: Option<Json<MaterializeProceduralBody>>,
) -> Result<ReceiptJson<MaterializeProceduralResponseDto>, ApiError> {
    // Optional body: every field is a filter, and asking for `{}` to get the
    // default rendering is friction for no gain.
    let body = body.map_or_else(MaterializeProceduralBody::default, |Json(b)| b);
    let mut req = body.to_request().map_err(ApiError::bad_request)?;
    let ident = state.resolve(&headers).await?;
    ident.scope(&mut req);
    let client = state.client_for(&ident.credential).await?;

    let options = call_options(&headers, &ident, client.connection())?;
    let out = client.materialize_procedural(&req, &options).await;
    let (resp, metadata) = split_answer(out)?;
    Ok(metadata.json(MaterializeProceduralResponseDto::from(resp)))
}
