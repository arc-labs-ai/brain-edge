//! BYOK provider-credential verbs: register / inspect / remove a tenant's own
//! OpenAI or Anthropic key.
//!
//! The asymmetry here is deliberate and is the whole contract: a plaintext key
//! goes **in** exactly once, and nothing that comes **out** can reconstruct it.
//! [`LlmCredentialDto`] carries a fingerprint, never the key, because once
//! sealed the edge is the only thing that can open it and there is no reason to
//! hand it back.

// See `dto/mod.rs`: JSON field names are the API contract and are emitted into
// `contract/http-routes.json` for the SDK conformance check.
#![allow(missing_docs)]

use std::fmt;

use serde::{Deserialize, Serialize};

use brain_db_sdk::wire::types::{LlmCredentialPutResponse, LlmCredentialView, VerifyOutcome};

use crate::config::ProviderDefaultModels;
use crate::provider::Upstream;

/// The providers a tenant may register a key for.
///
/// Derived from [`crate::provider::Upstream`] rather than
/// listed separately: the value selects which upstream the proxy talks to and
/// enters the sealing AAD, so a provider accepted here but unroutable there
/// would let a caller mint ciphertext nothing can ever serve.
pub fn supported_providers() -> Vec<&'static str> {
    use crate::provider::Upstream;
    Upstream::ALL.into_iter().map(Upstream::provider).collect()
}

/// `PUT /v1/llm-credential` request — the only shape carrying a plaintext key.
#[derive(Deserialize)]
pub struct PutLlmCredentialRequest {
    /// `"openai"` or `"anthropic"`.
    pub provider: String,
    /// Model override. Omission or null selects the configured provider model.
    pub model: Option<String>,
    /// The provider key. Sealed immediately and never stored or returned.
    pub api_key: String,
}

impl fmt::Debug for PutLlmCredentialRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PutLlmCredentialRequest")
            .field("provider", &self.provider)
            .field("model", &self.model)
            .field("api_key", &"[redacted]")
            .finish()
    }
}

#[derive(Debug, PartialEq, Eq)]
pub struct UnsupportedProvider;

impl fmt::Display for UnsupportedProvider {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "expected one of {}", supported_providers().join(", "))
    }
}

impl std::error::Error for UnsupportedProvider {}

impl PutLlmCredentialRequest {
    /// Resolve the caller's provider name to a supported upstream.
    ///
    /// # Errors
    /// Returns an error for names outside the supported provider set.
    pub fn validate(&self) -> Result<crate::provider::Upstream, UnsupportedProvider> {
        let provider = self.provider.trim().to_ascii_lowercase();
        crate::provider::Upstream::from_name(&provider).ok_or(UnsupportedProvider)
    }
}

/// Resolved model names used when registration supplies no override.
#[derive(Debug, Serialize)]
pub struct LlmProviderDefaultsDto {
    pub openai: String,
    pub anthropic: String,
}

impl From<&ProviderDefaultModels> for LlmProviderDefaultsDto {
    fn from(models: &ProviderDefaultModels) -> Self {
        Self {
            openai: Upstream::OpenAi.default_model(models).to_owned(),
            anthropic: Upstream::Anthropic.default_model(models).to_owned(),
        }
    }
}

/// `GET /v1/llm-credential` response — what is installed, never the key.
#[derive(Debug, Serialize)]
pub struct LlmCredentialDto {
    pub provider: String,
    pub model: String,
    /// The endpoint this key is sent to, as registered. Carries the version
    /// segment, because a provider client appends the bare request path —
    /// `/chat/completions` for OpenAI, `/messages` for Anthropic.
    ///
    /// Reported because a credential names its host and this surface does
    /// not let a caller choose one: registration uses the provider's public
    /// endpoint, which is also the one the key was probed against. Reading it
    /// back is how a caller confirms which host a write will bill.
    pub base_url: String,
    /// Display-safe tail (e.g. `…4f2a`) so an operator can tell which key is
    /// installed. Not reversible into the key.
    pub fingerprint: String,
    pub created_at_unix_nanos: u64,
}

/// Stored credential returned after registration.
#[derive(Debug, Serialize)]
pub struct PutLlmCredentialDto {
    pub provider: String,
    pub model: String,
    pub base_url: String,
    pub fingerprint: String,
    pub created_at_unix_nanos: u64,
}

impl From<LlmCredentialPutResponse> for PutLlmCredentialDto {
    fn from(r: LlmCredentialPutResponse) -> Self {
        Self {
            provider: r.provider,
            model: r.model,
            base_url: r.base_url,
            fingerprint: r.fingerprint,
            created_at_unix_nanos: r.created_at_unix_nanos,
        }
    }
}

impl From<LlmCredentialView> for LlmCredentialDto {
    fn from(r: LlmCredentialView) -> Self {
        Self {
            provider: r.provider,
            model: r.model,
            base_url: r.base_url,
            fingerprint: r.fingerprint,
            created_at_unix_nanos: r.created_at_unix_nanos,
        }
    }
}

/// `GET /llm/ns/{namespace}/resolve` response — what Brain needs to route.
///
/// Deliberately carries **no key material**: Brain learns which provider and
/// model to build a client for and nothing else, which is what lets it hold
/// this in memory without that constituting a key at rest.
#[derive(Debug, Serialize, Deserialize)]
pub struct ResolvedLlmDto {
    pub provider: String,
    pub model: String,
}

