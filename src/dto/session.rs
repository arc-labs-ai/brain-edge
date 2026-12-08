//! Session-lifecycle request/response DTOs — the public JSON contract for the
//! `/v1/sessions` verbs (provision, list, erase).
//!
//! A session is a conversation-scoped grouping inside a space
//! (`SESSION_CREATE` / `SESSION_LIST` / `SESSION_DELETE`, opcodes `0x0073`–
//! `0x0075`). Like the space verbs, these run against the caller's effective
//! space, resolved from `act_as`; unlike them, a session has an id of its own,
//! so create and delete name one.
//!
//! A session id is a `u64` on the wire and a JSON number here — NOT a UUID.
//! It is the same id `EncodeBody.session` already carries, so a memory and the
//! session it was written into share one representation.
//!
//! Each response names its space as `GET /v1/whoami` does: `space_id` is the
//! id the deployment names the space by, and `brain_space_id` is Brain's
//! storage id. The two are equal on a self-host edge.

// Field names are the API; see `dto/space.rs` for the manifest note.
#![allow(missing_docs)]

use brain_db_sdk::wire::types::{
    SessionCreateRequest, SessionCreateResponse, SessionDeleteRequest, SessionDeleteResponse,
    SessionListRequest, SessionListResponse,
};
use serde::{Deserialize, Serialize};

use crate::dto::uuid_string;
use crate::port::ResolvedCredential;

/// Default page size for `GET /v1/sessions` when the client omits `limit`.
const DEFAULT_LIST_LIMIT: u32 = 50;
/// Hard ceiling on the page size.
const MAX_LIST_LIMIT: u32 = 500;

#[derive(Debug, Deserialize)]
pub struct CreateSessionBody {
    /// The session id to provision. Client-chosen so a caller can make its
    /// own conversation id the session id rather than keeping a mapping; the
    /// op is idempotent on it.
    pub session_id: u64,
    /// Optional human label.
    #[serde(default)]
    pub title: Option<String>,
}

impl CreateSessionBody {
    /// Build the wire request.
    #[must_use]
    pub fn to_request(&self) -> SessionCreateRequest {
        SessionCreateRequest {
            session_id: self.session_id,
            title: self.title.clone(),
            request_id: brain_db_sdk::new_id(),
            act_as: None,
        }
    }
}

#[derive(Debug, Default, Deserialize)]
pub struct ListSessionsQuery {
    /// Page size. Clamped rather than rejected.
    #[serde(default)]
    pub limit: Option<u32>,
}

impl ListSessionsQuery {
    #[must_use]
    pub fn to_request(&self) -> SessionListRequest {
        SessionListRequest {
            limit: self
                .limit
                .filter(|n| *n > 0)
                .map_or(DEFAULT_LIST_LIMIT, |n| n.min(MAX_LIST_LIMIT)),
            act_as: None,
        }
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
        request_id: brain_db_sdk::new_id(),
        act_as: None,
    }
}

#[derive(Debug, Serialize)]
pub struct SessionProvisionDto {
    /// The id the deployment names the space by, as `WhoamiDto::space_id`.
    pub space_id: String,
    /// Brain's storage id for the space, as `WhoamiDto::brain_space_id`.
    pub brain_space_id: String,
    pub session_id: u64,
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
        let brain_space_id = uuid_string(&r.space_id);
        Self {
            space_id: ident.public_space_id(&brain_space_id),
            brain_space_id,
            session_id: r.session_id,
            created: r.created,
            created_at_unix_nanos: r.created_at_unix_nanos,
            last_active_unix_nanos: r.last_active_unix_nanos,
            memory_count: r.memory_count,
        }
    }
}

#[derive(Debug, Serialize)]
pub struct SessionSummaryDto {
    pub session_id: u64,
    pub created_at_unix_nanos: u64,
    pub last_active_unix_nanos: u64,
    pub title: Option<String>,
    pub memory_count: u32,
}

#[derive(Debug, Serialize)]
pub struct ListSessionsResponseDto {
    /// The id the deployment names the space by, as `WhoamiDto::space_id`.
    pub space_id: String,
    /// Brain's storage id for the space, as `WhoamiDto::brain_space_id`.
    pub brain_space_id: String,
    pub sessions: Vec<SessionSummaryDto>,
}

impl ListSessionsResponseDto {
    /// Brain's page, with the space named for `ident`'s deployment.
    #[must_use]
    pub fn for_identity(ident: &ResolvedCredential, r: SessionListResponse) -> Self {
        let brain_space_id = uuid_string(&r.space_id);
        Self {
            space_id: ident.public_space_id(&brain_space_id),
            brain_space_id,
            sessions: r
                .sessions
                .into_iter()
                .map(|s| SessionSummaryDto {
                    session_id: s.session_id,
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
    /// Brain's storage id for the space, as `WhoamiDto::brain_space_id`.
    pub brain_space_id: String,
    pub session_id: u64,
    /// `false` when the session had no row — already erased, or never written
    /// to.
    pub existed: bool,
    pub memories_forgotten: u64,
}

impl SessionErasedDto {
    /// Brain's answer, with the space named for `ident`'s deployment.
    #[must_use]
    pub fn for_identity(ident: &ResolvedCredential, r: SessionDeleteResponse) -> Self {
        let brain_space_id = uuid_string(&r.space_id);
        Self {
            space_id: ident.public_space_id(&brain_space_id),
            brain_space_id,
            session_id: r.session_id,
            existed: r.existed,
            memories_forgotten: r.memories_forgotten,
        }
    }
}

#[cfg(test)]
mod session_tests {
    use super::*;

    #[test]
    fn create_takes_the_caller_s_own_id_verbatim() {
        let req = CreateSessionBody {
            session_id: 42,
            title: Some("  planning  ".into()),
        }
        .to_request();
        assert_eq!(req.session_id, 42, "client-chosen, so it is not remapped");
        assert_eq!(req.title.as_deref(), Some("  planning  "));
        assert!(req.act_as.is_none());
    }

    #[test]
    fn list_limit_defaults_and_clamps() {
        assert_eq!(
            ListSessionsQuery { limit: None }.to_request().limit,
            DEFAULT_LIST_LIMIT
        );
        assert_eq!(
            ListSessionsQuery {
                limit: Some(100_000)
            }
            .to_request()
            .limit,
            MAX_LIST_LIMIT
        );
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
        }
    }

    #[test]
    fn a_session_id_is_a_number_not_a_uuid() {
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
        // The same representation `EncodeBody.session` carries, so a memory
        // and the session it was written into share one id form.
        let json = serde_json::to_value(&dto).unwrap();
        assert_eq!(json["session_id"], serde_json::json!(9));
        assert!(
            json["space_id"].as_str().unwrap().contains('-'),
            "a space id IS a uuid, unlike the session id beside it"
        );
    }

    #[test]
    fn listing_projects_every_row() {
        let page = ListSessionsResponseDto::for_identity(
            &self_host(),
            SessionListResponse {
                space_id: [1u8; 16],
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
        assert_eq!(page.sessions.len(), 2);
        assert_eq!(page.sessions[0].title.as_deref(), Some("a"));
        assert!(page.sessions[1].title.is_none());
    }
}
