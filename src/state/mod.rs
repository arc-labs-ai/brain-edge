//! Connection pooling and credential resolution for HTTP handlers.

use std::sync::Arc;
use std::time::Duration;

use axum::http::HeaderMap;
use brain_db_sdk::BrainClient;
use brain_db_sdk::wire::types::ClientRequestId;

use crate::config::{EdgeConfig, ProviderDefaultModels};
use crate::error::ApiError;
use crate::pool::{BrainPool, BrainPoolConfig};
use crate::port::{BearerResolver, CredentialResolver, ResolvedCredential};
use crate::provider::BaseUrlPolicy;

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
    provider_base_url_policy: BaseUrlPolicy,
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
                provider_base_url_policy: config.provider_base_url_policy,
            }),
        }
    }

    /// Deployment defaults for credential registration.
    #[must_use]
    pub fn provider_default_models(&self) -> &ProviderDefaultModels {
        &self.inner.provider_default_models
    }

    /// Deployment policy for provider API destinations.
    #[must_use]
    pub fn provider_base_url_policy(&self) -> BaseUrlPolicy {
        self.inner.provider_base_url_policy
    }

    /// Resolve a request to a Brain credential via the injected resolver.
    ///
    /// A credential that is itself the tenant (no `act_as`) also carries the
    /// name its key binds its space by, which Brain reported when the
    /// credential's connection authenticated. Its space is then reported, and
    /// its idempotency keys scoped, exactly as a delegated request naming that
    /// space would be.
    ///
    /// # Errors
    /// Propagates the resolver's `401`/`403` when no valid credential is
    /// present, and an engine error when a tenant credential's connection
    /// cannot be opened.
    pub async fn resolve(&self, headers: &HeaderMap) -> Result<ResolvedCredential, ApiError> {
        let mut ident = self.inner.resolver.resolve(headers).await?;
        if ident.act_as.is_none() {
            let client = self.client_for(&ident.credential).await?;
            ident.key_space.clone_from(&client.connection().space_name);
        }
        Ok(ident)
    }

    /// The slug the deployment names `ident`'s space by, via the injected
    /// resolver.
    ///
    /// # Errors
    /// Propagates the resolver's `503` when its slug store cannot answer.
    pub async fn space_slug(&self, ident: &ResolvedCredential) -> Result<Option<String>, ApiError> {
        self.inner.resolver.space_slug(ident).await
    }

    /// The write's `client_request_id` the host supplies for this request, via
    /// the injected resolver. `Some` replaces any body value on encode and
    /// supersede; `None` leaves the body's value in force.
    #[must_use]
    pub fn client_request_id(&self, headers: &HeaderMap) -> Option<ClientRequestId> {
        self.inner.resolver.client_request_id(headers)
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
