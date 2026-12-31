//! Request extractors that refuse in this API's own error envelope.
//!
//! EVERY REFUSAL LOOKS THE SAME OR THE ENVELOPE IS NOT AN ENVELOPE. A caller
//! parses one shape — `{"error":{code,message}}` — and axum's own `Json` and
//! `Query` extractors do not produce it: they reject with `text/plain`, so a
//! request that was merely missing a field came back as a bare sentence while
//! every other refusal on the same route came back as JSON. A client that
//! parsed the body saw a parse failure where the server had been perfectly
//! clear, and the error it reported was its own, not the one it was sent.
//!
//! ```text
//! POST /v1/plan  {"goal":{…}}         422 text/plain   "Failed to deserialize…"
//! POST /v1/plan  {"start":{},"goal":…} 400 application/json  {"error":{…}}
//! ```
//!
//! Both of those refuse the same request for the same reason. Only the second
//! one could be read.
//!
//! The wrappers below delegate to axum and map the rejection, so the
//! extraction behaviour is unchanged and only the refusal is rewritten. They
//! are the extractors handlers use; plain `Json` and `Query` are not.

use std::marker::PhantomData;

use axum::Json;
use axum::body::Bytes;
use axum::extract::rejection::{JsonRejection, QueryRejection};
use axum::extract::{FromRequest, FromRequestParts, Query, Request};
use axum::http::header;
use axum::http::request::Parts;
use serde::de::DeserializeOwned;

use crate::error::ApiError;

/// A JSON body, refused in this API's error envelope.
///
/// Used exactly like `axum::Json` in a handler argument.
#[derive(Debug, Clone, Copy, Default)]
pub struct ApiJson<T>(pub T);

impl<S, T> FromRequest<S> for ApiJson<T>
where
    Json<T>: FromRequest<S, Rejection = JsonRejection>,
    S: Send + Sync,
{
    type Rejection = ApiError;

    async fn from_request(req: Request, state: &S) -> Result<Self, Self::Rejection> {
        Json::<T>::from_request(req, state)
            .await
            .map(|Json(v)| Self(v))
            .map_err(|e| ApiError::invalid_input(e.status(), body_message(&e)))
    }
}

/// A JSON body the route may go without, refused in this API's error
/// envelope.
///
/// `None` is a request that sent nothing: an absent or empty body, whatever
/// its `Content-Type`. A non-empty body is always read as JSON — without a
/// `Content-Type` too — and refused exactly as [`ApiJson`] refuses it, so a
/// body is never discarded unread. A non-empty body sent under a non-JSON
/// `Content-Type` is refused `415`.
#[derive(Debug, Clone, Copy, Default)]
pub struct OptionalApiJson<T>(pub Option<T>);

impl<S, T> FromRequest<S> for OptionalApiJson<T>
where
    T: DeserializeOwned,
    S: Send + Sync,
{
    type Rejection = ApiError;

    async fn from_request(req: Request, state: &S) -> Result<Self, Self::Rejection> {
        let declared_non_json = req
            .headers()
            .get(header::CONTENT_TYPE)
            .is_some_and(|v| !is_json_content_type(v));
        let bytes = Bytes::from_request(req, state).await.map_err(|e| {
            ApiError::invalid_input(
                e.status(),
                format!("request body could not be read: {}", cause(&e)),
            )
        })?;
        if bytes.is_empty() {
            return Ok(Self(None));
        }
        if declared_non_json {
            return Err(ApiError::invalid_input(
                axum::http::StatusCode::UNSUPPORTED_MEDIA_TYPE,
                "request body must be sent as application/json",
            ));
        }
        Json::<T>::from_bytes(&bytes)
            .map(|Json(v)| Self(Some(v)))
            .map_err(|e| ApiError::invalid_input(e.status(), body_message(&e)))
    }
}

