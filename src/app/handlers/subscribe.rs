//! The change feed: `GET /v1/subscribe` (SUBSCRIBE, `0x0030`), as SSE.
//!
//! # Why SSE and not a WebSocket
//!
//! After the request frame the wire op is server-push only — Brain emits
//! `SUBSCRIBE_EVENT` until the stream is torn down and the client says nothing
//! more. That is precisely what Server-Sent Events are, and SSE needs no
//! protocol upgrade, survives ordinary proxies, and is readable with
//! `curl -N`. A WebSocket would buy bidirectionality the op does not have.
//!
//! A forwarding task owns the native subscription and sends events through a
//! bounded channel. Dropping the HTTP body closes the channel and wakes the
//! task, including on an idle feed. The task sends one native UNSUBSCRIBE
//! before releasing the handle.
//!
//! The `lifecycle`, `lagged`, `live_lagged`, `superseded`, `forgotten`, and
//! `restored` frames carry journal cursors for `Last-Event-ID` resumption. A
//! `live_lagged` frame reports live business events the reader lost; the live
//! feed has no replay and the journal lost nothing. A connected reader
//! receives a `closed` event with the last forwarded journal cursor when the feed ends.
//!
//! An event the edge cannot render — the stream fails to decode, or an event
//! carries an engine value outside the contract — ends the feed with
//! `closed` reason `error`. The event is not forwarded and the engine's value
//! never reaches the subscriber.

use std::convert::Infallible;
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::Duration;

use axum::Extension;
use axum::extract::State;
use axum::http::HeaderMap;
use axum::response::sse::{Event, Sse};
use brain_db_sdk::CallOptions;
use brain_db_sdk::wire::types::{SubscriptionEvent, SubscriptionJournalEvent};
use futures_core::Stream;
use tokio::sync::mpsc;
use tracing::{Instrument, debug, warn};

use crate::app::extract::ApiQuery;
use crate::app::telemetry::{call_options, split_answer};
use crate::dto::receipt::ReceiptDto;
use crate::dto::subscribe::{
    ForgottenEventDto, LaggedEventDto, LifecycleEventDto, LiveLaggedEventDto, RestoredEventDto,
    SubscribeQuery, SubscriptionClosedDto, SubscriptionEventDto, SupersededEventDto,
    UnrecognisedEngineValue, format_cursor,
};
use crate::error::ApiError;
use crate::state::EdgeState;

/// How many events may sit between Brain and a slow HTTP reader before the
/// forwarding task stops draining and the wire stream backpressures.
const CHANNEL_DEPTH: usize = 256;

/// Comment frames keep an idle feed from being reaped by an intermediary that
/// times out quiet connections. 15s is comfortably under the usual 30–60s.
///
/// Emitted by the forwarding task rather than by `Sse::keep_alive`, which
/// wraps the body in a `KeepAliveStream<_>` and so would erase the item type
/// from the handler's signature — the one place `tools/http_manifest.py` can
/// read which DTO this route streams.
const KEEPALIVE: Duration = Duration::from_secs(15);

/// The SSE body: a `Stream` over the forwarding task's channel.
///
/// Generic in its item so `tools/http_manifest.py` can read the event DTO
/// straight off the handler's return type — `Sse<SseStream<SubscriptionEventDto>>`
/// names the contract in the signature rather than hiding it behind
/// `impl Stream`.
#[derive(Debug)]
pub struct SseStream<T> {
    rx: mpsc::Receiver<Result<Event, Infallible>>,
    // `fn() -> T` rather than `T`: the marker records which DTO this streams
    // without making the stream's `Unpin` depend on it. A bare
    // `PhantomData<T>` would require `T: Unpin` in `poll_next`, which is a
    // bound on a type that is never actually held here.
    _item: std::marker::PhantomData<fn() -> T>,
}

impl<T> SseStream<T> {
    fn new(rx: mpsc::Receiver<Result<Event, Infallible>>) -> Self {
        Self {
            rx,
            _item: std::marker::PhantomData,
        }
    }
}

