//! Relation handlers: get / list, and the authoring half — create /
//! supersede / tombstone.

use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};

use crate::app::extract::{ApiJson, ApiQuery};
use crate::app::telemetry::{ReceiptJson, call_options, split_answer};
use crate::dto::relation::{
    CreateRelationBody, CreateRelationResponseDto, GetRelationQuery, ListRelationsQuery,
    ListRelationsResponseDto, RelationDetailDto, RelationSide, SupersedeRelationBody,
    SupersedeRelationResponseDto, TombstoneRelationQuery, TombstoneRelationResponseDto,
    get_request_from, split_from_frames, split_to_frames,
};
use crate::error::ApiError;
use crate::state::EdgeState;

/// `GET /v1/relations/{id}` — fetch one relation with its polarity and modality.
pub async fn get(
    State(state): State<EdgeState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    ApiQuery(query): ApiQuery<GetRelationQuery>,
) -> Result<ReceiptJson<RelationDetailDto>, ApiError> {
    let mut req = get_request_from(&id, &query).map_err(ApiError::bad_request)?;
    let ident = state.resolve(&headers).await?;
    ident.scope(&mut req);
    let client = state.client_for(&ident.credential).await?;

    let options = call_options(&headers, &ident, client.connection())?;
    let out = client.get_relation(&req, &options).await;
    let (resp, metadata) = split_answer(out)?;

    Ok(metadata.json(RelationDetailDto::from(resp.relation)))
}

/// `GET /v1/entities/{id}/relations` — enumerate the relations touching an
/// entity, in a chosen direction (`from`/outgoing or `to`/incoming).
/// Each row carries the relation's polarity and modality.
pub async fn list(
    State(state): State<EdgeState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    ApiQuery(query): ApiQuery<ListRelationsQuery>,
) -> Result<ReceiptJson<ListRelationsResponseDto>, ApiError> {
    let side = query.side().map_err(ApiError::bad_request)?;
    let ident = state.resolve(&headers).await?;
    let client = state.client_for(&ident.credential).await?;

    // The streamed frames rather than the flattened views: the resume cursor
    // only exists on a frame, and both directions need it — a cursor threaded
    // into one verb leaves the other a dead end that still looks paginated.
    let ((views, next_cursor), metadata) = match side {
        RelationSide::From => {
            let mut req = query.to_from_request(&id).map_err(ApiError::bad_request)?;
            ident.scope(&mut req);
            let options = call_options(&headers, &ident, client.connection())?;
            let out = client.list_relations_from_frames(&req, &options).await;
            let (frames, metadata) = split_answer(out)?;
            (split_from_frames(frames), metadata)
        }
        RelationSide::To => {
            let mut req = query.to_to_request(&id).map_err(ApiError::bad_request)?;
            ident.scope(&mut req);
            let options = call_options(&headers, &ident, client.connection())?;
            let out = client.list_relations_to_frames(&req, &options).await;
            let (frames, metadata) = split_answer(out)?;
            (split_to_frames(frames), metadata)
        }
    };
    Ok(metadata.json(ListRelationsResponseDto::from_views(views, next_cursor)))
}

/// `POST /v1/relations` — assert a typed edge (`RELATION_CREATE`).
///
/// In a space created with `SPACE_CREATE`, the edge must rest on 1–8 active
/// evidence memories and carry no properties.
pub async fn create(
    State(state): State<EdgeState>,
    headers: HeaderMap,
    ApiJson(body): ApiJson<CreateRelationBody>,
) -> Result<(StatusCode, ReceiptJson<CreateRelationResponseDto>), ApiError> {
    let mut req = body.to_request().map_err(ApiError::bad_request)?;
    let ident = state.resolve(&headers).await?;
    ident.scope(&mut req);
    let client = state.client_for(&ident.credential).await?;

    let options = call_options(&headers, &ident, client.connection())?;
    let out = client.create_relation(&req, &options).await;
    let (resp, metadata) = split_answer(out)?;
    Ok((
        StatusCode::CREATED,
        metadata.json(CreateRelationResponseDto::from(resp)),
    ))
}

/// `POST /v1/relations/{id}/supersede` — replace an edge with a revised one
/// (`RELATION_SUPERSEDE`).
///
/// The replacement is a whole edge, and it REPLACES the property blob — which
/// is why `GET /v1/relations/{id}` returns `properties`, so a revision that
/// only meant to change validity can carry the old ones back.
///
/// Refused with `400` in a space created with `SPACE_CREATE`: a created space's graph is written only by extraction, `ENTITY_CREATE` and
/// `RELATION_CREATE`.
pub async fn supersede(
    State(state): State<EdgeState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    ApiJson(body): ApiJson<SupersedeRelationBody>,
) -> Result<(StatusCode, ReceiptJson<SupersedeRelationResponseDto>), ApiError> {
    let mut req = body.to_request(&id).map_err(ApiError::bad_request)?;
    let ident = state.resolve(&headers).await?;
    ident.scope(&mut req);
    let client = state.client_for(&ident.credential).await?;

    let options = call_options(&headers, &ident, client.connection())?;
    let out = client.supersede_relation(&req, &options).await;
    let (resp, metadata) = split_answer(out)?;
    Ok((
        StatusCode::CREATED,
        metadata.json(SupersedeRelationResponseDto::from(resp)),
    ))
}

/// `DELETE /v1/relations/{id}` — retire an edge (`RELATION_TOMBSTONE`).
///
/// Refused with `400` in a space created with `SPACE_CREATE`: a created space's graph is written only by extraction, `ENTITY_CREATE` and
/// `RELATION_CREATE`.
pub async fn tombstone(
    State(state): State<EdgeState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    ApiQuery(query): ApiQuery<TombstoneRelationQuery>,
) -> Result<ReceiptJson<TombstoneRelationResponseDto>, ApiError> {
    let mut req = query.to_request(&id).map_err(ApiError::bad_request)?;
    let ident = state.resolve(&headers).await?;
    ident.scope(&mut req);
    let client = state.client_for(&ident.credential).await?;

    let options = call_options(&headers, &ident, client.connection())?;
    let out = client.tombstone_relation(&req, &options).await;
    let (resp, metadata) = split_answer(out)?;
    Ok(metadata.json(TombstoneRelationResponseDto::from(resp)))
}
