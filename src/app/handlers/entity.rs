//! Entity-graph handlers: create / resolve / get / list / traverse, and the
//! authoring half — update / rename / merge / unmerge / tombstone.

use axum::extract::{Path, State};
use axum::http::HeaderMap;
use axum::response::{IntoResponse, Json, Response};

use crate::app::extract::{ApiJson, ApiQuery};
use crate::dto::entity::{
    CreateEntityBody, CreateEntityResponseDto, EntityDetailDto, ListEntitiesQuery,
    ListEntitiesResponseDto, ListEntityTypesQuery, ListEntityTypesResponseDto, MergeEntityBody,
    MergeEntityResponseDto, RenameEntityBody, ResolveEntityBody, ResolveEntityResponseDto,
    TombstoneEntityQuery, TombstoneEntityResponseDto, TraverseBody, TraverseResponseDto,
    UnmergeEntityResponseDto, UpdateEntityBody, get_request_from_id, tombstone_request,
    unmerge_request,
};

use crate::app::telemetry::{ReceiptJson, call_options, split_answer};
use crate::error::ApiError;
use crate::state::EdgeState;

/// `POST /v1/entities` — create a typed entity.
///
/// In a space created with `SPACE_CREATE`, a name that already belongs to an
/// entity returns that entity's id rather than creating a second entity.
pub async fn create(
    State(state): State<EdgeState>,
    headers: HeaderMap,
    ApiJson(body): ApiJson<CreateEntityBody>,
) -> Result<ReceiptJson<CreateEntityResponseDto>, ApiError> {
    let mut req = body.to_request().map_err(ApiError::bad_request)?;
    let ident = state.resolve(&headers).await?;
    ident.scope(&mut req);
    let client = state.client_for(&ident.credential).await?;

    let options = call_options(&headers, &ident, client.connection())?;
    let out = client.create_entity(&req, &options).await;
    let (resp, metadata) = split_answer(out)?;
    Ok(metadata.json(CreateEntityResponseDto::from(resp)))
}

/// `POST /v1/entities/resolve` — resolve a candidate name to an entity.
pub async fn resolve(
    State(state): State<EdgeState>,
    headers: HeaderMap,
    ApiJson(body): ApiJson<ResolveEntityBody>,
) -> Result<ReceiptJson<ResolveEntityResponseDto>, ApiError> {
    let mut req = body.to_request().map_err(ApiError::bad_request)?;
    let ident = state.resolve(&headers).await?;
    ident.scope(&mut req);
    let client = state.client_for(&ident.credential).await?;

    let options = call_options(&headers, &ident, client.connection())?;
    let out = client.resolve_entity(&req, &options).await;
    let (resp, metadata) = split_answer(out)?;
    Ok(metadata.json(ResolveEntityResponseDto::from(resp)))
}

/// `GET /v1/entities` — enumerate entities in the caller's graph.
pub async fn list(
    State(state): State<EdgeState>,
    headers: HeaderMap,
    ApiQuery(query): ApiQuery<ListEntitiesQuery>,
) -> Result<ReceiptJson<ListEntitiesResponseDto>, ApiError> {
    let mut req = query.to_request().map_err(ApiError::bad_request)?;
    let ident = state.resolve(&headers).await?;
    ident.scope(&mut req);
    let client = state.client_for(&ident.credential).await?;

    // The streamed frames rather than the flattened items: the resume cursor
    // only exists on a frame, and without it a page past the first is
    // unreachable.
    let options = call_options(&headers, &ident, client.connection())?;
    let out = client.list_entities_frames(&req, &options).await;
    let (frames, metadata) = split_answer(out)?;
    Ok(metadata.json(ListEntitiesResponseDto::from_frames(frames)))
}

