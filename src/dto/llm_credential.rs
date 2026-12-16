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
use crate::provider::{BaseUrl, BaseUrlError, BaseUrlPolicy, Upstream};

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
    /// Provider API prefix. Omission or null names the official endpoint.
    pub base_url: Option<String>,
    /// A new provider key. Omission or null changes only the model of the
    /// installed credential, whose provider and API prefix must match.
    pub api_key: Option<String>,
}

impl fmt::Debug for PutLlmCredentialRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PutLlmCredentialRequest")
            .field("provider", &self.provider)
            .field("model", &self.model)
            .field("base_url", &self.base_url.as_ref().map(|_| "[redacted]"))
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

    /// Resolve the effective endpoint: the supplied prefix or the official one.
    pub fn registration_base_url(
        &self,
        upstream: Upstream,
        policy: BaseUrlPolicy,
    ) -> Result<BaseUrl, BaseUrlError> {
        policy.parse(self.base_url.as_deref().unwrap_or_else(|| upstream.base()))
    }

    /// The supplied key when it is non-blank: the key a pre-registration
    /// provider probe can exercise. A blank key still reaches Brain, which
    /// refuses it as invalid input.
    pub fn supplied_key(&self) -> Option<&str> {
        self.api_key.as_deref().filter(|key| !key.trim().is_empty())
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
    /// Effective provider API prefix.
    pub base_url: String,
    /// Policy refusal for a legacy endpoint that needs replacement.
    pub base_url_allowed: bool,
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

impl LlmCredentialDto {
    /// Project a stored credential, omitting sensitive URL components from legacy rows.
    pub fn from_view(r: LlmCredentialView, policy: BaseUrlPolicy) -> Self {
        let (base_url, base_url_allowed) = match policy.parse(&r.base_url) {
            Ok(url) => (url.into_string(), true),
            Err(_) => (display_legacy_url(&r.base_url), false),
        };
        Self {
            provider: r.provider,
            model: r.model,
            base_url,
            base_url_allowed,
            fingerprint: r.fingerprint,
            created_at_unix_nanos: r.created_at_unix_nanos,
        }
    }
}

fn display_legacy_url(input: &str) -> String {
    let Ok(mut url) = url::Url::parse(input) else {
        return String::new();
    };
    if !matches!(url.scheme(), "http" | "https") {
        return String::new();
    }
    let _ = url.set_password(None);
    let _ = url.set_username("");
    url.set_query(None);
    url.set_fragment(None);
    url.as_str().trim_end_matches('/').to_owned()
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
            api_key: Some(key.into()),
            base_url: None,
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
            assert_eq!(request.api_key.as_deref(), Some(key));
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
            base_url: "https://api.openai.com/v1".into(),
            base_url_allowed: true,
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

/// The result of an outbound provider check.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum LlmCredentialVerifyOutcome {
    Ok,
    Unauthorized,
    NotFound,
    Unreachable,
    RefusedByPolicy,
    TlsError,
    Timeout,
    RateLimited,
}

/// Provider check response.
#[derive(Debug, Serialize)]
pub struct LlmCredentialCheckDto {
    pub status: LlmCredentialVerifyOutcome,
    /// Whether the requested check definitively succeeded or failed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub valid: Option<bool>,
    /// Safe public detail when available.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    pub provider: String,
}

impl LlmCredentialCheckDto {
    /// Construct a check result with derived validity.
    pub fn new(
        status: LlmCredentialVerifyOutcome,
        provider: String,
        reason: Option<String>,
    ) -> Self {
        use LlmCredentialVerifyOutcome as Outcome;
        let valid = match status {
            Outcome::Ok => Some(true),
            Outcome::Unauthorized | Outcome::NotFound => Some(false),
            _ => None,
        };
        Self {
            status,
            valid,
            reason,
            provider,
        }
    }

    /// Project the result of Brain's check of the stored credential.
    #[must_use]
    pub fn from_verify(outcome: VerifyOutcome, provider: String) -> Self {
        use LlmCredentialVerifyOutcome as Outcome;
        let (status, reason) = match outcome {
            VerifyOutcome::Ok => (Outcome::Ok, None),
            VerifyOutcome::Unauthorized => (
                Outcome::Unauthorized,
                Some("the provider rejected the stored key"),
            ),
            VerifyOutcome::NotFound => (
                Outcome::NotFound,
                Some("the provider endpoint or stored model was not found"),
            ),
            VerifyOutcome::Unreachable => (
                Outcome::Unreachable,
                Some("the stored provider could not be reached"),
            ),
            VerifyOutcome::RefusedByPolicy => (
                Outcome::RefusedByPolicy,
                Some("the stored provider destination is refused by policy"),
            ),
            VerifyOutcome::TlsError => (
                Outcome::TlsError,
                Some("the provider TLS connection failed"),
            ),
            VerifyOutcome::Timeout => (Outcome::Timeout, Some("the provider check timed out")),
            VerifyOutcome::RateLimited => (
                Outcome::RateLimited,
                Some("the provider rate limited the check"),
            ),
        };
        Self::new(status, provider, reason.map(str::to_owned))
    }
}
