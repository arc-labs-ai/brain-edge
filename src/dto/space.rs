//! Space-lifecycle request/response DTOs — the public JSON contract for the
//! `/v1/spaces` verbs (provision, list, erase).
//!
//! A space is Brain's own first-class container (`SPACE_CREATE` / `SPACE_LIST`
//! / `SPACE_DELETE`, opcodes `0x0070`–`0x0072`). All three act on the CALLER's
//! effective space: Brain resolves `act_as` into `caller_namespace` /
//! `caller_space` before its handler runs and never trusts a client-supplied
//! scope. So none of these carry a target — the credential is the target, and
//! there is nothing for a path parameter to name.
//!
//! `SPACE_CREATE` also creates the caller's namespace when it does not exist
//! yet. A space that was never created answers its memory, statement, entity,
//! relation and graph reads with `space not found`.
//!
//! Timestamps cross the wire as `*_unix_nanos`, exactly as Brain reports them:
//! a caller comparing an edge answer against a native-wire one should see the
//! same numbers rather than a reformatting of them.

// The DTOs below mirror the HTTP contract one-for-one: the JSON field names
// are the API, and `tools/http_manifest.py` emits every one into
// `contract/http-routes.json`, which the three SDK clients are checked
// against.
#![allow(missing_docs)]

use brain_db_sdk::wire::types::{
    Known, LifecycleFailureCause, LifecycleStage, SchemaRederivationState,
    SchemaRederivationStatus, SpaceCounts, SpaceCreateRequest, SpaceCreateResponse,
    SpaceDeleteRequest, SpaceDeleteResponse, SpaceListRequest, SpaceListResponse,
    SpaceStateResponse, SpaceStatusFailure, SpaceStatusResponse, StoreClassBytes, UnknownReason,
};
use serde::{Deserialize, Serialize};

use super::hex_encode;

/// Default page size for `GET /v1/spaces` when the client omits `limit`.
const DEFAULT_LIST_LIMIT: u32 = 50;
#[derive(Debug, Default, Deserialize)]
pub struct CreateSpaceBody {
    /// Opaque caller metadata (quota hints, labels), sent as a UTF-8 string
    /// here and carried as bytes on the wire.
    ///
    /// WRITE-ONLY. Brain accepts and stores it, but no op returns it —
    /// neither `SPACE_CREATE`'s response nor `SPACE_LIST`'s view carries the
    /// blob — so a caller that needs to read its own metadata back has to
    /// keep it elsewhere. Said plainly because the obvious assumption is that
    /// something you can write is something you can read.
    #[serde(default)]
    pub metadata: Option<String>,
}

impl CreateSpaceBody {
    /// Build the wire request. `act_as` is filled in by the caller's pool.
    #[must_use]
    pub fn to_request(&self) -> SpaceCreateRequest {
        SpaceCreateRequest {
            metadata: self.metadata.as_ref().map(|m| m.as_bytes().to_vec()),

            act_as: None,
        }
    }
}

#[derive(Debug, Default, Deserialize)]
pub struct ListSpacesQuery {
    /// Requested page size, forwarded to Brain.
    #[serde(default)]
    pub limit: Option<u32>,
}

impl ListSpacesQuery {
    #[must_use]
    pub fn to_request(&self) -> SpaceListRequest {
        SpaceListRequest {
            limit: self.limit.unwrap_or(DEFAULT_LIST_LIMIT),
            act_as: None,
        }
    }
}

/// The wire request for an erasure. Carries no target for the reason in the
/// module docs.
#[must_use]
pub fn delete_space_request() -> SpaceDeleteRequest {
    SpaceDeleteRequest { act_as: None }
}

#[derive(Debug, Serialize)]
pub struct SpaceProvisionDto {
    /// The id the deployment names the space by, as `WhoamiDto::space_id`:
    /// the space string Brain derives its storage id from, never that
    /// storage id.
    pub space_id: String,
    /// Whether THIS call created it. The op is idempotent, so a create for an
    /// existing space succeeds with `false` rather than failing — and a caller
    /// cannot tell the two apart from the rest of the body. A create that makes
    /// the space also makes its namespace when that is new.
    pub created: bool,
    pub created_at_unix_nanos: u64,
    pub last_active_unix_nanos: u64,
    pub memory_count: u64,
    pub session_count: u32,
}

