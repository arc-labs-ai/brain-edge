//! brain-edge — the HTTP/JSON edge for the Brain memory database, as a library.
//!
//! Brain speaks a binary wire protocol (CBOR over TCP). This crate translates
//! the hosted `/v1/*` HTTP/JSON API to that wire protocol via the Brain SDK. It
//! is both:
//!
//! - a **binary** ([`run`]) — the self-hostable front door; point any HTTP
//!   client at it and the self-host experience matches the cloud, only the base
//!   URL differs; and
//! - a **library** — the Arc cloud gateway embeds [`app::router`] and injects
//!   its own [`CredentialResolver`] + [`MeteringSink`] (via
//!   [`EdgeState::with_ports`]) to add API-key auth and usage metering without
//!   forking the wire↔JSON translation layer.
//!
//! The two deployments share one engine: the same DTOs, the same mapping, the
//! same per-credential connection pool. They differ only in the two injected
//! ports.

pub mod app;
pub mod config;
pub mod dto;
pub mod error;
pub mod metrics;
pub mod pool;
pub mod port;
pub mod provider;
pub mod state;
pub mod wire_proxy;

pub use config::EdgeConfig;
pub use error::ApiError;
pub use pool::{BrainPool, BrainPoolConfig};
pub use port::{
    BearerResolver, CredentialResolver, MeterEvent, MeteringSink, NoopMeter, Op, Outcome,
    ResolvedCredential, SUBJECT_HEADER, SUBJECT_MAX_BYTES, bearer_token, subject_from_headers,
};
pub use state::EdgeState;
pub use wire_proxy::{RateLimitConfig, WireProxyConfig};

/// The per-request effective-identity selector the gateway sets when running a
/// [`BrainPool::shared`] service pool: build one with `ActAs { namespace,
/// space_id }` (or the SDK request builders' `.act_as(..)`) to run each op as a
/// resolved tenant on behalf of the trusted service principal. Re-exported so a
/// gateway consuming `brain_edge` need not also name `brain_db_sdk` directly.
///
/// Its namespace, space and grant come from the credential; its `subject`
/// comes from the request's [`SUBJECT_HEADER`], read with
/// [`subject_from_headers`].
pub use brain_db_sdk::wire::types::ActAs;

use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::extract::State;
use axum::http::{HeaderName, Request, StatusCode, header};
use axum::response::IntoResponse;
use axum::routing::get;
use tower_http::catch_panic::CatchPanicLayer;
use tower_http::limit::RequestBodyLimitLayer;
use tower_http::request_id::{MakeRequestUuid, PropagateRequestIdLayer, SetRequestIdLayer};
use tower_http::sensitive_headers::SetSensitiveRequestHeadersLayer;
use tower_http::timeout::TimeoutLayer;
use tower_http::trace::{DefaultOnResponse, TraceLayer};
use tracing::{error, info};

/// The header carrying the correlation id, in and out.
const REQUEST_ID_HEADER: HeaderName = HeaderName::from_static("x-request-id");

/// Turn a panicking handler into a `500` instead of a dropped connection.
///
/// Without this a panic aborts the task and hyper closes the socket with no
/// response: the caller sees a connection reset with no status, no body, and
/// nothing to quote in a bug report. The panic is logged, and the caller gets
/// the same JSON envelope as every other failure — carrying the request id, so
/// the two ends can be joined up afterwards.
fn panic_to_response(err: &Box<dyn std::any::Any + Send + 'static>) -> axum::response::Response {
    // `panic!` and `unwrap` produce a `&str` or a `String`; anything else is
    // opaque and there is nothing useful to extract.
    let detail: &str = err.downcast_ref::<&str>().copied().unwrap_or_else(|| {
        err.downcast_ref::<String>()
            .map_or("non-string panic payload", String::as_str)
    });
    ApiError::internal(format!("handler panicked: {detail}")).into_response()
}