/// `application/json` or any `application/*+json`, as `axum::Json` accepts.
fn is_json_content_type(value: &header::HeaderValue) -> bool {
    let Ok(value) = value.to_str() else {
        return false;
    };
    let essence = value.split(';').next().unwrap_or_default().trim();
    let Some((kind, subtype)) = essence.split_once('/') else {
        return false;
    };
    kind.eq_ignore_ascii_case("application")
        && (subtype.eq_ignore_ascii_case("json")
            || subtype
                .rsplit_once('+')
                .is_some_and(|(_, suffix)| suffix.eq_ignore_ascii_case("json")))
}

/// A query string, refused in this API's error envelope.
///
/// A query that names a parameter the route does not take is refused `422`,
/// as a JSON body naming an unknown field is: the request is well formed but
/// asks for something the route does not do. Any other refusal keeps the
/// status axum chose.
#[derive(Debug, Clone, Copy, Default)]
pub struct ApiQuery<T>(pub T);

impl<S, T> FromRequestParts<S> for ApiQuery<T>
where
    T: DeserializeOwned,
    S: Send + Sync,
{
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, Self::Rejection> {
        Query::<T>::from_request_parts(parts, state)
            .await
            .map(|Query(v)| Self(v))
            .map_err(|e: QueryRejection| {
                let detail = cause(&e);
                let status = if detail.contains("unknown field `") {
                    axum::http::StatusCode::UNPROCESSABLE_ENTITY
                } else {
                    e.status()
                };
                ApiError::invalid_input(status, format!("invalid query string: {detail}"))
            })
    }
}

/// How much of an unclaimed body is read before it is called non-empty.
///
/// Only the emptiness of the body matters, so nothing beyond this is read; a
/// body larger than this is non-empty by the only measure this applies.
const EMPTINESS_PROBE_BYTES: usize = 64;

/// A route that takes no request body.
///
/// The route acts on what the caller's credential already names, so a body
/// could only name something else. `EFFECT` says what the route does instead,
/// and completes the sentence the refusal builds.
pub trait BodylessRoute {
    /// What the route does, in the caller's terms.
    const EFFECT: &'static str;
}

/// Refuses a request that carries a body on a route that takes none.
///
/// A body no extractor claims is discarded, so a request that names a target
/// in its body succeeds having acted on a different one and reports success.
/// Here that request is refused with `400` and told what the route does.
///
/// An absent body, an empty body and `Content-Length: 0` all pass unchanged.
/// This reads the body, so it is written last in a handler's argument list.
pub struct NoBody<R>(PhantomData<R>);

impl<R> std::fmt::Debug for NoBody<R> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("NoBody")
    }
}

impl<S, R> FromRequest<S> for NoBody<R>
where
    S: Send + Sync,
    R: BodylessRoute,
{
    type Rejection = ApiError;

    async fn from_request(req: Request, _state: &S) -> Result<Self, Self::Rejection> {
        let method = req.method().clone();
        let path = req.uri().path().to_owned();
        let declared = req
            .headers()
            .get(header::CONTENT_LENGTH)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.parse::<u64>().ok());

        // A declared length settles it without reading. Without one the body
        // may still be chunked, so it is read — nothing else claims it.
        let empty = match declared {
            Some(len) => len == 0,
            None => matches!(
                axum::body::to_bytes(req.into_body(), EMPTINESS_PROBE_BYTES).await,
                Ok(bytes) if bytes.is_empty()
            ),
        };

        if empty {
            return Ok(Self(PhantomData));
        }
        Err(ApiError::bad_request(format!(
            "{method} {path} takes no request body: {}. The body was refused \
             rather than ignored; remove it and retry.",
            R::EFFECT
        )))
    }
}