impl<T> Stream for SseStream<T> {
    type Item = Result<Event, Infallible>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        // Every field is `Unpin`, so the pin carries no obligation here.
        self.get_mut().rx.poll_recv(cx)
    }
}

#[derive(serde::Serialize)]
struct OpeningReceipt {
    receipt: ReceiptDto,
}

impl OpeningReceipt {
    fn event(native: &brain_db_sdk::Receipt) -> Result<Event, ApiError> {
        let receipt = ReceiptDto::try_from(native).map_err(|error| ApiError::from_brain(&error))?;
        Event::default()
            .event("receipt")
            .json_data(Self { receipt })
            .map_err(|error| ApiError::internal(error.to_string()))
    }
}

/// Why one subscription event could not become an SSE frame. Either ends the
/// feed: skipping the event would leave a hole the subscriber cannot see.
#[derive(Debug)]
enum FrameFault {
    /// The event carried an engine value outside the contract.
    Engine(UnrecognisedEngineValue),
    /// The rendered DTO did not serialize.
    Serialize(axum::Error),
}

impl From<axum::Error> for FrameFault {
    fn from(error: axum::Error) -> Self {
        Self::Serialize(error)
    }
}

/// The SSE frame for one subscription event.
fn event_frame(event: SubscriptionEvent) -> Result<Event, FrameFault> {
    // Journal frames carry their journal position. The event timestamp records notification time.
    let Some(journal) = event.journal else {
        let body = SubscriptionEventDto::from_business(event).map_err(FrameFault::Engine)?;
        return Ok(Event::default().json_data(body)?);
    };
    let frame = match *journal {
        SubscriptionJournalEvent::Lifecycle(body) => Event::default()
            .event("lifecycle")
            .id(format_cursor(body.cursor))
            .json_data(LifecycleEventDto::from(body)),
        SubscriptionJournalEvent::Lagged(body) => Event::default()
            .event("lagged")
            .id(format_cursor(body.cursor))
            .json_data(LaggedEventDto::from(body)),
        SubscriptionJournalEvent::LiveLagged(body) => Event::default()
            .event("live_lagged")
            .id(format_cursor(body.cursor))
            .json_data(LiveLaggedEventDto::from(body)),
        SubscriptionJournalEvent::Superseded(body) => Event::default()
            .event("superseded")
            .id(format_cursor(body.cursor))
            .json_data(SupersededEventDto::from(body)),
        SubscriptionJournalEvent::Forgotten(body) => Event::default()
            .event("forgotten")
            .id(format_cursor(body.cursor))
            .json_data(ForgottenEventDto::from(body)),
        SubscriptionJournalEvent::Restored(body) => Event::default()
            .event("restored")
            .id(format_cursor(body.cursor))
            .json_data(RestoredEventDto::from(body)),
    };
    Ok(frame?)
}

/// The SSE frame for one subscription event, or `None` when the event cannot
/// be rendered and the feed must end with an error close. The fault is logged
/// for the operator; the subscriber sees only the close.
fn forwardable_frame(event: SubscriptionEvent) -> Option<Event> {
    match event_frame(event) {
        Ok(frame) => Some(frame),
        Err(FrameFault::Engine(fault)) => {
            warn!(
                field = fault.field(),
                raw = fault.raw(),
                "subscription event carried an unrecognised engine value"
            );
            None
        }
        Err(FrameFault::Serialize(error)) => {
            warn!(%error, "could not serialize a subscription event");
            None
        }
    }
}

/// `GET /v1/subscribe` — the caller's change feed, as Server-Sent Events.
///
/// Journal event IDs resume the journal after the last received position.
pub async fn subscribe(
    State(state): State<EdgeState>,
    headers: HeaderMap,
    ApiQuery(query): ApiQuery<SubscribeQuery>,
) -> Result<
    (
        HeaderMap,
        Extension<brain_db_sdk::Receipt>,
        Sse<SseStream<SubscriptionEventDto>>,
    ),
    ApiError,