/// Apply the transport-level protections every deployment needs.
///
/// Panic recovery, correlation ids, header redaction, request tracing, a
/// request timeout, and a request-body cap. [`run`] applies these;
/// [`app::router`] deliberately does not, because a host application merges
/// that router under its own middleware stack.
///
/// This exists so an embedder does not have to rediscover the list. The body
/// cap is the one most easily missed: [`EdgeConfig::max_body_bytes`] is a
/// visible, validated knob, so a gateway author can reasonably assume the
/// router already honours it. It does not — only this function does.
///
/// # Arguments
///
/// * `request_timeout` — a stalled Brain must not hang a request forever; past
///   this the request is cut with an explicit `408`.
/// * `max_body_bytes` — an oversized body must not be buffered into memory.
pub fn harden(router: Router, request_timeout: Duration, max_body_bytes: usize) -> Router {
    router
        // A panic must not take the connection down silently. Innermost, so it
        // wraps the handler rather than the middleware around it.
        .layer(CatchPanicLayer::custom(|e| panic_to_response(&e)))
        // Redact credential headers so they never reach the log sink, then trace
        // every request. Order matters: mark-sensitive is outermost so it wraps
        // the trace layer's view of the headers.
        .layer(
            TraceLayer::new_for_http()
                // Read the id assigned by this edge or an upstream load
                // balancer: the id the caller was handed is the only one
                // worth logging.
                .make_span_with(|req: &Request<Body>| {
                    tracing::info_span!(
                        "request",
                        method = %req.method(),
                        path = %req.uri().path(),
                        request_id = req
                            .headers()
                            .get(REQUEST_ID_HEADER)
                            .and_then(|v| v.to_str().ok())
                            .unwrap_or("-"),
                    )
                })
                .on_response(DefaultOnResponse::new().level(tracing::Level::INFO)),
        )
        .layer(SetSensitiveRequestHeadersLayer::new([
            header::AUTHORIZATION,
            HeaderName::from_static("x-api-key"),
        ]))
        .layer(TimeoutLayer::with_status_code(
            StatusCode::REQUEST_TIMEOUT,
            request_timeout,
        ))
        // The cap, twice over, and the order is the point. The tower-http
        // layer is the backstop: it is the only one of the two that can catch
        // a chunked body, whose length is not known until it has been read.
        .layer(RequestBodyLimitLayer::new(max_body_bytes))
        // Outside it, the `Content-Length` case — every request the SDKs make
        // — refused only after the body has been drained, so the 413 survives
        // the connection close. See the module docs for why that is needed.
        .layer(axum::middleware::from_fn_with_state(
            max_body_bytes,
            app::middleware::body_limit::enforce,
        ))
        // Carry the id the correlation layers above it have just set. It sits
        // outside the timeout and body cap, so their handler-free responses
        // stay in its scope and the error body and log line quote the id the
        // caller was handed rather than one minted on the way out.
        .layer(axum::middleware::from_fn(error::capture_request_id))
        // Correlation, outermost so every response carries it — including the
        // ones the layers above generate without reaching a handler (413 from
        // the body cap, 408 from the timeout). A caller-supplied
        // `x-request-id` is kept, so an id assigned upstream survives the hop.
        .layer(PropagateRequestIdLayer::new(REQUEST_ID_HEADER))
        .layer(SetRequestIdLayer::new(REQUEST_ID_HEADER, MakeRequestUuid))
}