impl From<SpaceCreateResponse> for SpaceProvisionDto {
    fn from(r: SpaceCreateResponse) -> Self {
        Self {
            space_id: r.space,
            created: r.created,
            created_at_unix_nanos: r.created_at_unix_nanos,
            last_active_unix_nanos: r.last_active_unix_nanos,
            memory_count: r.memory_count,
            session_count: r.session_count,
        }
    }
}

#[derive(Debug, Serialize)]
pub struct SpaceSummaryDto {
    /// The id the deployment names the space by, as `WhoamiDto::space_id`:
    /// the space string Brain derives its storage id from, never that
    /// storage id.
    pub space_id: String,
    pub created_at_unix_nanos: u64,
    pub last_active_unix_nanos: u64,
    pub memory_count: u64,
    pub session_count: u32,
}

#[derive(Debug, Serialize)]
pub struct ListSpacesResponseDto {
    pub spaces: Vec<SpaceSummaryDto>,
    /// `false` when the listing covered only the caller's shard.
    ///
    /// Surfaced rather than smoothed over: Brain lists one shard, and a partial
    /// listing presented as complete is how a caller concludes a space is gone
    /// and acts on it.
    pub cross_shard_complete: bool,
}

impl From<SpaceListResponse> for ListSpacesResponseDto {
    fn from(r: SpaceListResponse) -> Self {
        Self {
            spaces: r
                .spaces
                .into_iter()
                .map(|s| SpaceSummaryDto {
                    space_id: s.space,
                    created_at_unix_nanos: s.created_at_unix_nanos,
                    last_active_unix_nanos: s.last_active_unix_nanos,
                    memory_count: s.memory_count,
                    session_count: s.session_count,
                })
                .collect(),
            cross_shard_complete: r.cross_shard_complete,
        }
    }
}

#[derive(Debug, Serialize)]
pub struct SpaceErasedDto {
    /// The id the deployment names the space by, as `WhoamiDto::space_id`:
    /// the space string Brain derives its storage id from, never that
    /// storage id.
    pub space_id: String,
    /// `false` when the space had no registry row — already erased, or never
    /// written to.
    pub existed: bool,
    pub memories_forgotten: u64,
}

impl From<SpaceDeleteResponse> for SpaceErasedDto {
    fn from(r: SpaceDeleteResponse) -> Self {
        Self {
            space_id: r.space,
            existed: r.existed,
            memories_forgotten: r.memories_forgotten,
        }
    }
}

#[cfg(test)]
mod space_tests {
    use super::*;

    fn view(id: &str, memories: u64) -> brain_db_sdk::wire::types::SpaceView {
        brain_db_sdk::wire::types::SpaceView {
            space: id.into(),
            created_at_unix_nanos: 1,
            last_active_unix_nanos: 2,
            memory_count: memories,
            session_count: 3,
        }
    }

    #[test]
    fn create_carries_metadata_as_bytes_and_leaves_act_as_to_the_pool() {
        let req = CreateSpaceBody {
            metadata: Some("tier=free".into()),
        }
        .to_request();
        assert_eq!(req.metadata.as_deref(), Some(b"tier=free".as_slice()));
        // The pool fills `act_as`; a DTO that set it would pin the wrong
        // tenant on the shared-service path.
        assert!(req.act_as.is_none());

        let bare = CreateSpaceBody::default().to_request();
        assert!(bare.metadata.is_none(), "absent, not an empty blob");
    }

    #[test]
    fn list_limit_defaults_and_forwards_explicit_values() {
        assert_eq!(
            ListSpacesQuery { limit: None }.to_request().limit,
            DEFAULT_LIST_LIMIT
        );
        assert_eq!(ListSpacesQuery { limit: Some(0) }.to_request().limit, 0);
        assert_eq!(ListSpacesQuery { limit: Some(7) }.to_request().limit, 7);
        assert_eq!(
            ListSpacesQuery {
                limit: Some(100_000)
            }
            .to_request()
            .limit,
            100_000,
            "the requested limit is forwarded unchanged"
        );
    }

    #[test]
    fn provision_reports_which_path_it_took() {
        let made = SpaceProvisionDto::from(SpaceCreateResponse {
            space: "s".into(),
            created: true,
            created_at_unix_nanos: 1,
            last_active_unix_nanos: 2,
            memory_count: 0,
            session_count: 0,
        });
        assert!(made.created);

        let existed = SpaceProvisionDto::from(SpaceCreateResponse {
            space: "s".into(),
            created: false,
            created_at_unix_nanos: 1,
            last_active_unix_nanos: 2,
            memory_count: 4,
            session_count: 1,
        });
        assert!(
            !existed.created,
            "the create is idempotent; the flag is the only thing that \
             distinguishes made-it from already-there"
        );
    }