/// What was wrong with the body, in the caller's terms.
///
/// Axum's own text names the Rust type it failed to build — "into the target
/// type" — which is this server's business and not the caller's. The variant
/// says which of the three failures happened; the detail after it is axum's,
/// because it names the field or the byte offset and that is the useful part.
fn body_message(rejection: &JsonRejection) -> String {
    let detail = cause(rejection);
    match rejection {
        JsonRejection::JsonDataError(_) => format!("malformed request body: {detail}"),
        JsonRejection::JsonSyntaxError(_) => format!("request body is not valid JSON: {detail}"),
        JsonRejection::MissingJsonContentType(_) => {
            "request body must be sent as application/json".to_string()
        }
        _ => format!("request body could not be read: {detail}"),
    }
}

/// The innermost reason, with axum's framing stripped.
///
/// A rejection's `Display` is a sentence wrapping its source; the source is
/// serde's own message, which names the field. Taking the source where there
/// is one keeps the part a caller can act on and drops the part about this
/// server's types.
fn cause(e: &(dyn std::error::Error + 'static)) -> String {
    let mut current: &(dyn std::error::Error + 'static) = e;
    while let Some(source) = current.source() {
        current = source;
    }
    current.to_string()
}

#[cfg(test)]
mod extract_tests {
    use super::*;
    use axum::body::Body;
    use axum::http::{Request as HttpRequest, StatusCode, header};
    use axum::response::IntoResponse;
    use serde::Deserialize;

    #[derive(Debug, Deserialize)]
    struct Shape {
        start: String,
    }

    async fn refuse(body: &'static str, content_type: Option<&str>) -> (StatusCode, String) {
        let mut req = HttpRequest::builder().method("POST").uri("/");
        if let Some(ct) = content_type {
            req = req.header(header::CONTENT_TYPE, ct);
        }
        let req = req.body(Body::from(body)).unwrap();
        let err = ApiJson::<Shape>::from_request(req, &())
            .await
            .err()
            .unwrap();
        // Read both off the RESPONSE, which is what a caller actually gets.
        let resp = err.into_response();
        let status = resp.status();
        let bytes = axum::body::to_bytes(resp.into_body(), 64 * 1024)
            .await
            .unwrap();
        (status, String::from_utf8(bytes.to_vec()).unwrap())
    }

    #[derive(Debug, Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Filter {
        #[serde(default)]
        limit: Option<u32>,
    }

    async fn query(q: &str) -> Result<Filter, StatusCode> {
        let req = HttpRequest::builder()
            .uri(format!("/?{q}"))
            .body(Body::empty())
            .unwrap();
        let (mut parts, _) = req.into_parts();
        ApiQuery::<Filter>::from_request_parts(&mut parts, &())
            .await
            .map(|ApiQuery(f)| f)
            .map_err(|e| e.into_response().status())
    }

    /// A parameter the route does not take is refused 422, like an unknown
    /// body field; a value that does not parse stays a 400.
    #[tokio::test]
    async fn an_unknown_query_parameter_is_refused_unprocessable() {
        assert_eq!(query("limit=5").await.unwrap().limit, Some(5));
        assert_eq!(
            query("limit=5&as_of=9").await.unwrap_err(),
            StatusCode::UNPROCESSABLE_ENTITY
        );
        assert_eq!(
            query("limit=many").await.unwrap_err(),
            StatusCode::BAD_REQUEST
        );
    }

    /// The whole point: a refusal a client can parse.
    #[tokio::test]
    async fn a_missing_field_refuses_in_the_error_envelope() {
        let (status, body) = refuse(r#"{"goal":"x"}"#, Some("application/json")).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        let v: serde_json::Value = serde_json::from_str(&body).expect("the body IS json");
        assert_eq!(v["code"], "validation.failed");
        assert_eq!(v["errors"][0]["field"], "start", "{v}");
        assert_eq!(v["errors"][0]["code"], "required", "{v}");
        // The caller is told which field, and not which Rust type.
        let message = v["detail"].as_str().unwrap();
        assert!(message.contains("start"), "names the field: {message}");
        assert!(
            !message.contains("target type"),
            "does not name this server's types: {message}"
        );
    }

    /// Syntax and schema are different failures and keep different statuses —
    /// one is "this is not JSON", the other is "this is not the right JSON".
    #[tokio::test]
    async fn a_syntax_error_and_a_schema_error_stay_apart() {
        let (syntax, body) = refuse("{not json", Some("application/json")).await;
        assert_eq!(syntax, StatusCode::BAD_REQUEST);
        let v: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert!(
            v["detail"].as_str().unwrap().contains("not valid JSON"),
            "{body}"
        );
    }

    /// A body sent without the JSON content type is its own failure, and
    /// telling the caller to fix the field would send them after the wrong
    /// thing.
    #[tokio::test]
    async fn a_missing_content_type_says_so() {
        let (status, body) = refuse(r#"{"start":"x"}"#, None).await;
        assert_eq!(status, StatusCode::UNSUPPORTED_MEDIA_TYPE);
        let v: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert!(
            v["detail"].as_str().unwrap().contains("application/json"),
            "{body}"
        );
    }

    #[derive(Debug)]
    struct Erasure;

    impl BodylessRoute for Erasure {
        const EFFECT: &'static str = "it erases your own thing";
    }

    async fn no_body(body: Body, content_length: Option<&str>) -> Result<(), String> {
        let mut req = HttpRequest::builder().method("DELETE").uri("/v1/things");
        if let Some(len) = content_length {
            req = req.header(header::CONTENT_LENGTH, len);
        }
        let req = req.body(body).unwrap();
        match NoBody::<Erasure>::from_request(req, &()).await {
            Ok(_) => Ok(()),
            Err(e) => {
                let resp = e.into_response();
                assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
                let bytes = axum::body::to_bytes(resp.into_body(), 64 * 1024)
                    .await
                    .unwrap();
                let v: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
                Err(v["detail"].as_str().unwrap().to_owned())
            }
        }
    }

    /// Nothing sent, in each of the three ways a client sends nothing.
    #[tokio::test]
    async fn an_empty_body_passes_however_it_is_sent() {
        assert!(no_body(Body::empty(), None).await.is_ok());
        assert!(no_body(Body::empty(), Some("0")).await.is_ok());
        assert!(no_body(Body::from(""), None).await.is_ok());
    }

    /// The refusal names the route and what it does, so the caller learns
    /// what their body would have been read as.
    #[tokio::test]
    async fn a_body_is_refused_and_the_route_explained() {
        let message = no_body(Body::from(r#"{"thing":"other"}"#), None)
            .await
            .unwrap_err();
        assert!(message.contains("DELETE /v1/things"), "{message}");
        assert!(message.contains("takes no request body"), "{message}");
        assert!(message.contains("it erases your own thing"), "{message}");
    }

    /// A body past the emptiness probe is non-empty by the only measure this
    /// applies, and is refused rather than read to the end.
    #[tokio::test]
    async fn a_body_larger_than_the_probe_is_refused() {
        let big = "x".repeat(EMPTINESS_PROBE_BYTES * 4);
        assert!(no_body(Body::from(big), None).await.is_err());
    }

    #[derive(Debug, Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Strict {
        #[serde(default)]
        start: Option<String>,
    }

    async fn optional<T: DeserializeOwned>(
        body: &'static str,
        content_type: Option<&str>,
    ) -> Result<Option<T>, (StatusCode, serde_json::Value)> {
        let mut req = HttpRequest::builder().method("POST").uri("/");
        if let Some(ct) = content_type {
            req = req.header(header::CONTENT_TYPE, ct);
        }
        let req = req.body(Body::from(body)).unwrap();
        match OptionalApiJson::<T>::from_request(req, &()).await {
            Ok(OptionalApiJson(v)) => Ok(v),
            Err(e) => {
                let resp = e.into_response();
                let status = resp.status();
                let bytes = axum::body::to_bytes(resp.into_body(), 64 * 1024)
                    .await
                    .unwrap();
                Err((status, serde_json::from_slice(&bytes).unwrap()))
            }
        }
    }

    /// Nothing sent is the absent case, whatever the declared type.
    #[tokio::test]
    async fn an_optional_body_that_is_empty_is_absent_under_any_content_type() {
        for ct in [None, Some("application/json"), Some("text/plain")] {
            assert!(optional::<Shape>("", ct).await.unwrap().is_none(), "{ct:?}");
        }
    }

    /// A JSON body is read with or without its declared type, and under a
    /// structured `+json` type.
    #[tokio::test]
    async fn an_optional_body_is_parsed_with_or_without_content_type() {
        for ct in [
            None,
            Some("application/json"),
            Some("application/json; charset=utf-8"),
            Some("application/problem+json"),
        ] {
            let shape = optional::<Shape>(r#"{"start":"here"}"#, ct)
                .await
                .unwrap()
                .expect("present");
            assert_eq!(shape.start, "here", "{ct:?}");
        }
    }

    /// A malformed optional body is refused with exactly the status and
    /// envelope `ApiJson` gives the same body.
    #[tokio::test]
    async fn an_optional_body_is_refused_as_api_json_refuses_it() {
        for body in ["{not json", r#"{"goal":"x"}"#, r#"{"start":5}"#] {
            let (status, v) = optional::<Shape>(body, Some("application/json"))
                .await
                .unwrap_err();
            let (api_status, api_body) = refuse(body, Some("application/json")).await;
            let api: serde_json::Value = serde_json::from_str(&api_body).unwrap();
            assert_eq!(status, api_status, "{body}");
            assert_eq!(v, api, "{body}");
            // Without a Content-Type the body is still read and refused the same.
            let (bare_status, bare) = optional::<Shape>(body, None).await.unwrap_err();
            assert_eq!((bare_status, bare), (status, v), "{body}");
        }
    }

    /// An unknown field is refused or accepted exactly as `ApiJson` does it:
    /// the target type decides.
    #[tokio::test]
    async fn an_optional_body_treats_unknown_fields_as_api_json_does() {
        let (status, v) = optional::<Strict>(r#"{"other":1}"#, None)
            .await
            .unwrap_err();
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(v["code"], "validation.failed");
        let req = HttpRequest::builder()
            .method("POST")
            .uri("/")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(r#"{"other":1}"#))
            .unwrap();
        let api = ApiJson::<Strict>::from_request(req, &()).await.unwrap_err();
        assert_eq!(api.into_response().status(), status);
        let known = optional::<Strict>(r#"{"start":"x"}"#, None)
            .await
            .unwrap()
            .expect("present");
        assert_eq!(known.start.as_deref(), Some("x"));

        let lenient = optional::<Shape>(r#"{"start":"x","other":1}"#, None)
            .await
            .unwrap()
            .expect("present");
        assert_eq!(lenient.start, "x");
    }

    /// A body declared as something other than JSON is refused, not dropped.
    #[tokio::test]
    async fn an_optional_body_under_a_non_json_content_type_is_refused() {
        let (status, v) = optional::<Shape>(r#"{"start":"x"}"#, Some("text/plain"))
            .await
            .unwrap_err();
        assert_eq!(status, StatusCode::UNSUPPORTED_MEDIA_TYPE);
        assert_eq!(v["code"], "request.unsupported_media");
    }

    /// A body that IS the right shape still extracts, unchanged.
    #[tokio::test]
    async fn a_valid_body_is_extracted_as_before() {
        let req = HttpRequest::builder()
            .method("POST")
            .uri("/")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(r#"{"start":"here"}"#))
            .unwrap();
        let ApiJson(shape) = ApiJson::<Shape>::from_request(req, &()).await.unwrap();
        assert_eq!(shape.start, "here");
    }
}
