//! Memory-graph edge handlers: link / unlink.

use axum::extract::State;
use axum::http::HeaderMap;
use brain_db_sdk::wire::types::{LinkRequest, UnlinkRequest};

use crate::app::extract::{ApiJson, ApiQuery};
use crate::app::telemetry::{ReceiptJson, call_options, split_answer};
use crate::dto::graph::{
    GraphFetchQuery, GraphPageDto, LinkBody, LinkResponseDto, UnlinkBody, UnlinkResponseDto,
};
use crate::error::ApiError;
use crate::state::EdgeState;

/// `GET /v1/graph` — paginated export of the caller's typed graph as nodes +
/// edges. Not RECALL: no cue, no ranking. Paginates the subject-anchored
/// statement index and derives the entity set from traversal.
pub async fn fetch(
    State(state): State<EdgeState>,
    headers: HeaderMap,
    ApiQuery(query): ApiQuery<GraphFetchQuery>,
) -> Result<ReceiptJson<GraphPageDto>, ApiError> {
    let mut req = query.to_request().map_err(ApiError::bad_request)?;
    let ident = state.resolve(&headers).await?;
    ident.scope(&mut req);
    let client = state.client_for(&ident.credential).await?;

    let options = call_options(&headers, &ident, client.connection())?;
    let out = client.graph_fetch_frames(&req, &options).await;
    let (frames, metadata) = split_answer(out)?;
    match GraphPageDto::from_frames(frames) {
        Ok(page) => Ok(metadata.json(page)),
        Err(message) => Err(metadata.refusal(ApiError::from_brain(
            &brain_db_sdk::BrainError::Protocol(message),
        ))),
    }
}

/// `POST /v1/links` — create/overwrite a directed edge between two memories.
pub async fn link(
    State(state): State<EdgeState>,
    headers: HeaderMap,
    ApiJson(body): ApiJson<LinkBody>,
) -> Result<ReceiptJson<LinkResponseDto>, ApiError> {
    let (source, target, kind, weight) = body.parts().map_err(ApiError::bad_request)?;
    let ident = state.resolve(&headers).await?;
    let client = state.client_for(&ident.credential).await?;

    let req = LinkRequest {
        source,
        target,
        kind,
        weight,
        txn_id: None,
        act_as: ident.act_as.clone(),
    };
    let options = call_options(&headers, &ident, client.connection())?;
    let out = client.link(&req, &options).await;
    let (resp, metadata) = split_answer(out)?;
    Ok(metadata.json(LinkResponseDto::from(resp)))
}

/// `DELETE /v1/links` — remove a directed edge (idempotent).
pub async fn unlink(
    State(state): State<EdgeState>,
    headers: HeaderMap,
    ApiJson(body): ApiJson<UnlinkBody>,
) -> Result<ReceiptJson<UnlinkResponseDto>, ApiError> {
    let (source, target, kind) = body.parts().map_err(ApiError::bad_request)?;
    let ident = state.resolve(&headers).await?;
    let client = state.client_for(&ident.credential).await?;

    let req = UnlinkRequest {
        source,
        target,
        kind,
        txn_id: None,
        act_as: ident.act_as.clone(),
    };
    let options = call_options(&headers, &ident, client.connection())?;
    let out = client.unlink(&req, &options).await;
    let (resp, metadata) = split_answer(out)?;
    Ok(metadata.json(UnlinkResponseDto::from(resp)))
}
