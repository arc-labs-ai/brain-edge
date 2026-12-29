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
    Count, ExtractionMode, Known, LifecycleFailureCause, LifecycleStage, MemoryKindCounts,
    SPACE_LIST_MAX_LIMIT, SPACE_LIST_MAX_SPACES, SchemaRederivationState, SchemaRederivationStatus,
    SpaceCounts, SpaceCreateRequest, SpaceCreateResponse, SpaceDeleteRequest, SpaceDeleteResponse,
    SpaceListRequest, SpaceListResponse, SpaceStateResponse, SpaceStatusFailure,
    SpaceStatusResponse, StoreClassBytes, UnknownReason,
};
use serde::{Deserialize, Serialize};

use crate::error::ApiError;
use crate::wire_text::Hex;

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
            extraction: ExtractionMode::Enabled,
        }
    }
}

/// `GET /v1/spaces` query parameters: one cursor page of the caller's
/// namespace's spaces, or of the named ones among them.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ListSpacesQuery {
    /// Page size in `1..=1000`; omitted → 50.
    limit: Option<String>,
    /// The hex `meta.next_cursor` of the previous page; omitted → first page.
    cursor: Option<String>,
    /// Comma-separated `space_id`s, 1 to 200 distinct and non-blank: the
    /// page holds only those of them in the caller's namespace. Omitted →
    /// every space.
    ids: Option<String>,
}

impl ListSpacesQuery {
    /// The native request, unscoped.
    ///
    /// # Errors
    /// `400 request.invalid` naming `limit` outside `1..=1000` or not an
    /// unsigned integer, naming `cursor` when it is not the hex token a
    /// previous page returned, and naming `ids` when it is empty, holds a
    /// blank or repeated id, or more than 200 ids.
    pub fn into_request(self) -> Result<SpaceListRequest, ApiError> {
        let (limit, cursor) = super::page_query(
            self.limit.as_deref(),
            self.cursor.as_deref(),
            DEFAULT_LIST_LIMIT,
            SPACE_LIST_MAX_LIMIT,
        )?;
        let spaces = match self.ids.as_deref() {
            Some(raw) => space_ids(raw)?,
            None => Vec::new(),
        };
        Ok(SpaceListRequest {
            limit,
            cursor,
            spaces,
            act_as: None,
        })
    }
}

