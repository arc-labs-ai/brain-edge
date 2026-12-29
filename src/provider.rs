//! Provider names and the base URLs registered with Brain.

mod base_url;

pub use base_url::{BaseUrl, BaseUrlError, BaseUrlPolicy};

/// Where each provider lives, up to and including the version segment that
/// every request path is appended to.
const OPENAI_BASE: &str = "https://api.openai.com/v1";
const ANTHROPIC_BASE: &str = "https://api.anthropic.com/v1";

/// Canonical wire name for OpenAI, as a credential names it.
pub const PROVIDER_OPENAI: &str = "openai";
/// Canonical wire name for Anthropic.
pub const PROVIDER_ANTHROPIC: &str = "anthropic";

/// Which upstream a route serves.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Upstream {
    /// OpenAI's chat-completions API.
    OpenAi,
    /// Anthropic's messages API.
    Anthropic,
}

impl Upstream {
    /// Every upstream this edge can serve. The single source of truth: the
    /// accepted-provider list and the credential validator both derive from
    /// it, so adding a provider cannot leave one of them behind.
    pub const ALL: [Self; 2] = [Self::OpenAi, Self::Anthropic];

    /// Canonical wire name.
    #[must_use]
    pub const fn provider(self) -> &'static str {
        match self {
            Self::OpenAi => PROVIDER_OPENAI,
            Self::Anthropic => PROVIDER_ANTHROPIC,
        }
    }

    /// Parse a canonical provider name. The inverse of [`Self::provider`].
    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|u| u.provider() == name)
    }

    /// Model used when a credential registration omits its model.
    #[must_use]
    pub fn default_model(self, models: &crate::config::ProviderDefaultModels) -> &str {
        match self {
            Self::OpenAi => models.openai(),
            Self::Anthropic => models.anthropic(),
        }
    }

    /// The endpoint a request path is appended to.
    ///
    /// Registered with the credential, so Brain reaches the provider at the
    /// canonical provider prefix. Carries the version
    /// segment, because a provider client appends the bare request path —
    /// `/chat/completions` for OpenAI, `/messages` for Anthropic.
    #[must_use]
    pub const fn base(self) -> &'static str {
        match self {
            Self::OpenAi => OPENAI_BASE,
            Self::Anthropic => ANTHROPIC_BASE,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A registered base is the prefix a consumer appends a request path to,
    /// and carries the version segment. The URLs below are the provider
    /// endpoints a tenant's extraction and this edge's probe actually reach.
    #[test]
    fn a_base_plus_a_consumer_path_reaches_the_provider() {
        assert_eq!(
            format!("{}/chat/completions", Upstream::OpenAi.base()),
            "https://api.openai.com/v1/chat/completions"
        );
        assert_eq!(
            format!("{}/messages", Upstream::Anthropic.base()),
            "https://api.anthropic.com/v1/messages"
        );
    }

    /// The version segment lives in the base alone: a client or a probe that
    /// added one of its own would address `/v1/v1/...`.
    #[test]
    fn every_base_carries_exactly_one_version_segment() {
        for u in Upstream::ALL {
            assert_eq!(u.base().matches("/v1").count(), 1, "{}", u.base());
        }
    }

    /// `ALL` is the single source of truth the accepted-provider list and the
    /// key validator both derive from, so a provider added to one cannot go
    /// missing from the other.
    #[test]
    fn provider_names_round_trip() {
        for u in Upstream::ALL {
            assert_eq!(Upstream::from_name(u.provider()), Some(u));
        }
        assert_eq!(Upstream::from_name("not-a-provider"), None);
    }
}
