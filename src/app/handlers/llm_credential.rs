//! BYOK credential handlers: register / inspect / remove a tenant's provider key.
//!
//! # Brain holds the key; this layer only carries it
//!
//! A provider key has exactly one home: Brain's own sealed credential store,
//! which is the only one the extraction and consolidation stages read.
//! These handlers translate the HTTP surface onto the `LLM_CREDENTIAL_*` wire
//! verbs and keep nothing. Storing a copy here would make
//! `GET /v1/llm-credential` answer `200` for a key derivation cannot see —
//! every surface reporting success while writes report no credential.
//!
//! # Where the namespace comes from
//!
//! **Never from the request body, and not from `whoami` either.** The identity
//! rides on the request as `act_as`, stamped by the injected credential
//! resolver: unset for self-host, where the connection already *is* the
//! tenant, and the resolved tenant under the hosted gateway, where one service
//! principal multiplexes everyone. Brain resolves the effective namespace from
//! that before its handler runs, so a caller can only ever reach their own key.
//!
//! # The plaintext's lifetime
//!
//! The key exists in the clear for the duration of [`put`]: it arrives in the
//! body and goes out on the wire to Brain, which seals it. Nothing here
//! persists it, and the confidentiality of that hop is the transport's job —
//! Brain refuses a registration that is not TLS, mTLS or loopback.

use axum::extract::{Json, State};
use axum::http::HeaderMap;
use brain_db_sdk::wire::types::{
    LlmCredentialDeleteRequest, LlmCredentialGetRequest, LlmCredentialPutRequest,
    LlmCredentialVerifyRequest, VerifyOutcome,
};

use crate::app::extract::{ApiJson, BodylessRoute, NoBody};
use crate::app::telemetry::{ReceiptJson, call_options, split_answer};
use crate::dto::llm_credential::{
    DeleteLlmCredentialDto, LlmCredentialCheckDto, LlmCredentialDto, LlmProviderDefaultsDto,
    PutLlmCredentialDto, PutLlmCredentialRequest,
};
use crate::error::ApiError;
use crate::state::EdgeState;

/// `PUT /v1/llm-credential` — register (or replace) this tenant's provider key.
///
/// # Errors
/// `400` on a malformed body, `422` on invalid input, `502 llm_credential.store_failed` when Brain
/// reports an internal store failure, and whatever else Brain answers for the
/// registration itself.
pub async fn put(
    State(state): State<EdgeState>,
    headers: HeaderMap,
    ApiJson(body): ApiJson<PutLlmCredentialRequest>,
) -> Result<ReceiptJson<PutLlmCredentialDto>, ApiError> {
    let ident = state.resolve(&headers).await?;

    let upstream = body
        .validate()
        .map_err(ApiError::credential_provider_invalid)?;
    let policy = state.provider_base_url_policy();
    if body.supplied_key().is_none() {
        return retain_credential(&state, &headers, &ident, upstream, body).await;
    }
    let base_url = body
        .registration_base_url(upstream, policy)
        .map_err(ApiError::credential_base_url)?;
    let provider = upstream.provider();
    let model = body.model.unwrap_or_else(|| {
        upstream
            .default_model(state.provider_default_models())
            .to_owned()
    });
    let mut req = LlmCredentialPutRequest {
        // `kind` is the wire dialect and `provider` is the tenant's own label
        // for the credential. The HTTP provider names both.
        kind: provider.to_string(),
        provider: provider.to_string(),
        base_url: base_url.into_string(),
        model,
        api_key: body.api_key.unwrap_or_default(),

        act_as: None,
    };
    ident.scope(&mut req);
    let client = state.client_for(&ident.credential).await?;

    let options = call_options(&headers, &ident, client.connection())?;
    let answer = client
        .put_llm_credential(&req, &options)
        .await
        .map_err(|e| ApiError::from_llm_credential_put(&e))?;
    let (resp, metadata) = split_answer(Ok(answer))?;

    tracing::info!(
        provider = %resp.provider,
        model = %resp.model,
        replaced = resp.replaced,
        "BYOK provider key registered",
    );
    Ok(metadata.json(PutLlmCredentialDto::from(resp)))
}

async fn retain_credential(
    state: &EdgeState,
    headers: &HeaderMap,
    ident: &crate::port::ResolvedCredential,
    upstream: crate::provider::Upstream,
    body: PutLlmCredentialRequest,
) -> Result<ReceiptJson<PutLlmCredentialDto>, ApiError> {
    let policy = state.provider_base_url_policy();
    let requested = body
        .base_url
        .as_deref()
        .map(|url| policy.parse(url))
        .transpose()
        .map_err(ApiError::credential_base_url)?;
    let mut req = LlmCredentialGetRequest { act_as: None };
    ident.scope(&mut req);
    let client = state.client_for(&ident.credential).await?;
    let options = call_options(headers, ident, client.connection())?;
    let (resp, metadata) = split_answer(client.get_llm_credential(&req, &options).await)?;
    let stored = resp
        .credential
        .ok_or_else(ApiError::credential_base_url_key_required)?;
    if upstream.provider() != stored.provider {
        return Err(ApiError::credential_base_url_key_required());
    }
    let stored_url = policy.parse(&stored.base_url);
    if let Some(requested) = requested {
        if stored_url.as_ref() != Ok(&requested) {
            return Err(ApiError::credential_base_url_key_required());
        }
    }
    let base_url = stored_url.map_err(ApiError::credential_base_url)?;
    if body
        .model
        .as_deref()
        .is_some_and(|model| model.trim() != stored.model)
    {
        return Err(ApiError::conflict(
            "re-enter the provider key to update the model",
        ));
    }
    Ok(metadata.json(PutLlmCredentialDto {
        provider: stored.provider,
        model: stored.model,
        base_url: base_url.into_string(),
        fingerprint: stored.fingerprint,
        created_at_unix_nanos: stored.created_at_unix_nanos,
    }))
}

