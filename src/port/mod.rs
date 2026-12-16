//! Credential resolution and trusted request scope.

pub mod op;
pub mod scoped;
pub mod space_names;

pub use op::Op;
pub use scoped::Scoped;

use std::sync::Arc;

use axum::http::{HeaderMap, HeaderName, header};
use brain_db_sdk::wire::types::{ActAs, ClientRequestId};
use brain_db_sdk::{ConnectionInfo, derive_space_id};

use crate::error::ApiError;

/// The header naming the end user a request acts for.
///
/// The tenant's own application sets it; it is the only way a subject enters
/// the edge, because every other route into `act_as` is overwritten by the
/// resolver (see [`scoped`]).
///
/// A subject is a **data-partitioning claim, not an authority claim**. It says
/// whose rows the op reads and writes inside the `(namespace, space)` the
/// credential already names, and widens no capability — the `act_as` grant
/// still bounds what the op may do. Brain seals each subject's rows under that
/// subject's own data key, so erasing a subject destroys the key and with it
/// every row sealed under it.
///
/// Because a subject is interpreted only inside the credential's own namespace
/// and space, one tenant's subject string can never name another tenant's.
///
/// Distinct from the `subject` field of a `POST /v1/recall` body, which names
/// an entity in the graph and anchors a fact-shaped lookup. A request may
/// carry both and neither affects the other.
pub const SUBJECT_HEADER: HeaderName = HeaderName::from_static("x-brain-subject");

/// The longest subject a caller may name, in bytes.
///
/// Brain derives a fixed-width id from the string, so length past an
/// identifier's buys nothing. A longer value is refused, never truncated: a
/// truncated subject names a different end user, and the rows it seals would
/// be unreachable under the name the caller used and unerasable by it.
pub const SUBJECT_MAX_BYTES: usize = 256;

/// Read the end user this request acts for from [`SUBJECT_HEADER`].
///
/// An absent header yields the empty string for subjectless operations.
/// Delegated memory creation requires a subject.
///
/// The value is returned exactly as sent — never trimmed, truncated or
/// case-folded. A subject that does not survive unchanged is a different
/// subject.
///
/// # Errors
/// `400` when the header is present and empty, longer than
/// [`SUBJECT_MAX_BYTES`], or carries any byte outside visible ASCII.
pub fn subject_from_headers(headers: &HeaderMap) -> Result<String, ApiError> {
    let header = SUBJECT_HEADER;
    let name = header.as_str();
    let Some(raw) = headers.get(&header) else {
        return Ok(String::new());
    };
    let bytes = raw.as_bytes();

    if bytes.is_empty() {
        return Err(ApiError::bad_request(format!(
            "`{name}` was sent empty: it must name the end user this request \
             acts for."
        )));
    }
    if bytes.len() > SUBJECT_MAX_BYTES {
        return Err(ApiError::bad_request(format!(
            "`{name}` is {} bytes: a subject may be at most {SUBJECT_MAX_BYTES}. \
             It is refused rather than truncated, because a truncated subject \
             names a different end user.",
            bytes.len()
        )));
    }
    if let Some(offset) = bytes.iter().position(|b| !b.is_ascii_graphic()) {
        return Err(ApiError::bad_request(format!(
            "`{name}` carries a byte that is not visible ASCII at offset \
             {offset}: a subject must be printable ASCII (0x21..=0x7E), with no \
             spaces and no control characters. Encode anything else — a \
             subject is matched byte for byte, so it is not reshaped to fit."
        )));
    }

    Ok(bytes.iter().copied().map(char::from).collect())
}

/// The Brain wire credential the edge authenticates with, plus optional resolved scope.
#[derive(Clone, Debug)]
pub struct ResolvedCredential {
    /// Opaque token: the connection-pool cache key and — in the self-host
    /// default — the Brain wire credential forwarded downstream.
    pub credential: String,
    /// A resolved tenant label, when the resolver knows it. The gateway fills
    /// this from the API key (e.g. `namespace/agent`); the bearer default leaves
    /// it `None` because Brain, not the edge, resolves the identity there.
    pub tenant: Option<String>,
    /// The identity to run the request as, for a deployment whose Brain
    /// connection is not the tenant.
    ///
    /// `None` — the self-host default — means the connection *is* the tenant
    /// and Brain reads the identity off it. The hosted gateway authenticates
    /// one shared service principal for every tenant, so it fills this from
    /// the API key's scope and Brain resolves the effective namespace and
    /// space from it instead. See [`scoped`] for why only the resolver may set
    /// this.
    ///
    /// Namespace, space and grant come from the credential; the `subject`
    /// comes from [`SUBJECT_HEADER`] on the request, read with
    /// [`subject_from_headers`]. A resolver that leaves this `None` has no
    /// place to carry a subject, so the end user it names is Brain's view of
    /// the connection itself.
    pub act_as: Option<ActAs>,
    /// The name the credential's own key binds its space by, when the
    /// connection is the tenant (`act_as` is `None`) and its key binds the
    /// space by name.
    ///
    /// A resolver leaves this `None`; [`crate::EdgeState::resolve`] fills it
    /// from the connection's `AUTH_OK`. It is the same string a delegating
    /// deployment sends as `act_as.space` for that space, so one key names its
    /// space identically through either deployment.
    pub key_space: Option<Arc<str>>,
}

impl ResolvedCredential {
    /// Require the end user for delegated ENCODE.
    pub fn require_encode_subject(&self) -> Result<(), ApiError> {
        if self
            .act_as
            .as_ref()
            .is_some_and(|actor| actor.subject.is_empty())
        {
            return Err(ApiError::missing_subject_header());
        }
        Ok(())
    }

