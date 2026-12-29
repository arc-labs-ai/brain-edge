//! Identity + capability handlers: whoami / capabilities.

use axum::extract::State;
use axum::http::HeaderMap;
use axum::response::Json;
use brain_db_sdk::wire::types::GetCapabilitiesRequest;

use crate::app::telemetry::{ReceiptJson, call_options, split_answer};
use crate::dto::identity::{CapabilitiesDto, WhoamiDto};
use crate::error::ApiError;
use crate::state::EdgeState;

/// `GET /v1/whoami` — the identity Brain resolves from the credential.
pub async fn whoami(
    State(state): State<EdgeState>,
    headers: HeaderMap,
) -> Result<Json<WhoamiDto>, ApiError> {
    let ident = state.resolve(&headers).await?;
    let client = state.client_for(&ident.credential).await?;
    let slug = state.space_slug(&ident).await?;
    Ok(Json(WhoamiDto::for_identity(
        &ident,
        client.connection(),
        slug,
    )))
}

/// `GET /v1/capabilities` — what the connected shard supports.
pub async fn capabilities(
    State(state): State<EdgeState>,
    headers: HeaderMap,
) -> Result<ReceiptJson<CapabilitiesDto>, ApiError> {
    let ident = state.resolve(&headers).await?;
    let client = state.client_for(&ident.credential).await?;
    let mut req = GetCapabilitiesRequest::default();
    ident.scope(&mut req);
    let options = call_options(&headers, &ident, client.connection())?;
    let out = client.capabilities(&req, &options).await;
    let (resp, metadata) = split_answer(out)?;
    Ok(metadata.json(CapabilitiesDto::from(resp)))
}