    #[test]
    fn a_partial_listing_says_so() {
        let page = ListSpacesResponseDto::from(SpaceListResponse {
            spaces: vec![view("a", 1), view("b", 2)],
            cross_shard_complete: false,
        });
        assert_eq!(page.spaces.len(), 2);
        assert_eq!(page.spaces[1].memory_count, 2);
        assert!(
            !page.cross_shard_complete,
            "passed through, not smoothed over: a partial listing presented \
             as complete is how a caller concludes a space is gone"
        );
    }

    #[test]
    fn an_erasure_of_nothing_is_reported_as_such() {
        let gone = SpaceErasedDto::from(SpaceDeleteResponse {
            space: "s".into(),
            existed: false,
            memories_forgotten: 0,
        });
        assert!(!gone.existed);
        assert_eq!(gone.memories_forgotten, 0);
    }

    #[test]
    fn the_json_field_names_are_the_contract() {
        let json = serde_json::to_value(SpaceProvisionDto::from(SpaceCreateResponse {
            space: "sp".into(),
            created: true,
            created_at_unix_nanos: 11,
            last_active_unix_nanos: 22,
            memory_count: 5,
            session_count: 2,
        }))
        .unwrap();
        for key in [
            // The space is named `space_id`, as on whoami, sessions and
            // memories; `space` is whoami's human-readable name.
            "space_id",
            "created",
            "created_at_unix_nanos",
            "last_active_unix_nanos",
            "memory_count",
            "session_count",
        ] {
            assert!(json.get(key).is_some(), "missing `{key}` from the wire");
        }
        assert!(json.get("space").is_none(), "{json}");
        assert_eq!(json["space_id"], "sp");
    }
}

/// Current scoped statistics returned by Brain.
#[derive(Debug, Serialize)]
pub struct SpaceStateDto {
    pub counts: KnownCountsDto,
    pub stored_bytes: KnownBytesDto,
    pub stats_epoch: u64,
}

/// The space's row counts, or why Brain cannot state them right now.
#[derive(Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum KnownCountsDto {
    Exact { value: SpaceCountsDto },
    Unknown { reason: UnknownReasonDto },
}

/// The space's logical bytes per store class, or why Brain cannot state them
/// right now.
#[derive(Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum KnownBytesDto {
    Exact { value: StoreClassBytesDto },
    Unknown { reason: UnknownReasonDto },
}

#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct SpaceCountsDto {
    pub memories: u64,
    pub entities: u64,
    pub relations: u64,
    pub sessions: u64,
}

#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct StoreClassBytesDto {
    pub records: u64,
    pub vectors: u64,
    pub lexical: u64,
    pub graph: u64,
}

/// Why a statistic is not known.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum UnknownReasonDto {
    Rebuilding,
    Unavailable,
}

impl From<UnknownReason> for UnknownReasonDto {
    fn from(reason: UnknownReason) -> Self {
        match reason {
            UnknownReason::Rebuilding => Self::Rebuilding,
            UnknownReason::Unavailable => Self::Unavailable,
        }
    }
}

impl From<Known<SpaceCounts>> for KnownCountsDto {
    fn from(known: Known<SpaceCounts>) -> Self {
        match known {
            Known::Exact { value } => Self::Exact {
                value: SpaceCountsDto {
                    memories: value.memories,
                    entities: value.entities,
                    relations: value.relations,
                    sessions: value.sessions,
                },
            },
            Known::Unknown { reason } => Self::Unknown {
                reason: reason.into(),
            },
        }
    }
}

impl From<Known<StoreClassBytes>> for KnownBytesDto {
    fn from(known: Known<StoreClassBytes>) -> Self {
        match known {
            Known::Exact { value } => Self::Exact {
                value: StoreClassBytesDto {
                    records: value.records,
                    vectors: value.vectors,
                    lexical: value.lexical,
                    graph: value.graph,
                },
            },
            Known::Unknown { reason } => Self::Unknown {
                reason: reason.into(),
            },
        }
    }
}

