//! Space lifecycle and state handlers.
//!
//! The resolved credential selects the effective space. The state route
//! checks its path against that space before forwarding the request.

use std::sync::Arc;

use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Json, Response};
use brain_db_sdk::BrainClient;
use brain_db_sdk::wire::types::{SpaceStateRequest, SpaceStatusRequest};

use crate::app::extract::{ApiQuery, BodylessRoute, NoBody, OptionalApiJson};
use crate::app::telemetry::{ReceiptJson, call_options, split_answer};
use crate::dto::space::{
    CreateSpaceBody, ListSpacesQuery, ListSpacesResponseDto, SpaceErasedDto, SpaceProvisionDto,
    SpaceStateDto, SpaceStatusDto, delete_space_request,
};
use crate::error::ApiError;
use crate::port::ResolvedCredential;
use crate::state::EdgeState;
use crate::wire_text::UuidText;

/// `POST /v1/spaces` — provision the caller's space (`SPACE_CREATE`).
///
/// Idempotent: `201` when this call created it, `200` when it was already
/// there. `created` says which in both cases, because the rest of the body is
/// identical either way. Creating the space also creates the caller's
/// namespace when that does not exist yet. Until this has run, the space's
/// memory, statement, entity, relation and graph reads answer `400`
/// `space not found`.
pub async fn create(
    State(edge): State<EdgeState>,
    headers: HeaderMap,
    OptionalApiJson(body): OptionalApiJson<CreateSpaceBody>,
) -> Result<(StatusCode, ReceiptJson<SpaceProvisionDto>), ApiError> {
    // The body is optional: there is nothing required in it, and making a
    // provision call carry `{}` to succeed is friction for no gain.
    let body = body.unwrap_or_default();
    let mut req = body.to_request();
    let ident = edge.resolve(&headers).await?;
    ident.scope(&mut req);
    let client = edge.client_for(&ident.credential).await?;

    let options = call_options(&headers, &ident, client.connection())?;
    let out = client.create_space(&req, &options).await;
    let (resp, metadata) = split_answer(out)?;
    let status = if resp.created {
        StatusCode::CREATED
    } else {
        StatusCode::OK
    };
    Ok((status, metadata.json(SpaceProvisionDto::from(resp))))
}

/// `GET /v1/spaces` — one cursor page of the caller's namespace's spaces
/// (`SPACE_LIST`).
pub async fn list(
    State(edge): State<EdgeState>,
    headers: HeaderMap,
    ApiQuery(query): ApiQuery<ListSpacesQuery>,
) -> Result<Response, ApiError> {
    let mut req = query.into_request()?;
    let ident = edge.resolve(&headers).await?;
    ident.scope(&mut req);
    let client = edge.client_for(&ident.credential).await?;

    let options = call_options(&headers, &ident, client.connection())?;
    let (page, metadata) = split_answer(client.list_spaces(&req, &options).await)?;
    let mut response = Json(ListSpacesResponseDto::from(page)).into_response();
    metadata.apply_headers(response.headers_mut());
    response.extensions_mut().insert(metadata.receipt().clone());
    Ok(response)
}

/// The erasure route, for the refusal of a body it cannot act on.
#[derive(Debug)]
pub struct EraseOwnSpace;

impl BodylessRoute for EraseOwnSpace {
    const EFFECT: &'static str = "it erases the space your own credential is bound to, \
         and cannot be pointed at another space";
}

/// `DELETE /v1/spaces` — erase the caller's space and every row under it
/// (`SPACE_DELETE`). Hard, immediate erasure, not a soft delete.
///
/// Refuses a request carrying a body: the space erased is the caller's own,
/// so a body naming a space would be acted on as if it named this one.
pub async fn delete(
    State(edge): State<EdgeState>,
    headers: HeaderMap,
    _: NoBody<EraseOwnSpace>,
) -> Result<ReceiptJson<SpaceErasedDto>, ApiError> {
    let mut req = delete_space_request();
    let ident = edge.resolve(&headers).await?;
    ident.scope(&mut req);
    let client = edge.client_for(&ident.credential).await?;

    let options = call_options(&headers, &ident, client.connection())?;
    let out = client.delete_space(&req, &options).await;
    let (resp, metadata) = split_answer(out)?;
    Ok(metadata.json(SpaceErasedDto::from(resp)))
}

/// `GET /v1/spaces/{space}/state` — current counts, logical bytes and statistics epoch.
///
/// `{space}` names the caller's own space as `GET /v1/whoami` does: by its
/// `space_id`, or by its `space` slug where the deployment has one. Brain's
/// storage id is not an address unless it is the space's only name; any other
/// value answers `404`.
pub async fn state(
    State(edge): State<EdgeState>,
    headers: HeaderMap,
    Path(space): Path<String>,
) -> Result<ReceiptJson<SpaceStateDto>, ApiError> {
    let (identity, client) = resolve_addressed_space(&edge, &headers, &space).await?;
    let mut request = SpaceStateRequest { act_as: None };
    identity.scope(&mut request);
    let options = call_options(&headers, &identity, client.connection())?;
    let (value, metadata) = split_answer(client.space_state(&request, &options).await)?;
    Ok(metadata.json(SpaceStateDto::from(value)))
}

/// `GET /v1/spaces/{space}/status` — settlement status for the caller's addressed space.
pub async fn status(
    State(edge): State<EdgeState>,
    headers: HeaderMap,
    Path(space): Path<String>,
) -> Result<ReceiptJson<SpaceStatusDto>, ApiError> {
    let (identity, client) = resolve_addressed_space(&edge, &headers, &space).await?;
    let mut request = SpaceStatusRequest { act_as: None };
    identity.scope(&mut request);
    let options = call_options(&headers, &identity, client.connection())?;
    let (value, metadata) = split_answer(client.space_status(&request, &options).await)?;
    Ok(metadata.json(SpaceStatusDto::from(value)))
}

async fn resolve_addressed_space(
    edge: &EdgeState,
    headers: &HeaderMap,
    space: &str,
) -> Result<(ResolvedCredential, Arc<BrainClient>), ApiError> {
    let identity = edge.resolve(headers).await?;
    let client = edge.client_for(&identity.credential).await?;
    let storage_id = UuidText::render(&identity.space_id(client.connection()));
    if space != identity.public_space_id(&storage_id)
        && edge.space_slug(&identity).await?.as_deref() != Some(space)
    {
        return Err(ApiError::not_found("space not found"));
    }
    Ok((identity, client))
}
