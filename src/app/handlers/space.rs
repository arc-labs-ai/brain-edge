//! Space-lifecycle handlers: provision / list / erase.
//!
//! None of them takes a path parameter. All three act on the caller's
//! effective space, which Brain resolves from `act_as` before its handler runs
//! and never takes from the client — a credential cannot address a space it is
//! not bound to, so there is nothing for a path to name.

use std::time::Instant;

use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::Json;

use crate::app::extract::{ApiQuery, BodylessRoute, NoBody};
use crate::dto::space::{
    CreateSpaceBody, ListSpacesQuery, ListSpacesResponseDto, SpaceErasedDto, SpaceProvisionDto,
    delete_space_request,
};
use crate::error::ApiError;
use crate::port::{Op, Outcome};
use crate::state::EdgeState;

/// `POST /v1/spaces` — provision the caller's space (`SPACE_CREATE`).
///
/// Idempotent: `201` when this call created it, `200` when it was already
/// there. `created` says which in both cases, because the rest of the body is
/// identical either way. Creating the space also creates the caller's
/// namespace when that does not exist yet. Until this has run, the space's
/// memory, statement, entity, relation and graph reads answer `400`
/// `space not found`.
pub async fn create(
    State(state): State<EdgeState>,
    headers: HeaderMap,
    body: Option<Json<CreateSpaceBody>>,
) -> Result<(StatusCode, Json<SpaceProvisionDto>), ApiError> {
    // The body is optional: there is nothing required in it, and making a
    // provision call carry `{}` to succeed is friction for no gain.
    let body = body.map_or_else(CreateSpaceBody::default, |Json(b)| b);
    let mut req = body.to_request();
    let ident = state.resolve(&headers).await?;
    state.admit(Op::CreateSpace, &ident).await?;
    ident.scope(&mut req);
    let client = state.client_for(&ident.credential).await?;

    let started = Instant::now();
    let out = client.create_space(&req).await;
    state.record(
        Op::CreateSpace,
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
    Ok((status, Json(SpaceProvisionDto::from(resp))))
}

/// `GET /v1/spaces` — the caller's namespace's spaces (`SPACE_LIST`).
pub async fn list(
    State(state): State<EdgeState>,
    headers: HeaderMap,
    ApiQuery(query): ApiQuery<ListSpacesQuery>,
) -> Result<Json<ListSpacesResponseDto>, ApiError> {
    let mut req = query.to_request();
    let ident = state.resolve(&headers).await?;
    state.admit(Op::ListSpaces, &ident).await?;
    ident.scope(&mut req);
    let client = state.client_for(&ident.credential).await?;

    let started = Instant::now();
    let out = client.list_spaces(&req).await;
    state.record(Op::ListSpaces, &ident, Outcome::of(&out), started.elapsed());
    let resp = out.map_err(|e| ApiError::from_brain(&e))?;
    Ok(Json(ListSpacesResponseDto::from(resp)))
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
    State(state): State<EdgeState>,
    headers: HeaderMap,
    _: NoBody<EraseOwnSpace>,
) -> Result<Json<SpaceErasedDto>, ApiError> {
    let mut req = delete_space_request();
    let ident = state.resolve(&headers).await?;
    state.admit(Op::DeleteSpace, &ident).await?;
    ident.scope(&mut req);
    let client = state.client_for(&ident.credential).await?;

    let started = Instant::now();
    let out = client.delete_space(&req).await;
    state.record(
        Op::DeleteSpace,
        &ident,
        Outcome::of(&out),
        started.elapsed(),
    );
    let resp = out.map_err(|e| ApiError::from_brain(&e))?;
    Ok(Json(SpaceErasedDto::from(resp)))
}
