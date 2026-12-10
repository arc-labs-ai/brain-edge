//! Reasoning handlers: plan / reason.

use axum::extract::State;
use axum::http::HeaderMap;

use crate::app::extract::ApiJson;
use crate::app::telemetry::{ReceiptJson, call_options, split_answer};
use crate::dto::reasoning::{PlanBody, PlanResponseDto, ReasonBody, ReasonResponseDto};
use crate::error::ApiError;
use crate::state::EdgeState;

/// `POST /v1/plan` — plan a path from a start state to a goal state.
pub async fn plan(
    State(state): State<EdgeState>,
    headers: HeaderMap,
    ApiJson(body): ApiJson<PlanBody>,
) -> Result<ReceiptJson<PlanResponseDto>, ApiError> {
    let mut req = body.to_request().map_err(ApiError::bad_request)?;
    let ident = state.resolve(&headers).await?;
    ident.scope(&mut req);
    let client = state.client_for(&ident.credential).await?;
    // THE FRAMES, not the flattened steps. `plan()` concatenates every frame's
    // steps and discards the rest, which throws away the terminal status —
    // the only thing that says whether an empty path was unreachable, out of
    // budget or cancelled — along with the trace the request may have asked
    // for. The steps are still flattened, one layer up.
    let options = call_options(&headers, &ident, client.connection())?;
    let out = client.plan_frames(&req, &options).await;
    let (frames, metadata) = split_answer(out)?;
    Ok(metadata.json(PlanResponseDto::from_frames(frames)))
}

/// `POST /v1/reason` — infer over the graph from an observation.
pub async fn reason(
    State(state): State<EdgeState>,
    headers: HeaderMap,
    ApiJson(body): ApiJson<ReasonBody>,
) -> Result<ReceiptJson<ReasonResponseDto>, ApiError> {
    let mut req = body.to_request().map_err(ApiError::bad_request)?;
    let ident = state.resolve(&headers).await?;
    ident.scope(&mut req);
    let client = state.client_for(&ident.credential).await?;
    // See the note in `plan`: the terminal status and the trace ride the final
    // frame, and the flattening client hands back neither.
    let options = call_options(&headers, &ident, client.connection())?;
    let out = client.reason_frames(&req, &options).await;
    let (frames, metadata) = split_answer(out)?;
    Ok(metadata.json(ReasonResponseDto::from_frames(frames)))
}