    /// Stamp this identity onto a request, replacing whatever `act_as` it
    /// carried.
    ///
    /// Unconditional, including when the identity is `None`: a client that put
    /// an `act_as` in its own body must not keep it, or the hosted gateway
    /// would let any tenant address any other tenant's space.
    pub fn scope<R: Scoped>(&self, request: &mut R) {
        request.set_act_as(self.act_as.clone());
    }

    /// The namespace this request runs in.
    ///
    /// A handler that needs the caller's namespace must ask here rather than
    /// read `connection().namespace`: under the hosted gateway the connection
    /// is a shared service principal, so its namespace is the gateway's, not
    /// the tenant's.
    #[must_use]
    pub fn namespace<'a>(&'a self, connection: &'a ConnectionInfo) -> &'a str {
        self.act_as
            .as_ref()
            .map_or(connection.namespace.as_str(), |a| a.namespace.as_str())
    }

    /// The name the deployment gives this request's space: the string Brain
    /// derives its storage id from (see [`Self::space_id`]) — the `act_as`
    /// space string under delegation, otherwise the name the credential's own
    /// key binds.
    ///
    /// `None` when the request names the principal's own space, or its key
    /// binds the space by storage id alone; Brain's storage id is then the
    /// space's only name.
    #[must_use]
    pub fn space_name(&self) -> Option<&str> {
        match &self.act_as {
            Some(a) => Some(a.space.as_str()).filter(|space| !space.is_empty()),
            None => self.key_space.as_deref(),
        }
    }

    /// The id the deployment names this request's space by, given Brain's
    /// storage id for it: [`Self::space_name`] whenever the space has one.
    /// Only a key minted by storage id has no name, and its storage id is the
    /// id it was minted with rather than one Brain derived.
    #[must_use]
    pub fn public_space_id(&self, brain_space_id: &str) -> String {
        self.space_name().unwrap_or(brain_space_id).to_owned()
    }

    /// The effective space id this request runs in.
    ///
    /// Brain derives the storage id from the `act_as` space *string*, so this
    /// cannot be parsed out of it — [`derive_space_id`] repeats the server's
    /// own `UUIDv5(UUIDv5(ROOT, namespace), space)`. An empty space string
    /// means "the principal's own space", matching Brain's check at ingress.
    #[must_use]
    pub fn space_id(&self, connection: &ConnectionInfo) -> [u8; 16] {
        match &self.act_as {
            Some(a) if !a.space.is_empty() => derive_space_id(&a.namespace, &a.space),
            _ => connection.space_id,
        }
    }
}

/// Resolve an incoming request to a Brain credential.
///
/// The default is [`BearerResolver`]. The hosted gateway supplies an
/// implementation that looks an API key up in its key store and returns the
/// tenant's Brain credential (and, later, a per-request identity).
#[async_trait::async_trait]
pub trait CredentialResolver: Send + Sync + 'static {
    /// Map request headers to a [`ResolvedCredential`], or a `401`/`403` error.
    async fn resolve(&self, headers: &HeaderMap) -> Result<ResolvedCredential, ApiError>;

    /// The slug the deployment names `ident`'s space by, reported by
    /// `GET /v1/whoami` beside the space id.
    ///
    /// `None`, the default, for a deployment that names spaces by id only.
    ///
    /// # Errors
    /// `503` when the store that holds slugs cannot answer.
    async fn space_slug(&self, ident: &ResolvedCredential) -> Result<Option<String>, ApiError> {
        let _ = ident;
        Ok(None)
    }

    /// Supply the host's request ID for an encode or supersede write.
    ///
    /// After body validation, `Some` replaces any body `client_request_id`.
    /// With `None`, the body's value is forwarded.
    fn client_request_id(&self, _headers: &HeaderMap) -> Option<ClientRequestId> {
        None
    }
}

/// The self-host default resolver: forward `Authorization: Bearer <key>` (or
/// `X-API-Key`) to Brain, which resolves the identity itself.
///
/// The caller's own credential is the subject here, so [`SUBJECT_HEADER`] has
/// nothing to add and is not read: a self-host deployment partitions by key,
/// and erasing a subject means destroying that key's data set.
#[derive(Debug)]
pub struct BearerResolver;

#[async_trait::async_trait]
impl CredentialResolver for BearerResolver {
    async fn resolve(&self, headers: &HeaderMap) -> Result<ResolvedCredential, ApiError> {
        Ok(ResolvedCredential {
            credential: bearer_token(headers)?,
            tenant: None,
            // The forwarded token IS the tenant: Brain reads the identity off
            // the connection, so there is nothing to act as.
            act_as: None,
            key_space: None,
        })
    }
}

/// Read the API key from `Authorization: Bearer …` or `X-API-Key`.
///
/// # Errors
/// Returns a `401` if neither header carries a non-empty token.
pub fn bearer_token(headers: &HeaderMap) -> Result<String, ApiError> {
    if let Some(raw) = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
    {
        let stripped = raw
            .strip_prefix("Bearer ")
            .or_else(|| raw.strip_prefix("bearer "));
        if let Some(tok) = stripped {
            let tok = tok.trim();
            if !tok.is_empty() {
                return Ok(tok.to_string());
            }
        }
    }
    if let Some(raw) = headers.get("x-api-key").and_then(|v| v.to_str().ok()) {
        let tok = raw.trim();
        if !tok.is_empty() {
            return Ok(tok.to_string());
        }
    }
    Err(ApiError::missing_key(
        "missing API key — send `Authorization: Bearer <key>` or `X-API-Key`",
    ))
}