/// Run the self-host edge: build default state (bearer passthrough, no
/// metering), bind the listener, and serve until shutdown.
///
/// The hosted gateway does not call this — it builds its own [`EdgeState`] with
/// [`EdgeState::with_ports`], merges [`app::router`] under its middleware, and
/// serves itself.
///
/// # Errors
/// Fails if the listen address can't be bound or the server exits with an error.
pub async fn run(config: EdgeConfig) -> Result<(), Box<dyn std::error::Error>> {
    let listen_addr = config.listen_addr;
    let request_timeout = Duration::from_secs(config.request_timeout_secs);
    let max_body_bytes = config.max_body_bytes;
    // Wire-proxy settings, captured before `config` is moved into the state.
    let wire_listen_addr = config.wire_listen_addr;
    let brain_addr = config.brain_addr;
    let wire_rate = RateLimitConfig {
        capacity: config.wire_rate_capacity,
        refill_per_sec: config.wire_rate_refill_per_sec,
    };
    // BYOK: install the key ring when one is configured. Absent, the edge runs
    // exactly as before and refuses to store provider keys at all — it never
    // falls back to holding them in the clear.
    //
    // The self-host default store is process-local, so a restart drops every
    // registered key. That is said out loud at startup rather than discovered
    // when writes begin failing; a durable store is injected by the gateway.
    let state = EdgeState::new(config);

    // The transparent wire-protocol proxy is a second listener alongside HTTP.
    // Opt-in (only when an address is configured); it reuses the state's metering
    // sink so wire-path ops meter through the same sink as the HTTP data plane.
    if let Some(wire_addr) = wire_listen_addr {
        let meter = state.meter();
        let wcfg = WireProxyConfig {
            wire_listen_addr: wire_addr,
            brain_addr,
            rate: wire_rate,
        };
        tokio::spawn(async move {
            if let Err(e) = wire_proxy::serve(wcfg, meter).await {
                error!(error = %e, "wire proxy listener exited");
            }
        });
    }

    // Drop credential pools that have gone idle past their TTL. Runs off the
    // request path so a long-lived self-host process serving many credentials
    // doesn't hold live sockets forever between bursts.
    {
        let sweeper_state = state.clone();
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(Duration::from_secs(60));
            ticker.tick().await; // consume the immediate first tick
            loop {
                ticker.tick().await;
                sweeper_state.pool().sweep_idle();
            }
        });
    }

    // The library router is the data plane (`/v1/*`) only, so a host app can
    // merge it without colliding on health routes; the binary owns its health.
    // `/health/live` is a static liveness signal (the process is up);
    // `/health/ready` actually probes Brain so an orchestrator doesn't route
    // traffic here before the database it proxies to is reachable.
    let health = axum::Router::new()
        .route("/health/live", get(|| async { StatusCode::OK }))
        .route("/health/ready", get(readiness))
        .with_state(state.clone());

    // One binary, two deployable planes. Default `Both` so a self-host
    // operator never has to think about it; production splits them to keep
    // tenants' provider keys out of the process carrying memory traffic.
    let plane = app::Plane::from_env().map_err(|e| format!("{}: {e}", app::PLANE_ENV))?;
    tracing::info!(?plane, "serving plane");

    // The exposition path is left to the host because embedding applications
    // usually serve their own metrics; the self-host binary is that host, so
    // it claims `/metrics`.
    let app = harden(
        app::router_for(state, plane)
            .merge(health)
            .merge(metrics::metrics_router()),
        request_timeout,
        max_body_bytes,
    );

    let listener = tokio::net::TcpListener::bind(listen_addr).await?;
    info!(addr = %listen_addr, "listening");
    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown_signal())
        .await?;
    info!("shutdown complete");
    Ok(())
}

/// Readiness: 200 only when Brain answers within the probe budget, else 503.
/// A live pooled connection is asked for a round trip on its control stream, so
/// readiness costs nothing in circulation once traffic is flowing; before the
/// pool is warm, a fresh handshake stands in. Lets an orchestrator gate traffic
/// on the downstream actually responding rather than merely accepting sockets.
async fn readiness(State(state): State<EdgeState>) -> StatusCode {
    if state.pool().probe(Duration::from_secs(2)).await {
        StatusCode::OK
    } else {
        StatusCode::SERVICE_UNAVAILABLE
    }
}

/// Resolve when the process receives SIGINT (Ctrl-C) or SIGTERM (the signal an
/// orchestrator sends on rollout/scale-down), so in-flight requests drain
/// instead of being severed mid-response.
async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };

    #[cfg(unix)]
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut sig) => {
                sig.recv().await;
            }
            Err(_) => std::future::pending::<()>().await,
        }
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        () = ctrl_c => info!("SIGINT received, shutting down"),
        () = terminate => info!("SIGTERM received, shutting down"),
    }
}