> {
    let resume_from = headers
        .get("last-event-id")
        .map(|value| value.to_str())
        .transpose()
        .map_err(|_| ApiError::invalid_field("Last-Event-ID", "invalid subscription cursor"))?;

    let ident = state.resolve(&headers).await?;
    let client = state.client_for(&ident.credential).await?;

    // The space the feed is scoped to. Read here rather than in the DTO
    // because this is the authorization boundary: the feed covers who the
    // caller turned out to be, not what they asked for. `ident` rather than
    // `connection()` so a hosted tenant gets its own space and not the shared
    // service principal's.
    let mut req = query.to_request(ident.space_id(client.connection()), resume_from)?;
    ident.scope(&mut req);

    let options = call_options(&headers, &ident, client.connection())?;
    let out = client.subscribe(&req, &options).await;
    let (mut subscription, metadata) = split_answer(out)?;
    let receipt_event = match OpeningReceipt::event(metadata.receipt()) {
        Ok(event) => event,
        Err(error) => {
            if let Err(teardown) = subscription.unsubscribe(&CallOptions::default()).await {
                debug!(error = %teardown, "unsubscribe on teardown did not complete");
            }
            return Err(metadata.refusal(error));
        }
    };

    let (tx, rx) = mpsc::channel::<Result<Event, Infallible>>(CHANNEL_DEPTH);

    // The task owns the subscription for exactly as long as someone is
    // reading. `client` is moved in with it so the pooled connection the
    // stream lives on cannot be reclaimed underneath it.
    tokio::spawn(
        async move {
            let _client = client;
            let connected = tx.send(Ok(receipt_event)).await.is_ok();
            let mut reason = "ended";
            let mut final_cursor = subscription.last_cursor();

            let mut ticker = tokio::time::interval(KEEPALIVE);
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            // The first tick is immediate; a comment before any event is noise.
            ticker.tick().await;

            if connected {
                loop {
                    let next = tokio::select! {
                        () = tx.closed() => {
                            reason = "unsubscribed";
                            break;
                        },
                        // A quiet feed still has to prove the connection is alive, or
                        // an intermediary reaps it and the client sees a silent drop.
                        _ = ticker.tick() => {
                            if tx.send(Ok(Event::default().comment("keepalive"))).await.is_err() {
                                reason = "unsubscribed";
                                break;
                            }
                            continue;
                        }
                        next = subscription.next() => next,
                    };
                    let Some(next) = next else { break };
                    let event = match next {
                        Ok(e) => e,
                        Err(e) => {
                            warn!(error = %e, "subscription stream failed");
                            reason = "error";
                            break;
                        }
                    };
                    let Some(frame) = forwardable_frame(event) else {
                        reason = "error";
                        break;
                    };
                    if tx.send(Ok(frame)).await.is_err() {
                        reason = "unsubscribed";
                        break;
                    }
                    final_cursor = subscription.last_cursor();
                }
            }

            if let Err(error) = subscription.unsubscribe(&CallOptions::default()).await {
                debug!(error = %error, "unsubscribe on teardown did not complete");
            }

            if !tx.is_closed() {
                let closed = SubscriptionClosedDto {
                    final_cursor: final_cursor.map(format_cursor),
                    reason,
                };
                match Event::default().event("closed").json_data(closed) {
                    Ok(frame) => {
                        if tx.send(Ok(frame)).await.is_err() {
                            debug!("subscription reader disconnected before close frame");
                        }
                    }
                    Err(error) => warn!(%error, "could not serialize subscription close"),
                }
            }
        }
        .in_current_span(),
    );

    let mut headers = HeaderMap::new();
    metadata.apply_headers(&mut headers);
    // The native receipt rides on the response for in-process consumers, as
    // on every JSON answer.
    let receipt = Extension(metadata.receipt().clone());
    Ok((headers, receipt, Sse::new(SseStream::new(rx))))
}
