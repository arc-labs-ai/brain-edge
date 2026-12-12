//! Connection pooling and credential resolution for HTTP handlers.

use std::sync::Arc;
use std::time::Duration;

use axum::http::HeaderMap;
use brain_db_sdk::wire::types::{ErrorCategoryWire, SpaceListRequest};
use brain_db_sdk::{BrainClient, BrainError, CallOptions};
use tracing::debug;

use crate::config::{EdgeConfig, ProviderDefaultModels};
use crate::error::ApiError;
use crate::pool::{BrainPool, BrainPoolConfig};
use crate::port::{BearerResolver, CredentialResolver, KeySpace, ResolvedCredential};

/// How long a request waits for Brain to list its key's namespace before it
/// proceeds without the space's name.
const KEY_SPACE_LOOKUP_TIMEOUT: Duration = Duration::from_secs(2);

/// Cheap-to-clone application state.
#[derive(Clone)]
pub struct EdgeState {
    inner: Arc<Inner>,
}

impl std::fmt::Debug for EdgeState {
    /// The ports are trait objects and the pool holds live connections, so this
    /// prints the shape rather than the contents.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EdgeState")
            .field("pool", &self.inner.pool)
            .finish_non_exhaustive()
    }
}

struct Inner {
    pool: BrainPool,
    resolver: Arc<dyn CredentialResolver>,
    provider_default_models: ProviderDefaultModels,
}

impl EdgeState {
    /// Build state with bearer credential passthrough.
    #[must_use]
    pub fn new(config: EdgeConfig) -> Self {
        Self::with_resolver(config, Arc::new(BearerResolver))
    }

    /// Build state with an injected credential resolver.
    #[must_use]
    pub fn with_resolver(config: EdgeConfig, resolver: Arc<dyn CredentialResolver>) -> Self {
        let pool = BrainPool::new(BrainPoolConfig {
            brain_addr: config.brain_addr,
            brain_tls: config.brain_tls.clone(),
            pool_size: config.pool_size,
            max_credentials: config.max_credentials,
            idle_ttl: Duration::from_secs(config.idle_ttl_secs),
        });
        Self {
            inner: Arc::new(Inner {
                pool,
                resolver,
                provider_default_models: config.provider_default_models,
            }),
        }
    }

    /// Deployment defaults for credential registration.
    #[must_use]
    pub fn provider_default_models(&self) -> &ProviderDefaultModels {
        &self.inner.provider_default_models
    }

    /// Resolve a request to a Brain credential via the injected resolver.
    ///
    /// A credential that is itself the tenant (no `act_as`) also carries the
    /// name its key gives its space, so its space is reported and its
    /// idempotency keys are scoped exactly as a delegated request naming that
    /// space would be.
    ///
    /// # Errors
    /// Propagates the resolver's `401`/`403` when no valid credential is present.
    pub async fn resolve(&self, headers: &HeaderMap) -> Result<ResolvedCredential, ApiError> {
        let mut ident = self.inner.resolver.resolve(headers).await?;
        if ident.act_as.is_none() {
            ident.key_space = self.key_space(&ident.credential).await;
        }
        Ok(ident)
    }

    /// The name `credential`'s own key gives its space, learnt from Brain once
    /// per pooled credential.
    ///
    /// `None` when the key binds its space by storage id alone, and for this
    /// request when Brain cannot be asked: the handler's own call then reports
    /// the outage, and the next request asks again.
    async fn key_space(&self, credential: &str) -> Option<Arc<str>> {
        let pool = &self.inner.pool;
        match pool.key_space(credential) {
            KeySpace::Unknown => {}
            known => return known.name(),
        }
        let client = self.client_for(credential).await.ok()?;
        match tokio::time::timeout(KEY_SPACE_LOOKUP_TIMEOUT, key_space_of(&client)).await {
            Ok(Ok(space)) => {
                let name = space.name();
                pool.learn_key_space(credential, space);
                name
            }
            Ok(Err(error)) => {
                debug!(%error, "key space lookup failed; asked again on the next request");
                None
            }
            Err(_) => {
                debug!("key space lookup timed out; asked again on the next request");
                None
            }
        }
    }

    /// Record the space a non-delegated identity just provisioned under
    /// `name`, which Brain answered for the space its own key binds.
    pub fn learn_key_space(&self, ident: &ResolvedCredential, name: &str) {
        if ident.act_as.is_none() && !name.is_empty() {
            self.inner
                .pool
                .learn_key_space(&ident.credential, KeySpace::Named(Arc::from(name)));
        }
    }

    /// The slug the deployment names `ident`'s space by, via the injected
    /// resolver.
    ///
    /// # Errors
    /// Propagates the resolver's `503` when its slug store cannot answer.
    pub async fn space_slug(&self, ident: &ResolvedCredential) -> Result<Option<String>, ApiError> {
        self.inner.resolver.space_slug(ident).await
    }

    /// A Brain client authenticated as `credential`, from the [`BrainPool`]'s
    /// cached (or freshly opened) per-credential pool.
    ///
    /// # Errors
    /// Returns an engine error if the pool fails to open a connection.
    pub async fn client_for(&self, credential: &str) -> Result<Arc<BrainClient>, ApiError> {
        self.inner
            .pool
            .client_for(credential)
            .await
            .map_err(|e| ApiError::from_brain(&e))
    }

    /// The shared Brain connection pool (for the background idle sweeper and
    /// readiness probing).
    #[must_use]
    pub fn pool(&self) -> &BrainPool {
        &self.inner.pool
    }
}

/// The name `client`'s own key gives its space: among the spaces Brain lists
/// for the key's namespace, the one whose name derives the space the
/// connection authenticated into.
///
/// A refusal that retrying cannot change — the key may not list its
/// namespace, or its namespace does not exist yet — is an answer: the key's
/// space then has no name the edge can learn. An outage is not.
async fn key_space_of(client: &BrainClient) -> Result<KeySpace, BrainError> {
    let connection = client.connection();
    let request = SpaceListRequest {
        limit: 0,
        act_as: None,
    };
    match client.list_spaces(&request, &CallOptions::default()).await {
        Ok(listed) => Ok(KeySpace::among(
            &connection.namespace,
            connection.space_id,
            listed.value.spaces.iter().map(|s| s.space.as_str()),
        )),
        Err(
            BrainError::AdminPermissionRequired { .. }
            | BrainError::Server {
                category:
                    ErrorCategoryWire::Authorization
                    | ErrorCategoryWire::Validation
                    | ErrorCategoryWire::NotFound,
                ..
            },
        ) => Ok(KeySpace::Unnamed),
        Err(error) => Err(error),
    }
}