/// The `ids` filter as the wire's `spaces`, in the order given: 1 to
/// [`SPACE_LIST_MAX_SPACES`] distinct, non-blank space ids.
fn space_ids(raw: &str) -> Result<Vec<String>, ApiError> {
    let mut spaces: Vec<String> = Vec::new();
    for id in raw.split(',') {
        if spaces.len() == SPACE_LIST_MAX_SPACES {
            return Err(ApiError::invalid_field(
                "ids",
                &format!("must name at most {SPACE_LIST_MAX_SPACES} spaces"),
            ));
        }
        if id.trim().is_empty() {
            return Err(ApiError::invalid_field(
                "ids",
                "must contain comma-separated non-blank space ids",
            ));
        }
        if spaces.iter().any(|named| named == id) {
            return Err(ApiError::invalid_field(
                "ids",
                "must not name a space twice",
            ));
        }
        spaces.push(id.to_owned());
    }
    Ok(spaces)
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
pub struct ListSpacesMetaDto {
    /// Hex continuation token; absent on the last page. A page may hold
    /// fewer than `limit` spaces, even none, and still carry one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
    /// `false` when the listing covered only the caller's shard.
    ///
    /// Surfaced rather than smoothed over: Brain lists one shard, and a partial
    /// listing presented as complete is how a caller concludes a space is gone
    /// and acts on it.
    pub cross_shard_complete: bool,
}

/// One cursor page of spaces, ascending by Brain's space id.
#[derive(Debug, Serialize)]
pub struct ListSpacesResponseDto {
    pub data: Vec<SpaceSummaryDto>,
    pub meta: ListSpacesMetaDto,
}

impl From<SpaceListResponse> for ListSpacesResponseDto {
    fn from(r: SpaceListResponse) -> Self {
        Self {
            meta: ListSpacesMetaDto {
                next_cursor: super::next_cursor(&r.next_cursor),
                cross_shard_complete: r.cross_shard_complete,
            },
            data: r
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

    fn list(raw: &str) -> Result<SpaceListRequest, String> {
        let pairs: serde_json::Map<String, serde_json::Value> = raw
            .split('&')
            .filter(|pair| !pair.is_empty())
            .map(|pair| {
                let (name, value) = pair.split_once('=').unwrap_or((pair, ""));
                (name.to_owned(), serde_json::Value::from(value))
            })
            .collect();
        let query: ListSpacesQuery =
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
        assert_eq!(list("limit=7").expect("in range").limit, 7);
        assert_eq!(
            list("limit=1000").expect("upper bound").limit,
            SPACE_LIST_MAX_LIMIT
        );
        for raw in ["limit=0", "limit=1001", "limit=100000"] {
            assert_eq!(list(raw).expect_err(raw), "limit: must be in 1..=1000");
        }
        for raw in ["limit=x", "limit="] {
            assert_eq!(
                list(raw).expect_err(raw),
                "limit: must be an unsigned integer"
            );
        }
    }

    #[test]
    fn list_cursor_is_the_hex_token_a_page_returned() {
        assert_eq!(
            list("cursor=0A0b").expect("hex cursor").cursor,
            vec![0x0a, 0x0b]
        );
        for raw in ["cursor=", "cursor=zz", "cursor=0a0"] {
            assert_eq!(
                list(raw).expect_err(raw),
                "cursor: must be a hex continuation token"
            );
        }
        let unknown = list("namespace=other").expect_err("unknown parameter");
        assert!(unknown.contains("unknown field"), "{unknown}");
    }

    #[test]
    fn list_ids_name_the_spaces_in_the_order_given() {
        let request = list("ids=b,a&limit=2&cursor=0a").expect("ids page");
        assert_eq!(request.spaces, ["b", "a"]);
        assert_eq!((request.limit, request.cursor), (2, vec![0x0a]));
        assert_eq!(list("").expect("no ids").spaces, Vec::<String>::new());
        let most: Vec<String> = (0..SPACE_LIST_MAX_SPACES)
            .map(|i| format!("s{i}"))
            .collect();
        assert_eq!(
            list(&format!("ids={}", most.join(",")))
                .expect("200 ids")
                .spaces,
            most
        );
    }

    #[test]
    fn list_ids_are_one_to_two_hundred_distinct_non_blank_ids() {
        let too_many: Vec<String> = (0..=SPACE_LIST_MAX_SPACES)
            .map(|i| format!("s{i}"))
            .collect();
        assert_eq!(
            list(&format!("ids={}", too_many.join(","))).expect_err("201 ids"),
            "ids: must name at most 200 spaces"
        );
        for raw in ["ids=", "ids=a,,b", "ids=a,", "ids=,a", "ids= ", "ids=a, "] {
            assert_eq!(
                list(raw).expect_err(raw),
                "ids: must contain comma-separated non-blank space ids"
            );
        }
        assert_eq!(
            list("ids=a,b,a").expect_err("repeat"),
            "ids: must not name a space twice"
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
            next_cursor: Vec::new(),
            cross_shard_complete: false,
        });
        assert_eq!(page.data.len(), 2);
        assert_eq!(page.data[1].memory_count, 2);
        assert!(
            !page.meta.cross_shard_complete,
            "passed through, not smoothed over: a partial listing presented \
             as complete is how a caller concludes a space is gone"
        );
    }

    #[test]
    fn a_page_omits_the_cursor_on_the_last_page() {
        let page = |next_cursor| {
            serde_json::to_value(ListSpacesResponseDto::from(SpaceListResponse {
                spaces: vec![view("a", 1)],
                next_cursor,
                cross_shard_complete: true,
            }))
            .unwrap()
        };
        let row = serde_json::json!({
            "space_id": "a",
            "created_at_unix_nanos": 1,
            "last_active_unix_nanos": 2,
            "memory_count": 1,
            "session_count": 3
        });
        assert_eq!(
            page(Vec::new()),
            serde_json::json!({"data": [row], "meta": {"cross_shard_complete": true}})
        );
        assert_eq!(
            page(vec![0u8; 16]),
            serde_json::json!({"data": [row], "meta": {
                "next_cursor": "00000000000000000000000000000000",
                "cross_shard_complete": true
            }})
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

/// Extraction mode and current scoped statistics returned by Brain.
#[derive(Debug, Serialize)]
pub struct SpaceStateDto {
    pub extraction: &'static str,
    pub counts: KnownCountsDto,
    pub by_kind: KnownMemoryKindCountsDto,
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
    pub memories: CountDto,
    pub entities: CountDto,
    pub relations: CountDto,
    pub sessions: CountDto,
    pub statements: CountDto,
    /// Soft-forgotten memories still within their restore window.
    pub forgotten: CountDto,
}

#[derive(Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum KnownMemoryKindCountsDto {
    Exact { value: MemoryKindCountsDto },
    Unknown { reason: UnknownReasonDto },
}

#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct MemoryKindCountsDto {
    pub episodic: CountDto,
    pub semantic: CountDto,
    pub consolidated: CountDto,
}

#[derive(Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "exactness", rename_all = "snake_case")]
pub enum CountDto {
    Exact { value: u64 },
    Unindexed,
}

impl From<Count> for CountDto {
    fn from(count: Count) -> Self {
        match count {
            Count::Exact { value } => Self::Exact { value },
            Count::Unindexed => Self::Unindexed,
        }
    }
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
                    memories: value.memories.into(),
                    entities: value.entities.into(),
                    relations: value.relations.into(),
                    sessions: value.sessions.into(),
                    statements: value.statements.into(),
                    forgotten: value.forgotten.into(),
                },
            },
            Known::Unknown { reason } => Self::Unknown {
                reason: reason.into(),
            },
        }
    }
}

