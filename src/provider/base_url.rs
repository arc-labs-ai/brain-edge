//! Provider endpoint policy from decisions-v2 §§1–2, 6–7.
//!
//! Canonical HTTP(S) URLs use the parsed lowercase scheme and IDNA ASCII host,
//! implicit default port, and path prefix without trailing slashes. Queries,
//! userinfo and fragments are refused. Official API hosts require a prefix.
//!
//! Hosted mode requires HTTPS. IPv4 blocks 0/8, 127/8, RFC1918, 169.254/16,
//! 100.64/10, 224/4 and limited broadcast. IPv6 blocks ::/96, ::1, fc00::/7, fe80::/10 and
//! ff00::/8. IPv4-mapped IPv6 uses the IPv4 rules. Localhost names and mDNS
//! names are blocked before DNS (mDNS in both modes). Metadata addresses
//! 169.254.169.254, 100.100.100.200 and fd00:ec2::254 are always blocked.
//! Development mode permits HTTP, loopback and RFC1918/ULA.

use std::fmt;
use std::net::{IpAddr, Ipv4Addr};

use url::{Host, Url};

/// Startup-selected policy for provider destinations.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum BaseUrlPolicy {
    /// Public HTTPS provider endpoints.
    #[default]
    Hosted,
    /// Also permit local and private development endpoints and HTTP.
    Development,
}

/// Which provider endpoint invariant failed.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BaseUrlError {
    /// Missing or malformed absolute URL.
    Invalid,
    /// Scheme is disallowed.
    Scheme,
    /// URL contains userinfo.
    Userinfo,
    /// URL contains a fragment.
    Fragment,
    /// URL contains a query.
    Query,
    /// An official API host was supplied without its API prefix.
    Path,
    /// A loopback address or name.
    Loopback,
    /// An RFC1918 IPv4 or ULA IPv6 address.
    Private,
    /// A link-local or limited broadcast address.
    LinkLocal,
    /// Carrier-grade NAT address.
    Cgnat,
    /// A multicast address or mDNS name.
    Multicast,
    /// An unspecified or IPv4-compatible address.
    Unspecified,
    /// A cloud instance metadata address.
    Metadata,
    /// An upstream response attempted to redirect the request.
    Redirect,
}

impl BaseUrlError {
    /// HTTP problem registry code for this refusal.
    #[must_use]
    pub const fn code(self) -> &'static str {
        match self {
            Self::Invalid => "llm_credential.base_url_invalid",
            Self::Scheme => "llm_credential.base_url_scheme",
            Self::Userinfo => "llm_credential.base_url_userinfo",
            Self::Fragment => "llm_credential.base_url_fragment",
            Self::Query => "llm_credential.base_url_query",
            Self::Path => "llm_credential.base_url_path",
            Self::Loopback => "llm_credential.base_url_loopback",
            Self::Private => "llm_credential.base_url_private",
            Self::LinkLocal => "llm_credential.base_url_link_local",
            Self::Cgnat => "llm_credential.base_url_cgnat",
            Self::Multicast => "llm_credential.base_url_multicast",
            Self::Unspecified => "llm_credential.base_url_unspecified",
            Self::Metadata => "llm_credential.base_url_metadata",
            Self::Redirect => "llm_credential.base_url_redirect",
        }
    }

    /// Public detail independent of the submitted URL or resolved address.
    #[must_use]
    pub const fn detail(self) -> &'static str {
        match self {
            Self::Invalid => "enter an absolute provider API URL",
            Self::Scheme => "the provider API URL must use an allowed scheme",
            Self::Userinfo => "the provider API URL must omit user credentials",
            Self::Fragment => "the provider API URL must omit its fragment",
            Self::Query => "the provider API URL must omit its query",
            Self::Path => "include the provider API path prefix, such as /v1",
            Self::Loopback => "loopback provider destinations are disabled",
            Self::Private => "private provider destinations are disabled",
            Self::LinkLocal => "link-local provider destinations are prohibited",
            Self::Cgnat => "shared-address provider destinations are prohibited",
            Self::Multicast => "multicast provider destinations are prohibited",
            Self::Unspecified => "unspecified provider destinations are prohibited",
            Self::Metadata => "cloud metadata provider destinations are prohibited",
            Self::Redirect => "use the final provider API URL without a redirect",
        }
    }
}

impl fmt::Display for BaseUrlError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.detail())
    }
}

impl std::error::Error for BaseUrlError {}