/// `GET /v1/entities/{id}` — fetch one entity by id.
pub async fn get(
    State(state): State<EdgeState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<ReceiptJson<EntityDetailDto>, ApiError> {
    let mut req = get_request_from_id(&id).map_err(ApiError::bad_request)?;
    let ident = state.resolve(&headers).await?;
    ident.scope(&mut req);
    let client = state.client_for(&ident.credential).await?;

    let options = call_options(&headers, &ident, client.connection())?;
    let out = client.get_entity(&req, &options).await;
    let (resp, metadata) = split_answer(out)?;
    Ok(metadata.json(EntityDetailDto::from_get_response(resp)))
}

/// `POST /v1/entities/{id}/traverse` — walk the relation graph from an anchor
/// entity.
pub async fn traverse(
    State(state): State<EdgeState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    ApiJson(body): ApiJson<TraverseBody>,
) -> Result<ReceiptJson<TraverseResponseDto>, ApiError> {
    let mut req = body.to_request(&id).map_err(ApiError::bad_request)?;
    let ident = state.resolve(&headers).await?;
    ident.scope(&mut req);
    let client = state.client_for(&ident.credential).await?;

    let options = call_options(&headers, &ident, client.connection())?;
    let out = client.traverse_relations_frames(&req, &options).await;
    let (frames, metadata) = split_answer(out)?;
    Ok(metadata.json(TraverseResponseDto::from_frames(frames)))
}

/// `PUT /v1/entities/{id}` — replace an entity's name, aliases and attribute
/// blob (`ENTITY_UPDATE`).
///
/// PUT because the wire op is a wholesale replace: an omitted `aliases` or
/// `attributes` clears it. `GET /v1/entities/{id}` returns both, so a
/// read-modify-write round-trips.
///
/// Refused with `400` in a space created with `SPACE_CREATE`: a created space's graph is written only by extraction, `ENTITY_CREATE` and
/// `RELATION_CREATE`.
pub async fn update(
    State(state): State<EdgeState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    ApiJson(body): ApiJson<UpdateEntityBody>,
) -> Result<ReceiptJson<EntityDetailDto>, ApiError> {
    let mut req = body.to_request(&id).map_err(ApiError::bad_request)?;
    let ident = state.resolve(&headers).await?;
    ident.scope(&mut req);
    let client = state.client_for(&ident.credential).await?;

    let options = call_options(&headers, &ident, client.connection())?;
    let out = client.update_entity(&req, &options).await;
    let (resp, metadata) = split_answer(out)?;
    Ok(metadata.json(EntityDetailDto::from(resp.entity)))
}

/// `POST /v1/entities/{id}/rename` — change the canonical name
/// (`ENTITY_RENAME`) and retain the replaced spelling as an alias.
///
/// Refused with `400` in a space created with `SPACE_CREATE`: a created space's graph is written only by extraction, `ENTITY_CREATE` and
/// `RELATION_CREATE`.
pub async fn rename(
    State(state): State<EdgeState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    ApiJson(body): ApiJson<RenameEntityBody>,
) -> Result<ReceiptJson<EntityDetailDto>, ApiError> {
    let mut req = body.to_request(&id).map_err(ApiError::bad_request)?;
    let ident = state.resolve(&headers).await?;
    ident.scope(&mut req);
    let client = state.client_for(&ident.credential).await?;

    let options = call_options(&headers, &ident, client.connection())?;
    let out = client.rename_entity(&req, &options).await;
    let (resp, metadata) = split_answer(out)?;
    Ok(metadata.json(EntityDetailDto::from(resp.entity)))
}

/// `POST /v1/entities/{id}/merge` — fold another entity into this one
/// (`ENTITY_MERGE`). The path id is the survivor.
///
/// Reversible for `grace_period_seconds`, which the response carries so a
/// caller knows how long it has rather than having to know the deployment's
/// configuration.
///
/// Refused with `400` in a space created with `SPACE_CREATE`: a created space's graph is written only by extraction, `ENTITY_CREATE` and
/// `RELATION_CREATE`.
pub async fn merge(
    State(state): State<EdgeState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    ApiJson(body): ApiJson<MergeEntityBody>,
) -> Result<ReceiptJson<MergeEntityResponseDto>, ApiError> {
    let mut req = body.to_request(&id).map_err(ApiError::bad_request)?;
    let ident = state.resolve(&headers).await?;
    ident.scope(&mut req);
    let client = state.client_for(&ident.credential).await?;

    let options = call_options(&headers, &ident, client.connection())?;
    let out = client.merge_entities(&req, &options).await;
    let (resp, metadata) = split_answer(out)?;
    Ok(metadata.json(MergeEntityResponseDto::from(resp)))
}

/// `POST /v1/entities/{id}/unmerge` — undo a merge (`ENTITY_UNMERGE`). The
/// path id is the entity that was merged away.
///
/// Refused with `400` in a space created with `SPACE_CREATE`: a created space's graph is written only by extraction, `ENTITY_CREATE` and
/// `RELATION_CREATE`.
pub async fn unmerge(
    State(state): State<EdgeState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<ReceiptJson<UnmergeEntityResponseDto>, ApiError> {
    let mut req = unmerge_request(&id).map_err(ApiError::bad_request)?;
    let ident = state.resolve(&headers).await?;
    ident.scope(&mut req);
    let client = state.client_for(&ident.credential).await?;

    let options = call_options(&headers, &ident, client.connection())?;
    let out = client.unmerge_entity(&req, &options).await;
    let (resp, metadata) = split_answer(out)?;
    Ok(metadata.json(UnmergeEntityResponseDto::from(resp)))
}

/// `DELETE /v1/entities/{id}` — tombstone an entity (`ENTITY_TOMBSTONE`).
///
/// A tombstone, not an erasure: the row stays and reads stop resolving to it,
/// which is what keeps statements that referenced it interpretable.
///
/// Refused with `400` in a space created with `SPACE_CREATE`: a created space's graph is written only by extraction, `ENTITY_CREATE` and
/// `RELATION_CREATE`.
pub async fn tombstone(
    State(state): State<EdgeState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    ApiQuery(query): ApiQuery<TombstoneEntityQuery>,
) -> Result<ReceiptJson<TombstoneEntityResponseDto>, ApiError> {
    let mut req = tombstone_request(&id, &query).map_err(ApiError::bad_request)?;
    let ident = state.resolve(&headers).await?;
    ident.scope(&mut req);
    let client = state.client_for(&ident.credential).await?;

    let options = call_options(&headers, &ident, client.connection())?;
    let out = client.tombstone_entity(&req, &options).await;
    let (resp, metadata) = split_answer(out)?;
    Ok(metadata.json(TombstoneEntityResponseDto::from(resp)))
}

/// `GET /v1/entity-types` — one cursor page of the entity types this caller
/// can use, with the ids every other entity route takes (`ENTITY_TYPE_LIST`).
///
/// Read-only. `entity_type_id` is a number the registry assigns and nothing
/// else reports it: a schema document names its types without ids, and a type
/// the extractor coined appears in no document. A caller holding
/// `acme:Device` from a recalled memory reads the id here, then passes it as
/// `entity_type_id` in the `POST /v1/entities` body or as the `type_id` query
/// parameter of `GET /v1/entities`.
pub async fn entity_types(
    State(state): State<EdgeState>,
    headers: HeaderMap,
    ApiQuery(query): ApiQuery<ListEntityTypesQuery>,
) -> Result<Response, ApiError> {
    let mut req = query.into_request()?;
    let ident = state.resolve(&headers).await?;
    ident.scope(&mut req);
    let client = state.client_for(&ident.credential).await?;

    let options = call_options(&headers, &ident, client.connection())?;
    let (page, metadata) = split_answer(client.entity_type_list(&req, &options).await)?;
    let mut response = Json(ListEntityTypesResponseDto::from(page)).into_response();
    metadata.apply_headers(response.headers_mut());
    response.extensions_mut().insert(metadata.receipt().clone());
    Ok(response)
}