/// `DELETE /v1/llm-credential` response.
#[derive(Debug, Serialize)]
pub struct DeleteLlmCredentialDto {
    /// Whether a credential existed to remove. Reported rather than always
    /// 204 so a tenant can tell "removed" from "there was nothing there".
    pub deleted: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn req(provider: &str, model: &str, key: &str) -> PutLlmCredentialRequest {
        PutLlmCredentialRequest {
            provider: provider.into(),
            model: Some(model.into()),
            api_key: key.into(),
        }
    }

    #[test]
    fn accepts_both_supported_providers_case_insensitively() {
        assert_eq!(
            req("openai", "gpt-4o-mini", "sk-x")
                .validate()
                .unwrap()
                .provider(),
            "openai"
        );
        assert_eq!(
            req("ANTHROPIC", "claude-haiku-4-5", "sk-x")
                .validate()
                .unwrap()
                .provider(),
            "anthropic"
        );
        assert_eq!(
            req(" OpenAI ", "gpt-4o", "sk-x")
                .validate()
                .unwrap()
                .provider(),
            "openai"
        );
    }

    #[test]
    fn rejects_an_unknown_provider() {
        let err = req("cohere", "m", "sk-x").validate().unwrap_err();
        assert_eq!(err, UnsupportedProvider);
        assert!(!err.to_string().contains("cohere"), "{err}");
        assert!(
            err.to_string().contains("openai"),
            "names the accepted set: {err}"
        );
    }

    #[test]
    fn provider_translation_leaves_model_and_key_for_engine_validation() {
        for (model, key) in [("", "sk-x"), ("m", ""), ("m", "   "), ("m", " sk-x\n")] {
            let request = req("openai", model, key);
            assert_eq!(request.validate().unwrap().provider(), "openai");
            assert_eq!(request.model.as_deref(), Some(model));
            assert!(request.api_key == key, "provider key was changed");
        }
    }

    #[test]
    fn no_validation_error_ever_quotes_the_key() {
        let secret = "sk-live-must-never-appear";
        let err = req("cohere", "m", secret).validate().unwrap_err();
        assert!(
            !err.to_string().contains(secret),
            "key leaked into error: {err}"
        );
    }

    #[test]
    fn debug_redacts_the_key() {
        let d = format!("{:?}", req("openai", "gpt-4o-mini", "sk-live-secret"));
        assert!(!d.contains("sk-live-secret"), "{d}");
        assert!(d.contains("[redacted]"), "{d}");
        assert!(
            d.contains("gpt-4o-mini"),
            "non-secret fields stay useful: {d}"
        );
    }

    #[test]
    fn the_response_shape_cannot_carry_a_key() {
        // Structural, not incidental: there is no field to put one in.
        let dto = LlmCredentialDto {
            provider: "openai".into(),
            model: "gpt-4o-mini".into(),
            base_url: "https://api.openai.com".into(),
            fingerprint: "…4f2a".into(),
            created_at_unix_nanos: 7_000_000_000,
        };
        let json = serde_json::to_string(&dto).unwrap();
        assert!(json.contains("…4f2a"));
        assert!(
            json.contains(r#""created_at_unix_nanos":7000000000"#),
            "{json}"
        );
        assert!(!json.contains("api_key"), "{json}");
    }
}

/// `POST /v1/llm-credential/verify` response — what the provider said
/// about a key.
///
/// Three outcomes, not two. "The provider says this key is bad" and "I could
/// not reach the provider" demand opposite responses, and collapsing them
/// would either accept dead keys during an outage or refuse good ones during
/// someone else's incident.
#[derive(Debug, Serialize)]
pub struct LlmCredentialCheckDto {
    /// `valid` | `rejected` | `unreachable`.
    pub status: &'static str,
    /// Whether the key is usable. `false` for `rejected`; for `unreachable`
    /// this is `null`, because nothing was learned about the key.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub valid: Option<bool>,
    /// What went wrong, when something did.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// The provider that was probed.
    pub provider: String,
}

impl LlmCredentialCheckDto {
    /// Project Brain's verification outcome.
    ///
    /// Brain resolves the credential through the same path derivation uses, so
    /// this says more than a probe from here could: a pass means the stages
    /// will actually work, where an independent probe can pass while
    /// derivation still fails.
    #[must_use]
    pub fn from_verify(
        outcome: VerifyOutcome,
        provider: Option<String>,
        detail: Option<String>,
    ) -> Self {
        let provider = provider.unwrap_or_default();
        match outcome {
            VerifyOutcome::Ok => Self {
                status: "valid",
                valid: Some(true),
                reason: None,
                provider,
            },
            VerifyOutcome::Unauthorized => Self {
                status: "rejected",
                valid: Some(false),
                reason: detail,
                provider,
            },
            // The key authenticated and the model did not answer. `valid` is
            // false because this endpoint answers "will derivation work",
            // not "is the secret well-formed" — a green tick beside writes
            // that fail is the thing this surface exists to prevent. The
            // status keeps the distinction a reader needs.
            VerifyOutcome::ModelUnavailable => Self {
                status: "model_unavailable",
                valid: Some(false),
                reason: detail,
                provider,
            },
            // `valid` stays absent for both: neither learned anything about
            // the key itself, and `false` would read as "the provider
            // rejected it".
            VerifyOutcome::Unreachable => Self {
                status: "unreachable",
                valid: None,
                reason: detail,
                provider,
            },
            VerifyOutcome::NoCredential => Self {
                status: "missing",
                valid: None,
                reason: detail,
                provider,
            },
        }
    }
}
