//! Session-lifecycle request/response DTOs — the public JSON contract for the
//! `/v1/sessions` operations.
//!
//! A session groups memories inside the caller's effective space.
//!
//! Session ids are `u64` on the native wire. The single-session resource
//! uses a decimal string for its id and a JSON number for its memory count.
//! Collection and mutation responses name the space as `GET /v1/whoami` does.

// Field names are the API; see `dto/space.rs` for the manifest note.
#![allow(missing_docs)]

use crate::dto::DecimalU64;
use brain_db_sdk::wire::types::{
    SESSION_LIST_MAX_LIMIT, SessionCreateRequest, SessionCreateResponse, SessionDeleteRequest,
    SessionDeleteResponse, SessionListRequest, SessionListResponse, SessionView,
};
use serde::{Deserialize, Serialize};

use crate::error::ApiError;
use crate::port::ResolvedCredential;
use crate::wire_text::UuidText;

/// A memory row's session as JSON: a decimal string, or `null` for a
/// sessionless memory (Brain's session `0` names no session).
#[must_use]
pub fn row_session_id(session_id: u64) -> Option<String> {
    (session_id != 0).then(|| session_id.to_string())
}

/// Default page size for `GET /v1/sessions` when the client omits `limit`.
const DEFAULT_LIST_LIMIT: u32 = 50;

#[derive(Debug, Deserialize)]
pub struct CreateSessionBody {
    /// The session id to provision. Client-chosen so a caller can make its
    /// own conversation id the session id rather than keeping a mapping; the
    /// op is idempotent on it.
    /// Canonical decimal string. `"0"`, also what an omitted id decodes to,
    /// names no session, and Brain refuses it on create (`InvalidField`).
    #[serde(default)]
    pub session_id: DecimalU64,
    /// Optional human label.
    #[serde(default)]
    pub title: Option<String>,
}

impl CreateSessionBody {
    /// Build the wire request.
    #[must_use]
    pub fn to_request(&self) -> SessionCreateRequest {
        SessionCreateRequest {
            session_id: self.session_id.get(),
            title: self.title.clone(),

            act_as: None,
        }
    }
}

/// `GET /v1/sessions` query parameters: one cursor page of the caller's
/// space's sessions, most recently active first.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ListSessionsQuery {
    /// Page size in `1..=1000`; omitted → 50.
    limit: Option<String>,
    /// The hex `meta.next_cursor` of the previous page; omitted → first page.
    cursor: Option<String>,
}

impl ListSessionsQuery {
    /// The native request, unscoped.
    ///
    /// # Errors
    /// `400 request.invalid` naming `limit` outside `1..=1000` or not an
    /// unsigned integer, and naming `cursor` when it is not the hex token a
    /// previous page returned.
    pub fn into_request(self) -> Result<SessionListRequest, ApiError> {
        let (limit, cursor) = super::page_query(
            self.limit.as_deref(),
            self.cursor.as_deref(),
            DEFAULT_LIST_LIMIT,
            SESSION_LIST_MAX_LIMIT,
        )?;
        Ok(SessionListRequest {
            limit,
            cursor,
            act_as: None,
        })
    }
}

#[derive(Debug, Default, Deserialize)]
pub struct DeleteSessionQuery {
    /// Hard erasure rather than a soft tombstone. Defaults to soft, so the
    /// destructive form has to be asked for by name.
    #[serde(default)]
    pub hard: bool,
}

/// Build the wire delete request for `id`.
#[must_use]
pub fn delete_session_request(id: u64, query: &DeleteSessionQuery) -> SessionDeleteRequest {
    SessionDeleteRequest {
        session_id: id,
        hard: query.hard,

        act_as: None,
    }
}

#[derive(Debug, Serialize)]
pub struct SessionProvisionDto {
    /// The id the deployment names the space by, as `WhoamiDto::space_id`.
    pub space_id: String,
    /// Session ID as a decimal string.
    pub session_id: String,
    /// Whether THIS call created it; the op is idempotent.
    pub created: bool,
    pub created_at_unix_nanos: u64,
    pub last_active_unix_nanos: u64,
    pub memory_count: u32,
}

impl SessionProvisionDto {
    /// Brain's answer, with the space named for `ident`'s deployment.
    #[must_use]
    pub fn for_identity(ident: &ResolvedCredential, r: SessionCreateResponse) -> Self {
        Self {
            space_id: ident.public_space_id(&UuidText::render(&r.space_id)),
            session_id: r.session_id.to_string(),
            created: r.created,
            created_at_unix_nanos: r.created_at_unix_nanos,
            last_active_unix_nanos: r.last_active_unix_nanos,
            memory_count: r.memory_count,
        }
    }
}

#[derive(Debug, Serialize)]
pub struct SessionDetailDto {
    pub session_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    pub memory_count: u32,
    pub created_at: u64,
    pub last_active: u64,
}

impl From<SessionView> for SessionDetailDto {
    fn from(session: SessionView) -> Self {
        Self {
            session_id: session.session_id.to_string(),
            title: session.title,
            memory_count: session.memory_count,
            created_at: session.created_at_unix_nanos,
            last_active: session.last_active_unix_nanos,
        }
    }
}