impl From<Known<MemoryKindCounts>> for KnownMemoryKindCountsDto {
    fn from(known: Known<MemoryKindCounts>) -> Self {
        match known {
            Known::Exact { value } => Self::Exact {
                value: MemoryKindCountsDto {
                    episodic: value.episodic.into(),
                    semantic: value.semantic.into(),
                    consolidated: value.consolidated.into(),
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
            extraction: match value.extraction {
                ExtractionMode::Enabled => "enabled",
                ExtractionMode::Disabled => "disabled",
            },
            counts: value.counts.into(),
            by_kind: value.by_kind.into(),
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
    /// Every write is settled and no derivation stage has work queued or in
    /// flight, consolidation and schema re-derivation included. Only work
    /// started by a later write or schema change makes it false again.
    pub quiescent: bool,
    /// Writes whose memory still waits for its embedding.
    pub embedding_pending: u64,
    pub extraction_pending: u64,
    pub entity_resolution_pending: u64,
    pub statement_indexing_pending: u64,
    pub lexical_publication_pending: u64,
    pub statement_vectors_queued: u64,
    pub statement_vectors_in_flight: u64,
    /// Memories queued for their similarity and temporal links.
    pub links_pending: u64,
    pub auto_edges_pending: u64,
    pub temporal_edges_pending: u64,
    /// Memories queued for consolidation, including those a running pass
    /// holds until it commits.
    pub consolidation_pending: u64,
    pub failed_writes: u64,
    /// Open entities waiting under the identity keys their referring roles
    /// carried. Each resolves whenever identity arrives for one of its keys;
    /// neither `settled` nor `quiescent` waits for them.
    pub open_references: u64,
    /// Open references with a review proposal pending against the confirmed
    /// entities holding their key. Neither `settled` nor `quiescent` waits
    /// for them.
    pub ambiguous_references: u64,
    /// Referring roles the space's current publications keep as their words
    /// because they carry no key any identity could resolve. They never
    /// become entities and close only when the memory publishes again
    /// without them or is forgotten; neither `settled` nor `quiescent` waits
    /// for them.
    pub unkeyed_references: u64,
    /// Facts refused when they were composed, such as a malformed extraction.
    /// They are not failed writes.
    pub refused_facts: u64,
    pub first_failure: Option<SpaceStatusFailureDto>,
    pub latest_failure: Option<SpaceStatusFailureDto>,
    pub schema_rederivation: SchemaRederivationStatusDto,
    /// Memories queued for embedding and extraction, as the space last
    /// measured them.
    pub processing_lag: u64,
    /// The lag the space may reach before new writes wait for it to drain.
    pub processing_lag_budget: u64,
}

impl From<SpaceStatusResponse> for SpaceStatusDto {
    fn from(value: SpaceStatusResponse) -> Self {
        Self {
            accepted_write_lsn: value.accepted_write_lsn.to_string(),
            settled_through_lsn: value.settled_through_lsn.to_string(),
            settled: value.settled,
            quiescent: value.quiescent,
            embedding_pending: value.embedding_pending,
            extraction_pending: value.extraction_pending,
            entity_resolution_pending: value.entity_resolution_pending,
            statement_indexing_pending: value.statement_indexing_pending,
            lexical_publication_pending: value.lexical_publication_pending,
            statement_vectors_queued: value.statement_vectors_queued,
            statement_vectors_in_flight: value.statement_vectors_in_flight,
            links_pending: value.links_pending,
            auto_edges_pending: value.auto_edges_pending,
            temporal_edges_pending: value.temporal_edges_pending,
            consolidation_pending: value.consolidation_pending,
            failed_writes: value.failed_writes,
            open_references: value.open_references,
            ambiguous_references: value.ambiguous_references,
            unkeyed_references: value.unkeyed_references,
            refused_facts: value.refused_facts,
            first_failure: value.first_failure.map(Into::into),
            latest_failure: value.latest_failure.map(Into::into),
            schema_rederivation: value.schema_rederivation.into(),
            processing_lag: value.processing_lag,
            processing_lag_budget: value.processing_lag_budget,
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
            schema_generation_id: Hex::encode(&value.schema_generation_id),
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
    pub stage: &'static str,
    pub cause: &'static str,
    pub at_unix_nanos: Option<u64>,
    pub memory_id: Option<String>,
}

impl From<SpaceStatusFailure> for SpaceStatusFailureDto {
    fn from(value: SpaceStatusFailure) -> Self {
        Self {
            write_lsn: value.write_lsn.to_string(),
            member: value.member,
            stage: match value.stage {
                LifecycleStage::Extraction => "extraction",
                LifecycleStage::EntityResolution => "entity_resolution",
                LifecycleStage::StatementIndexing => "statement_indexing",
                LifecycleStage::LexicalPublication => "lexical_publication",
                LifecycleStage::StatementVectors => "statement_vectors",
                LifecycleStage::AutoEdges => "auto_edges",
                LifecycleStage::TemporalEdges => "temporal_edges",
                LifecycleStage::Embedding => "embedding",
            },
            cause: match value.cause {
                LifecycleFailureCause::PermanentProviderFailure => "permanent_provider_failure",
                LifecycleFailureCause::RetryExhausted => "retry_exhausted",
                LifecycleFailureCause::PublicationFailed => "publication_failed",
                LifecycleFailureCause::InvalidData => "invalid_data",
            },
            at_unix_nanos: value.at_unix_nanos,
            memory_id: value.memory_id.map(|id| id.to_string()),
        }
    }
}

#[cfg(test)]
mod state_tests {
    use super::*;

    #[test]
    fn a_failed_embedding_is_reported_by_its_stage_name() {
        let json = serde_json::to_value(SpaceStatusFailureDto::from(SpaceStatusFailure {
            write_lsn: u64::MAX,
            member: 0,
            stage: LifecycleStage::Embedding,
            cause: LifecycleFailureCause::RetryExhausted,
            at_unix_nanos: None,
            memory_id: None,
        }))
        .unwrap();
        assert_eq!(json["stage"], "embedding");
        assert_eq!(json["cause"], "retry_exhausted");
        assert_eq!(json["write_lsn"], u64::MAX.to_string());
    }

    #[test]
    fn state_renders_known_and_unknown_statistics_by_name() {
        let json = serde_json::to_value(SpaceStateDto::from(SpaceStateResponse {
            extraction: ExtractionMode::Disabled,
            counts: Known::Exact {
                value: SpaceCounts {
                    memories: Count::Exact { value: 12 },
                    entities: Count::Exact { value: 2 },
                    relations: Count::Unindexed,
                    sessions: Count::Exact { value: 0 },
                    statements: Count::Exact { value: 5 },
                    forgotten: Count::Exact { value: 1 },
                },
            },
            by_kind: Known::Exact {
                value: MemoryKindCounts {
                    episodic: Count::Exact { value: 4 },
                    semantic: Count::Exact { value: 8 },
                    consolidated: Count::Unindexed,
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
                "extraction": "disabled",
                "counts": {"state": "exact", "value": {
                    "memories": {"exactness": "exact", "value": 12},
                    "entities": {"exactness": "exact", "value": 2},
                    "relations": {"exactness": "unindexed"},
                    "sessions": {"exactness": "exact", "value": 0},
                    "statements": {"exactness": "exact", "value": 5},
                    "forgotten": {"exactness": "exact", "value": 1}
                }},
                "by_kind": {"state": "exact", "value": {
                    "episodic": {"exactness": "exact", "value": 4},
                    "semantic": {"exactness": "exact", "value": 8},
                    "consolidated": {"exactness": "unindexed"}
                }},
                "stored_bytes": {"state": "unknown", "reason": "rebuilding"},
                "stats_epoch": 7
            })
        );

        let json = serde_json::to_value(SpaceStateDto::from(SpaceStateResponse {
            extraction: ExtractionMode::Enabled,
            counts: Known::Unknown {
                reason: UnknownReason::Rebuilding,
            },
            by_kind: Known::Unknown {
                reason: UnknownReason::Rebuilding,
            },
            stored_bytes: Known::Unknown {
                reason: UnknownReason::Rebuilding,
            },
            stats_epoch: 0,
        }))
        .unwrap();
        assert_eq!(json["extraction"], "enabled");
    }
}