/// `GET /v1/llm-credential` — what is installed for this tenant.
///
/// # Errors
/// `404` when the tenant has registered nothing.
pub async fn get(
    State(state): State<EdgeState>,
    headers: HeaderMap,
) -> Result<ReceiptJson<LlmCredentialDto>, ApiError> {
    let mut req = LlmCredentialGetRequest { act_as: None };
    let ident = state.resolve(&headers).await?;
    ident.scope(&mut req);
    let client = state.client_for(&ident.credential).await?;

    let options = call_options(&headers, &ident, client.connection())?;
    let out = client.get_llm_credential(&req, &options).await;
    let (resp, metadata) = split_answer(out)?;

    let view = resp.credential.ok_or_else(|| {
        ApiError::not_found("no LLM provider key is registered for this namespace")
    })?;
    Ok(metadata.json(LlmCredentialDto::from_view(
        view,
        state.provider_base_url_policy(),
    )))
}

/// `GET /v1/llm-credential/defaults` — the deployment's resolved provider models.
///
/// # Errors
/// Propagates credential resolution and authentication failures.
pub async fn defaults(
    State(state): State<EdgeState>,
    headers: HeaderMap,
) -> Result<Json<LlmProviderDefaultsDto>, ApiError> {
    state.resolve(&headers).await?;
    Ok(Json(state.provider_default_models().into()))
}

/// The removal route, for the refusal of a body it cannot act on.
#[derive(Debug)]
pub struct RemoveOwnCredential;

impl BodylessRoute for RemoveOwnCredential {
    const EFFECT: &'static str = "it removes the provider key registered for your own \
         namespace, and cannot be pointed at another namespace or another key";
}

/// `DELETE /v1/llm-credential` — remove this tenant's key.
///
/// Reports whether anything was removed rather than always `204`, so a caller
/// can distinguish "revoked" from "there was nothing there" — which matters
/// when the call is part of an incident response.
///
/// Refuses a request carrying a body: the key removed is the one registered
/// for the caller's own namespace, so a body naming a key would be acted on
/// as if it named that one.
///
/// # Errors
/// Whatever Brain answers for the removal.
pub async fn delete(
    State(state): State<EdgeState>,
    headers: HeaderMap,
    _: NoBody<RemoveOwnCredential>,
) -> Result<ReceiptJson<DeleteLlmCredentialDto>, ApiError> {
    let mut req = LlmCredentialDeleteRequest { act_as: None };
    let ident = state.resolve(&headers).await?;
    ident.scope(&mut req);
    let client = state.client_for(&ident.credential).await?;

    let options = call_options(&headers, &ident, client.connection())?;
    let out = client.delete_llm_credential(&req, &options).await;
    let (resp, metadata) = split_answer(out)?;

    if resp.existed {
        tracing::info!("BYOK provider key removed");
    }
    Ok(metadata.json(DeleteLlmCredentialDto {
        deleted: resp.existed,
    }))
}

/// `POST /v1/llm-credential/verify` — re-check the key already registered.
///
/// A key that worked at registration can be revoked or run out of credit
/// later, and without this the first sign of it is an opaque upstream 401 on
/// a write — which reads like a Brain fault rather than an expired secret.
///
/// Brain answers this, not a probe from here, and that is the stronger check:
/// it resolves the credential through the same path derivation uses, so a pass
/// means the stages will actually work. An independent probe can pass while
/// derivation still fails.
///
/// # Errors
/// `404` when nothing is registered.
pub async fn verify(
    State(state): State<EdgeState>,
    headers: HeaderMap,
) -> Result<ReceiptJson<LlmCredentialCheckDto>, ApiError> {
    let mut req = LlmCredentialVerifyRequest { act_as: None };
    let ident = state.resolve(&headers).await?;
    ident.scope(&mut req);
    let client = state.client_for(&ident.credential).await?;

    let options = call_options(&headers, &ident, client.connection())?;
    let out = client.verify_llm_credential(&req, &options).await;
    let (resp, metadata) = split_answer(out)?;

    if matches!(resp.outcome, VerifyOutcome::NoCredential) {
        return Err(metadata.refusal(ApiError::not_found(
            "no LLM provider key is registered for this namespace",
        )));
    }
    Ok(metadata.json(LlmCredentialCheckDto::from_verify(
        resp.outcome,
        resp.provider,
    )))
}