#[derive(Debug, Serialize)]
pub struct SessionSummaryDto {
    /// Session ID as a decimal string.
    pub session_id: String,
    pub created_at_unix_nanos: u64,
    pub last_active_unix_nanos: u64,
    pub title: Option<String>,
    pub memory_count: u32,
}

#[derive(Debug, Serialize)]
pub struct ListSessionsMetaDto {
    /// The id the deployment names the space by, as `WhoamiDto::space_id`.
    pub space_id: String,
    /// Hex continuation token; absent on the last page. A page may hold
    /// fewer than `limit` sessions, even none, and still carry one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
}

/// One cursor page of sessions, most recently active first.
#[derive(Debug, Serialize)]
pub struct ListSessionsResponseDto {
    pub data: Vec<SessionSummaryDto>,
    pub meta: ListSessionsMetaDto,
}

impl ListSessionsResponseDto {
    /// Brain's page, with the space named for `ident`'s deployment.
    #[must_use]
    pub fn for_identity(ident: &ResolvedCredential, r: SessionListResponse) -> Self {
        Self {
            meta: ListSessionsMetaDto {
                space_id: ident.public_space_id(&UuidText::render(&r.space_id)),
                next_cursor: super::next_cursor(&r.next_cursor),
            },
            data: r
                .sessions
                .into_iter()
                .map(|s| SessionSummaryDto {
                    session_id: s.session_id.to_string(),
                    created_at_unix_nanos: s.created_at_unix_nanos,
                    last_active_unix_nanos: s.last_active_unix_nanos,
                    title: s.title,
                    memory_count: s.memory_count,
                })
                .collect(),
        }
    }
}

#[derive(Debug, Serialize)]
pub struct SessionErasedDto {
    /// The id the deployment names the space by, as `WhoamiDto::space_id`.
    pub space_id: String,
    /// Session ID as a decimal string.
    pub session_id: String,
    /// `false` when the session had no row — already erased, or never written
    /// to.
    pub existed: bool,
    pub memories_forgotten: u64,
}

impl SessionErasedDto {
    /// Brain's answer, with the space named for `ident`'s deployment.
    #[must_use]
    pub fn for_identity(ident: &ResolvedCredential, r: SessionDeleteResponse) -> Self {
        Self {
            space_id: ident.public_space_id(&UuidText::render(&r.space_id)),
            session_id: r.session_id.to_string(),
            existed: r.existed,
            memories_forgotten: r.memories_forgotten,
        }
    }
}

#[cfg(test)]
mod session_tests {
    use super::*;

