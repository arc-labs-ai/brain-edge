//! Memory verb handlers: encode / recall / forget.

use axum::extract::{Path, State};
use axum::http::HeaderMap;
use axum::response::{IntoResponse, Json, Response};
use serde::Serialize;

use brain_db_sdk::wire::types::{
    ClientRequestId, MemoryGetRequest, MemoryInspectInclude, MemorySupersedeRequest,
    ReextractRequest, RestoreRequest,
};
use brain_db_sdk::{EncodeBuilder, ForgetBuilder, RecallBuilder};

use crate::app::extract::{ApiJson, ApiQuery, OptionalApiJson};
use crate::app::telemetry::{
    Metadata, ReceiptJson, call_options, call_options_with_client_request_id, split_answer,
};
use crate::dto::DecimalU64;
use crate::dto::feedback::{MemoryFeedbackBody, MemoryFeedbackResponseDto};
use crate::dto::memory::{
    EncodeBody, EncodeResponseDto, EncodeVectorBody, ForgetBody, ForgetResponseDto,
    MaterializeProceduralBody, MaterializeProceduralResponseDto, MemoryDetailDto,
    MemoryHistoryPageDto, MemoryHistoryQuery, MemoryInspectDto, MemoryInspectQuery,
    MemoryListPageDto, MemoryListQuery, MemoryReextractResponseDto, MemoryRelatedPageDto,
    MemoryRelatedQuery, MemoryRestoreResponseDto, MemorySimilarPageDto, MemorySimilarQuery,
    MemorySupersedeBody, MemorySupersedeResponseDto, RecallBody, RecallResponseDto,
    SourceContextDto,
};
use crate::dto::speaker::{MemorySpeakersPageDto, MemorySpeakersQuery};
use crate::error::ApiError;
use crate::port::space_names::SpaceNames;
use crate::state::EdgeState;
use crate::wire_text::MemoryIdText;

const MAX_RECALL_RESULTS: u32 = 1_000;

/// `POST /v1/memories` — store a memory.
pub async fn encode(
    State(state): State<EdgeState>,
    headers: HeaderMap,
    ApiJson(body): ApiJson<EncodeBody>,
) -> Result<ReceiptJson<EncodeResponseDto>, ApiError> {
    let ident = state.resolve(&headers).await?;
    ident.require_encode_subject()?;
    let client_request_id = write_client_request_id(&state, &headers, body.client_request_id)?;
    let client = state.client_for(&ident.credential).await?;

    let mut req = memory_write_builder(
        body.text,
        body.session.map(DecimalU64::get),
        body.source_context,
    )
    .wait(body.wait.into())
    .allow_duplicates(body.allow_duplicates)
    .build();
    ident.scope(&mut req);
    let options = call_options_with_client_request_id(
        &headers,
        &ident,
        client.connection(),
        client_request_id,
    )?;
    let out = client.encode(&req, &options).await;
    let (resp, metadata) = split_answer(out)?;
    let spaces = SpaceNames::of(&ident, client.connection());
    Ok(metadata.json(EncodeResponseDto::new(resp, spaces.own_id().to_owned())))
}

/// The `client_request_id` a write forwards to Brain.
///
/// A malformed body value is refused with `400` on every host. A valid or
/// absent body value is then replaced by the host's id when the resolver
/// supplies one.
fn write_client_request_id(
    state: &EdgeState,
    headers: &HeaderMap,
    raw: Option<String>,
) -> Result<Option<ClientRequestId>, ApiError> {
    let body = raw
        .map(ClientRequestId::try_from)
        .transpose()
        .map_err(|error| ApiError::invalid_field("client_request_id", &error.to_string()))?;
    Ok(state.client_request_id(headers).or(body))
}

fn memory_write_builder(
    text: String,
    session: Option<u64>,
    source_context: Option<SourceContextDto>,
) -> EncodeBuilder {
    let mut builder = EncodeBuilder::new(text);
    if let Some(source_context) = source_context {
        builder = builder.source_context(source_context.into());
    }
    if let Some(session) = session {
        builder = builder.session(session);
    }
    builder
}