impl From<SpaceStateResponse> for SpaceStateDto {
    fn from(value: SpaceStateResponse) -> Self {
        Self {
            counts: value.counts.into(),
            stored_bytes: value.stored_bytes.into(),
            stats_epoch: value.stats_epoch,
        }
    }
}

/// Write settlement and active schema rebuild progress for one exact space.
#[derive(Debug, Serialize)]
pub struct SpaceStatusDto {
    pub accepted_write_lsn: String,
    pub settled_through_lsn: String,
    pub settled: bool,
    pub extraction_pending: String,
    pub entity_resolution_pending: String,
    pub statement_indexing_pending: String,
    pub lexical_publication_pending: String,
    pub statement_vectors_queued: String,
    pub statement_vectors_in_flight: String,
    pub auto_edges_pending: String,
    pub temporal_edges_pending: String,
    pub failed_writes: String,
    pub first_failure: Option<SpaceStatusFailureDto>,
    pub latest_failure: Option<SpaceStatusFailureDto>,
    pub schema_rederivation: SchemaRederivationStatusDto,
}

impl From<SpaceStatusResponse> for SpaceStatusDto {
    fn from(value: SpaceStatusResponse) -> Self {
        Self {
            accepted_write_lsn: value.accepted_write_lsn.to_string(),
            settled_through_lsn: value.settled_through_lsn.to_string(),
            settled: value.settled,
            extraction_pending: value.extraction_pending.to_string(),
            entity_resolution_pending: value.entity_resolution_pending.to_string(),
            statement_indexing_pending: value.statement_indexing_pending.to_string(),
            lexical_publication_pending: value.lexical_publication_pending.to_string(),
            statement_vectors_queued: value.statement_vectors_queued.to_string(),
            statement_vectors_in_flight: value.statement_vectors_in_flight.to_string(),
            auto_edges_pending: value.auto_edges_pending.to_string(),
            temporal_edges_pending: value.temporal_edges_pending.to_string(),
            failed_writes: value.failed_writes.to_string(),
            first_failure: value.first_failure.map(Into::into),
            latest_failure: value.latest_failure.map(Into::into),
            schema_rederivation: value.schema_rederivation.into(),
        }
    }
}

/// Background rebuild progress for the active schema generation.
#[derive(Debug, Serialize)]
pub struct SchemaRederivationStatusDto {
    pub schema_generation_id: String,
    pub state: SchemaRederivationState,
    pub scan_complete: bool,
    pub examined: String,
    pub replaced: String,
    pub skipped: String,
    pub pending: String,
    pub failed: String,
}

impl From<SchemaRederivationStatus> for SchemaRederivationStatusDto {
    fn from(value: SchemaRederivationStatus) -> Self {
        Self {
            schema_generation_id: hex_encode(&value.schema_generation_id),
            state: value.state,
            scan_complete: value.scan_complete,
            examined: value.examined.to_string(),
            replaced: value.replaced.to_string(),
            skipped: value.skipped.to_string(),
            pending: value.pending.to_string(),
            failed: value.failed.to_string(),
        }
    }
}

/// A write that reached a terminal failure during derivation.
#[derive(Debug, Serialize)]
pub struct SpaceStatusFailureDto {
    pub write_lsn: String,
    pub member: u32,
    pub stage: LifecycleStage,
    pub cause: LifecycleFailureCause,
}

impl From<SpaceStatusFailure> for SpaceStatusFailureDto {
    fn from(value: SpaceStatusFailure) -> Self {
        Self {
            write_lsn: value.write_lsn.to_string(),
            member: value.member,
            stage: value.stage,
            cause: value.cause,
        }
    }
}

#[cfg(test)]
mod state_tests {
    use super::*;

    #[test]
    fn state_renders_known_and_unknown_statistics_by_name() {
        let json = serde_json::to_value(SpaceStateDto::from(SpaceStateResponse {
            counts: Known::Exact {
                value: SpaceCounts {
                    memories: 3,
                    entities: 2,
                    relations: 1,
                    sessions: 0,
                },
            },
            stored_bytes: Known::Unknown {
                reason: UnknownReason::Rebuilding,
            },
            stats_epoch: 7,
        }))
        .unwrap();
        assert_eq!(
            json,
            serde_json::json!({
                "counts": {"state": "exact", "value": {"memories": 3, "entities": 2, "relations": 1, "sessions": 0}},
                "stored_bytes": {"state": "unknown", "reason": "rebuilding"},
                "stats_epoch": 7
            })
        );
    }
}