    #[test]
    fn create_maps_a_canonical_decimal_session_id() {
        let body_json = |id: &str| format!(r#"{{"title":"  planning  ","session_id":{id}}}"#);
        let body: CreateSessionBody =
            serde_json::from_str(&body_json(r#""9007199254740993""#)).unwrap();
        let req = body.to_request();
        assert_eq!(req.session_id, 9_007_199_254_740_993);
        assert!(req.act_as.is_none());
        assert_eq!(req.title.as_deref(), Some("  planning  "));
    }

    #[test]
    fn create_refuses_invalid_session_ids() {
        for id in ["7", r#""07""#] {
            let json = format!(r#"{{"title":"  planning  ","session_id":{id}}}"#);
            assert!(
                serde_json::from_str::<CreateSessionBody>(&json).is_err(),
                "{json}"
            );
        }
    }

    fn list(raw: &str) -> Result<SessionListRequest, String> {
        let pairs: serde_json::Map<String, serde_json::Value> = raw
            .split('&')
            .filter(|pair| !pair.is_empty())
            .map(|pair| {
                let (name, value) = pair.split_once('=').unwrap_or((pair, ""));
                (name.to_owned(), serde_json::Value::from(value))
            })
            .collect();
        let query: ListSessionsQuery =
            serde_json::from_value(pairs.into()).map_err(|error| error.to_string())?;
        query
            .into_request()
            .map_err(|error| error.message().to_owned())
    }

    #[test]
    fn list_defaults_to_fifty_from_the_first_page() {
        let request = list("").expect("defaults");
        assert_eq!(request.limit, 50);
        assert_eq!(request.cursor, Vec::<u8>::new());
        assert!(request.act_as.is_none());
    }

    #[test]
    fn list_limit_is_bounded_by_brains_ceiling() {
        assert_eq!(list("limit=1").expect("lower bound").limit, 1);
        assert_eq!(
            list("limit=1000").expect("upper bound").limit,
            SESSION_LIST_MAX_LIMIT
        );
        for raw in ["limit=0", "limit=1001", "limit=100000"] {
            assert_eq!(list(raw).expect_err(raw), "limit: must be in 1..=1000");
        }
        for raw in ["limit=-1", "limit=ten", "limit="] {
            assert_eq!(
                list(raw).expect_err(raw),
                "limit: must be an unsigned integer"
            );
        }
    }

    #[test]
    fn list_cursor_is_the_hex_token_a_page_returned() {
        assert_eq!(
            list("limit=2&cursor=00ff10").expect("hex cursor").cursor,
            vec![0x00, 0xff, 0x10]
        );
        for raw in ["cursor=", "cursor=zz", "cursor=abc", "cursor=0x10"] {
            assert_eq!(
                list(raw).expect_err(raw),
                "cursor: must be a hex continuation token"
            );
        }
        let unknown = list("limit=5&space=other").expect_err("unknown parameter");
        assert!(unknown.contains("unknown field"), "{unknown}");
    }

    #[test]
    fn delete_is_soft_unless_hard_is_asked_for_by_name() {
        let soft = delete_session_request(7, &DeleteSessionQuery::default());
        assert!(
            !soft.hard,
            "a bare DELETE must not be the irreversible form"
        );
        let hard = delete_session_request(7, &DeleteSessionQuery { hard: true });
        assert!(hard.hard);
        assert_eq!(hard.session_id, 7);
    }

    fn self_host() -> ResolvedCredential {
        ResolvedCredential {
            credential: "k".into(),
            tenant: None,
            act_as: None,
            key_space: None,
        }
    }

    #[test]
    fn a_sessionless_row_has_a_null_session() {
        assert_eq!(row_session_id(0), None);
        assert_eq!(row_session_id(9).as_deref(), Some("9"));
        assert_eq!(
            row_session_id(u64::MAX).as_deref(),
            Some("18446744073709551615")
        );
    }

    #[test]
    fn a_session_id_is_a_decimal_string() {
        let dto = SessionProvisionDto::for_identity(
            &self_host(),
            SessionCreateResponse {
                space_id: [0u8; 16],
                session_id: 9,
                created: true,
                created_at_unix_nanos: 1,
                last_active_unix_nanos: 2,
                memory_count: 0,
            },
        );
        let json = serde_json::to_value(&dto).unwrap();
        assert_eq!(json["session_id"], "9");
        assert!(
            json["space_id"].as_str().unwrap().contains('-'),
            "a space id IS a uuid, unlike the session id beside it"
        );
    }

    /// A key bound by name names its space by that name; Brain's storage id
    /// never reaches the body.
    #[test]
    fn a_named_space_is_reported_by_its_name_only() {
        let space = "01a26961-64f5-7c00-bb01-0def32cfc36b";
        let storage = brain_db_sdk::derive_space_id("acme", space);
        let named = ResolvedCredential {
            key_space: Some(space.into()),
            ..self_host()
        };
        let dto = SessionErasedDto::for_identity(
            &named,
            SessionDeleteResponse {
                space_id: storage,
                session_id: 3,
                existed: true,
                memories_forgotten: 2,
            },
        );
        let json = serde_json::to_value(&dto).unwrap();
        assert_eq!(json["space_id"], space);
        assert!(json.get("brain_space_id").is_none(), "{json}");
        assert!(
            !json.to_string().contains(&UuidText::render(&storage)),
            "{json}"
        );
    }

    #[test]
    fn listing_projects_every_row() {
        let page = ListSessionsResponseDto::for_identity(
            &self_host(),
            SessionListResponse {
                space_id: [1u8; 16],
                next_cursor: Vec::new(),
                sessions: vec![
                    brain_db_sdk::wire::types::SessionView {
                        session_id: 1,
                        created_at_unix_nanos: 10,
                        last_active_unix_nanos: 11,
                        title: Some("a".into()),
                        memory_count: 2,
                    },
                    brain_db_sdk::wire::types::SessionView {
                        session_id: 2,
                        created_at_unix_nanos: 20,
                        last_active_unix_nanos: 21,
                        title: None,
                        memory_count: 0,
                    },
                ],
            },
        );
        assert_eq!(page.data.len(), 2);
        assert_eq!(page.data[0].title.as_deref(), Some("a"));
        assert!(page.data[1].title.is_none());
    }

    #[test]
    fn a_page_names_its_space_and_omits_the_cursor_on_the_last_page() {
        let page = |next_cursor| {
            serde_json::to_value(ListSessionsResponseDto::for_identity(
                &self_host(),
                SessionListResponse {
                    space_id: [0u8; 16],
                    sessions: vec![brain_db_sdk::wire::types::SessionView {
                        session_id: 7,
                        created_at_unix_nanos: 1,
                        last_active_unix_nanos: 2,
                        title: None,
                        memory_count: 3,
                    }],
                    next_cursor,
                },
            ))
            .unwrap()
        };
        let row = serde_json::json!({
            "session_id": "7",
            "created_at_unix_nanos": 1,
            "last_active_unix_nanos": 2,
            "title": null,
            "memory_count": 3
        });
        let space = "00000000-0000-0000-0000-000000000000";
        assert_eq!(
            page(Vec::new()),
            serde_json::json!({"data": [row], "meta": {"space_id": space}})
        );
        assert_eq!(
            page(vec![0xab, 0x01]),
            serde_json::json!({"data": [row], "meta": {"space_id": space, "next_cursor": "ab01"}})
        );
    }
}