/// `POST /v1/memories/{id}/supersede` — replace a memory atomically.
pub async fn supersede(
    State(state): State<EdgeState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    ApiJson(body): ApiJson<MemorySupersedeBody>,
) -> Result<Response, ApiError> {
    let memory_id = MemoryIdText::parse(&id)
        .map_err(ApiError::bad_request)?
        .wire();
    let ident = state.resolve(&headers).await?;
    ident.require_encode_subject()?;
    let client_request_id = write_client_request_id(&state, &headers, body.client_request_id)?;
    let replacement = memory_write_builder(
        body.text,
        body.session.map(DecimalU64::get),
        body.source_context,
    )
    .build();
    let mut request = MemorySupersedeRequest {
        memory_id,
        text: replacement.text,
        session_id: replacement.session_id,
        source_context: replacement.source_context,
        act_as: None,
    };
    ident.scope(&mut request);
    let client = state.client_for(&ident.credential).await?;
    let options = call_options_with_client_request_id(
        &headers,
        &ident,
        client.connection(),
        client_request_id,
    )?;
    let (response, metadata) = split_answer(client.memory_supersede(&request, &options).await)?;
    Ok(lifecycle_response(
        MemorySupersedeResponseDto::from(response),
        &metadata,
    ))
}

/// `POST /v1/memories/{id}/restore` — restore a softly forgotten memory.
pub async fn restore(
    State(state): State<EdgeState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Response, ApiError> {
    let memory_id = MemoryIdText::parse(&id)
        .map_err(ApiError::bad_request)?
        .wire();
    let ident = state.resolve(&headers).await?;
    ident.require_encode_subject()?;
    let mut request = RestoreRequest {
        memory_id,
        act_as: None,
    };
    ident.scope(&mut request);
    let client = state.client_for(&ident.credential).await?;
    let options = call_options(&headers, &ident, client.connection())?;
    let (response, metadata) = split_answer(client.restore(&request, &options).await)?;
    Ok(lifecycle_response(
        MemoryRestoreResponseDto::from(response),
        &metadata,
    ))
}

/// `POST /v1/memories/{id}/reextract` — retry extraction for one memory.
pub async fn reextract(
    State(state): State<EdgeState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Response, ApiError> {
    let memory_id = MemoryIdText::parse(&id)
        .map_err(ApiError::bad_request)?
        .wire();
    let ident = state.resolve(&headers).await?;
    ident.require_encode_subject()?;
    let mut request = ReextractRequest::new(memory_id);
    ident.scope(&mut request);
    let client = state.client_for(&ident.credential).await?;
    let options = call_options(&headers, &ident, client.connection())?;
    let (response, metadata) = split_answer(client.reextract(&request, &options).await)?;
    Ok(lifecycle_response(
        MemoryReextractResponseDto::from(response),
        &metadata,
    ))
}

/// `POST /v1/memories/feedback` — record the caller's verdicts on memories a
/// recall returned. A replay with the same `Idempotency-Key` counts once.
pub async fn feedback(
    State(state): State<EdgeState>,
    headers: HeaderMap,
    ApiJson(body): ApiJson<MemoryFeedbackBody>,
) -> Result<Response, ApiError> {
    let mut request = body.into_request()?;
    let ident = state.resolve(&headers).await?;
    ident.require_encode_subject()?;
    ident.scope(&mut request);
    let client = state.client_for(&ident.credential).await?;
    let options = call_options(&headers, &ident, client.connection())?;
    let (response, metadata) = split_answer(client.memory_feedback(&request, &options).await)?;
    Ok(lifecycle_response(
        MemoryFeedbackResponseDto::from(response),
        &metadata,
    ))
}

/// `GET /v1/memories/speakers` — one page of the speaker names the caller's
/// space's live memories carry.
pub async fn speakers(
    State(state): State<EdgeState>,
    headers: HeaderMap,
    ApiQuery(query): ApiQuery<MemorySpeakersQuery>,
) -> Result<Response, ApiError> {
    let mut request = query.into_request()?;
    let ident = state.resolve(&headers).await?;
    ident.scope(&mut request);
    let client = state.client_for(&ident.credential).await?;
    let options = call_options(&headers, &ident, client.connection())?;
    let (page, metadata) = split_answer(client.memory_speakers(&request, &options).await)?;
    let mut response = Json(MemorySpeakersPageDto::from(page)).into_response();
    metadata.apply_headers(response.headers_mut());
    response.extensions_mut().insert(metadata.receipt().clone());
    Ok(response)
}

fn lifecycle_response<T: Serialize>(value: T, metadata: &Metadata) -> Response {
    let mut response = Json(value).into_response();
    metadata.apply_headers(response.headers_mut());
    response.extensions_mut().insert(metadata.receipt().clone());
    response
}

/// `POST /v1/recall` — recall memories for a cue.
pub async fn recall(
    State(state): State<EdgeState>,
    headers: HeaderMap,
    ApiJson(body): ApiJson<RecallBody>,
) -> Result<ReceiptJson<RecallResponseDto>, ApiError> {
    let invalid_filter = |(field, message): (&str, &str)| ApiError::invalid_field(field, message);
    let kinds = body.kinds().map_err(invalid_filter)?;
    let entity = body.entity().map_err(invalid_filter)?;
    let memory_state = body.state().map_err(invalid_filter)?;
    let claims_cursor = body.claims_cursor().map_err(ApiError::bad_request)?;
    let ident = state.resolve(&headers).await?;
    let client = state.client_for(&ident.credential).await?;

    let mut builder = RecallBuilder::new(body.query)
        .include_edges(body.include_edges)
        .include_graph(body.include_graph.unwrap_or(true))
        .include_text(body.include_text.unwrap_or(true));
    if let Some(max) = body.max_results {
        builder = builder.max_results(max.min(MAX_RECALL_RESULTS));
    }
    if let Some(subject) = body.subject {
        builder = builder.subject(subject);
    }
    let mut req = builder.trace(body.include_trace.unwrap_or(false)).build();
    req.confidence_threshold = body
        .confidence_threshold
        .unwrap_or(req.confidence_threshold);
    req.session_filter = body
        .session_filter
        .map(|sessions| sessions.into_iter().map(DecimalU64::get).collect());
    req.age_bound_unix_nanos = body.age_bound_unix_nanos;
    req.as_of_record_time_unix_nanos = body.as_of_record_time_unix_nanos;
    req.kinds = kinds;
    req.speaker = body.speaker;
    req.entity = entity;
    req.state = memory_state;
    req.salience_floor = body.salience_floor.unwrap_or(req.salience_floor);
    req.want = body.want.map(Into::into);
    req.resolved_cell = body
        .resolved_cell
        .map(TryInto::try_into)
        .transpose()
        .map_err(ApiError::bad_request)?;
    req.claims_cursor = claims_cursor;
    req.time_window = body.time_window.map(Into::into);
    ident.scope(&mut req);
    let options = call_options(&headers, &ident, client.connection())?;
    let out = client.recall_frames(&req, &options).await;
    let (frames, metadata) = split_answer(out)?;
    let spaces = SpaceNames::of(&ident, client.connection());
    Ok(metadata.json(RecallResponseDto::from_frames(
        frames,
        &spaces,
        req.include_text,
    )))
}

/// `GET /v1/memories` — filter the caller's space in creation order.
pub async fn list(
    State(state): State<EdgeState>,
    headers: HeaderMap,
    ApiQuery(query): ApiQuery<MemoryListQuery>,
) -> Result<Response, ApiError> {
    let mut req = query
        .into_request()
        .map_err(|(field, message)| ApiError::invalid_field(field, message))?;
    let ident = state.resolve(&headers).await?;
    ident.scope(&mut req);
    let client = state.client_for(&ident.credential).await?;

    let options = call_options(&headers, &ident, client.connection())?;
    let out = client.memory_list(&req, &options).await;
    let (page, metadata) = split_answer(out)?;
    let spaces = SpaceNames::of(&ident, client.connection());
    let mut response = Json(MemoryListPageDto::new(page, spaces.own_id())).into_response();
    metadata.apply_headers(response.headers_mut());
    response.extensions_mut().insert(metadata.receipt().clone());
    Ok(response)
}

/// `GET /v1/memories/{id}` — fetch canonical detail in the caller's space.
pub async fn detail(
    State(state): State<EdgeState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<ReceiptJson<MemoryDetailDto>, ApiError> {
    if !id.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(ApiError::invalid_field("id", "must be a decimal memory id"));
    }
    let memory_id = MemoryIdText::parse(&id)
        .map_err(|_| ApiError::invalid_field("id", "memory id is out of range"))?
        .wire();
    let ident = state.resolve(&headers).await?;
    let mut req = MemoryGetRequest {
        memory_id,
        act_as: None,
    };
    ident.scope(&mut req);
    let client = state.client_for(&ident.credential).await?;

    let options = call_options(&headers, &ident, client.connection())?;
    let (detail, metadata) = split_answer(client.memory_get(&req, &options).await)?;
    let spaces = SpaceNames::of(&ident, client.connection());
    Ok(metadata.json(MemoryDetailDto::new(detail, spaces.own_id().to_owned())))
}

/// `GET /v1/memories/{id}/history` — read memory changes in chronological order.
pub async fn history(
    State(state): State<EdgeState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    ApiQuery(query): ApiQuery<MemoryHistoryQuery>,
) -> Result<Response, ApiError> {
    let mut req = query.into_request(&id)?;
    let ident = state.resolve(&headers).await?;
    ident.scope(&mut req);
    let client = state.client_for(&ident.credential).await?;
    let options = call_options(&headers, &ident, client.connection())?;
    let (page, metadata) = split_answer(client.memory_history(&req, &options).await)?;
    let mut response = Json(MemoryHistoryPageDto::from(page)).into_response();
    metadata.apply_headers(response.headers_mut());
    response.extensions_mut().insert(metadata.receipt().clone());
    Ok(response)
}

/// `GET /v1/memories/{id}/similar` — rank live peers in the caller's space.
pub async fn similar(
    State(state): State<EdgeState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    ApiQuery(query): ApiQuery<MemorySimilarQuery>,
) -> Result<Response, ApiError> {
    let mut req = query.into_request(&id)?;
    let ident = state.resolve(&headers).await?;
    ident.scope(&mut req);
    let client = state.client_for(&ident.credential).await?;
    let options = call_options(&headers, &ident, client.connection())?;
    let (page, metadata) = split_answer(client.memory_similar(&req, &options).await)?;
    let spaces = SpaceNames::of(&ident, client.connection());
    let mut response = Json(MemorySimilarPageDto::new(page, spaces.own_id())).into_response();
    metadata.apply_headers(response.headers_mut());
    response.extensions_mut().insert(metadata.receipt().clone());
    Ok(response)
}

/// `GET /v1/memories/{id}/related` — read related memories grouped by relationship.
pub async fn related(
    State(state): State<EdgeState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    ApiQuery(query): ApiQuery<MemoryRelatedQuery>,
) -> Result<Response, ApiError> {
    let mut req = query.into_request(&id)?;
    let ident = state.resolve(&headers).await?;
    ident.scope(&mut req);
    let client = state.client_for(&ident.credential).await?;
    let options = call_options(&headers, &ident, client.connection())?;
    let (page, metadata) = split_answer(client.memory_related(&req, &options).await)?;
    let spaces = SpaceNames::of(&ident, client.connection());
    let mut response = Json(MemoryRelatedPageDto::new(page, spaces.own_id())).into_response();
    metadata.apply_headers(response.headers_mut());
    response.extensions_mut().insert(metadata.receipt().clone());
    Ok(response)
}

/// `GET /v1/memories/{id}/inspect` — read one memory's bounded anatomy.
pub async fn inspect(
    State(state): State<EdgeState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    ApiQuery(query): ApiQuery<MemoryInspectQuery>,
) -> Result<ReceiptJson<MemoryInspectDto>, ApiError> {
    let wire_id = MemoryIdText::parse(&id)
        .map_err(ApiError::bad_request)?
        .wire();
    let mut req = query.into_request(wire_id)?;
    let include_vector = req.include.contains(&MemoryInspectInclude::Vector);
    let ident = state.resolve(&headers).await?;
    ident.scope(&mut req);
    let client = state.client_for(&ident.credential).await?;
    let options = call_options(&headers, &ident, client.connection())?;
    let out = client.memory_inspect(&req, &options).await;
    let (resp, metadata) = split_answer(out).map_err(|error| {
        if req.cursors.is_some() {
            error.with_inspect_cursors()
        } else {
            error
        }
    })?;
    Ok(metadata.json(MemoryInspectDto::new(resp, include_vector)))
}

/// `DELETE /v1/memories` — forget a memory.
pub async fn forget(
    State(state): State<EdgeState>,
    headers: HeaderMap,
    ApiJson(body): ApiJson<ForgetBody>,
) -> Result<Response, ApiError> {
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
    Ok(lifecycle_response(ForgetResponseDto::from(resp), &metadata))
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
    OptionalApiJson(body): OptionalApiJson<MaterializeProceduralBody>,
) -> Result<ReceiptJson<MaterializeProceduralResponseDto>, ApiError> {
    // Optional body: every field is a filter, and asking for `{}` to get the
    // default rendering is friction for no gain.
    let body = body.unwrap_or_default();
    let mut req = body.to_request().map_err(ApiError::bad_request)?;
    let ident = state.resolve(&headers).await?;
    ident.scope(&mut req);
    let client = state.client_for(&ident.credential).await?;

    let options = call_options(&headers, &ident, client.connection())?;
    let out = client.materialize_procedural(&req, &options).await;
    let (resp, metadata) = split_answer(out)?;
    Ok(metadata.json(MaterializeProceduralResponseDto::from(resp)))
}