/// A canonical API prefix validated by the destination policy.
#[derive(Clone, Eq, PartialEq)]
pub struct BaseUrl(String);

impl fmt::Debug for BaseUrl {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("BaseUrl(..)")
    }
}

impl BaseUrl {
    /// The canonical API prefix.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Consume the validated prefix for storage or transport.
    #[must_use]
    pub fn into_string(self) -> String {
        self.0
    }
}

impl BaseUrlPolicy {
    /// Read the same deployment override used by the gateway.
    ///
    /// # Errors
    /// Returns an error if the flag is set to anything other than a boolean.
    pub fn from_env() -> Result<Self, &'static str> {
        match std::env::var("BRAIN_LLM_ALLOW_LOCAL_BASE_URL").as_deref() {
            Ok("true") => Ok(Self::Development),
            Ok("false") | Err(std::env::VarError::NotPresent) => Ok(Self::Hosted),
            _ => Err("BRAIN_LLM_ALLOW_LOCAL_BASE_URL must be true or false"),
        }
    }

    /// Parse and canonicalize a provider API prefix.
    ///
    /// # Errors
    /// Returns the first failed shape or destination rule.
    pub fn parse(self, input: &str) -> Result<BaseUrl, BaseUrlError> {
        let input = input.trim();
        let (scheme, rest) = input.split_once("://").ok_or(BaseUrlError::Invalid)?;
        let allowed_scheme = scheme.eq_ignore_ascii_case("https")
            || (self == Self::Development && scheme.eq_ignore_ascii_case("http"));
        if !allowed_scheme {
            return Err(BaseUrlError::Scheme);
        }
        let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
        if authority.contains('@') {
            return Err(BaseUrlError::Userinfo);
        }
        if authority.is_empty()
            || input.contains('\\')
            || input.chars().any(|c| c.is_control() || c.is_whitespace())
        {
            return Err(BaseUrlError::Invalid);
        }
        let mut parsed = Url::parse(input).map_err(|_| BaseUrlError::Invalid)?;
        if parsed.fragment().is_some() {
            return Err(BaseUrlError::Fragment);
        }
        if parsed.query().is_some() {
            return Err(BaseUrlError::Query);
        }
        match parsed.host().ok_or(BaseUrlError::Invalid)? {
            Host::Ipv4(ip) => self.check_address(ip.into())?,
            Host::Ipv6(ip) => self.check_address(ip.into())?,
            Host::Domain(host) => {
                let domain = host.strip_suffix('.').unwrap_or(host);
                if domain.is_empty() || domain.ends_with('.') {
                    return Err(BaseUrlError::Invalid);
                }
                self.check_domain(domain)?;
                if matches!(domain, "api.openai.com" | "api.anthropic.com")
                    && parsed.path().trim_end_matches('/').is_empty()
                {
                    return Err(BaseUrlError::Path);
                }
                if domain != host {
                    let domain = domain.to_owned();
                    parsed
                        .set_host(Some(&domain))
                        .map_err(|_| BaseUrlError::Invalid)?;
                }
            }
        }
        Ok(BaseUrl(parsed.as_str().trim_end_matches('/').to_owned()))
    }

    /// Check a DNS name before looking it up.
    ///
    /// # Errors
    /// Returns a refusal for mDNS and for hosted-mode localhost names.
    pub fn check_domain(self, host: &str) -> Result<(), BaseUrlError> {
        let host = host.trim_end_matches('.');
        let final_label = host.rsplit('.').next().unwrap_or_default();
        if final_label.eq_ignore_ascii_case("local") {
            return Err(BaseUrlError::Multicast);
        }
        if self == Self::Hosted && final_label.eq_ignore_ascii_case("localhost") {
            return Err(BaseUrlError::Loopback);
        }
        Ok(())
    }

    /// Check an address parsed from a URL or returned by the connector's resolver.
    ///
    /// # Errors
    /// Returns the address class that is forbidden under this policy.
    pub fn check_address(self, ip: IpAddr) -> Result<(), BaseUrlError> {
        use BaseUrlError as E;
        let class = match ip.to_canonical() {
            IpAddr::V4(ip) => match ip.octets() {
                [169, 254, 169, 254] | [100, 100, 100, 200] => Some(E::Metadata),
                [127, ..] => Some(E::Loopback),
                [10, ..] | [172, 16..=31, ..] | [192, 168, ..] => Some(E::Private),
                [169, 254, ..] => Some(E::LinkLocal),
                [100, 64..=127, ..] => Some(E::Cgnat),
                [224..=239, ..] => Some(E::Multicast),
                [0, ..] => Some(E::Unspecified),
                _ if ip == Ipv4Addr::BROADCAST => Some(E::LinkLocal),
                _ => None,
            },
            IpAddr::V6(ip) => match ip.segments() {
                [0xfd00, 0x0ec2, 0, 0, 0, 0, 0, 0x0254] => Some(E::Metadata),
                [0, 0, 0, 0, 0, 0, 0, 1] => Some(E::Loopback),
                [0, 0, 0, 0, 0, 0, ..] => Some(E::Unspecified),
                _ if ip.is_unique_local() => Some(E::Private),
                _ if ip.is_unicast_link_local() => Some(E::LinkLocal),
                _ if ip.is_multicast() => Some(E::Multicast),
                _ => None,
            },
        };
        match class {
            Some(E::Loopback | E::Private) if self == Self::Development => Ok(()),
            Some(class) => Err(class),
            None => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{BaseUrlError as E, BaseUrlPolicy as Policy};

    #[test]
    fn canonical_provider_api_prefix() {
        for (input, expected) in [
            (
                " HTTPS://BÜCHER.Example.:443/inference/v1/// ",
                "https://xn--bcher-kva.example/inference/v1",
            ),
            (
                "https://[2001:4860:0000::1]:443/v1/",
                "https://[2001:4860::1]/v1",
            ),
            ("https://8.8.8.8:8443/", "https://8.8.8.8:8443"),
            ("https://example.com/a%2Fb/", "https://example.com/a%2Fb"),
        ] {
            assert_eq!(Policy::Hosted.parse(input).unwrap().as_str(), expected);
        }
    }

    #[test]
    fn provider_url_shape_refusals() {
        for (url, expected) in [
            ("", E::Invalid),
            ("https:///example.com/v1", E::Invalid),
            ("http://example.com/v1", E::Scheme),
            ("file:///v1", E::Scheme),
            ("https://key@example.com/v1", E::Userinfo),
            ("https://@example.com/v1", E::Userinfo),
            ("https://example.com/v1#", E::Fragment),
            ("https://example.com/v1?", E::Query),
            ("https://api.openai.com./", E::Path),
        ] {
            assert_eq!(Policy::Hosted.parse(url), Err(expected), "{url}");
        }
    }

    #[test]
    fn provider_address_policy_is_shared_by_literal_and_resolved_hosts() {
        for (literal, expected) in [
            ("127.0.0.1", E::Loopback),
            ("[::1]", E::Loopback),
            ("10.1.2.3", E::Private),
            ("172.31.0.1", E::Private),
            ("192.168.1.2", E::Private),
            ("[fc00::1]", E::Private),
            ("[::ffff:10.0.0.1]", E::Private),
            ("169.254.1.2", E::LinkLocal),
            ("255.255.255.255", E::LinkLocal),
            ("[fe80::1]", E::LinkLocal),
            ("100.127.0.1", E::Cgnat),
            ("239.0.0.1", E::Multicast),
            ("[ff02::1]", E::Multicast),
            ("0.0.0.1", E::Unspecified),
            ("[::]", E::Unspecified),
            ("[::abcd]", E::Unspecified),
            ("169.254.169.254", E::Metadata),
            ("100.100.100.200", E::Metadata),
            ("[fd00:ec2::254]", E::Metadata),
        ] {
            let ip = literal.trim_matches(['[', ']']).parse().unwrap();
            let url = format!("https://{literal}");
            assert_eq!(Policy::Hosted.check_address(ip), Err(expected), "{literal}");
            assert_eq!(Policy::Hosted.parse(&url), Err(expected), "{literal}");
            let dev = Policy::Development.parse(&url);
            if matches!(expected, E::Private | E::Loopback) {
                assert!(dev.is_ok(), "{literal}");
            } else {
                assert_eq!(dev, Err(expected), "{literal}");
            }
        }
        assert_eq!(
            Policy::Hosted.parse("https://dev.localhost."),
            Err(E::Loopback)
        );
        assert_eq!(
            Policy::Development.parse("https://dev.local."),
            Err(E::Multicast)
        );
        assert_eq!(
            Policy::Development
                .parse("http://localhost:80/")
                .unwrap()
                .as_str(),
            "http://localhost"
        );
    }
}
