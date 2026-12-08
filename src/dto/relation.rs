//! Relation-graph request/response DTOs — the public JSON contract for the
//! `/v1/relations/{id}` verb and `/v1/entities/{id}/relations` (list by
//! direction).
//!
//! Deliberately identical to the Arc cloud gateway's contract. Ids are
//! canonical UUID strings.

use brain_db_sdk::wire::types::{
    EvidenceRefWire, RelationCreateRequest, RelationCreateResponse, RelationGetRequest,
    RelationListFromRequest, RelationListFromResponseFrame, RelationListToRequest,
    RelationListToResponseFrame, RelationSupersedeRequest, RelationSupersedeResponse,
    RelationTombstoneRequest, RelationTombstoneResponse, RelationView, WireUuid,
};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

use super::{hex_decode, hex_encode, parse_memory_id, parse_uuid, uuid_string};

/// Default page size for the list endpoint when the client omits `limit`.
const DEFAULT_LIST_LIMIT: u32 = 100;
/// Hard ceiling on the page size (mirrors Brain's `1..=1000`).
const MAX_LIST_LIMIT: u32 = 1000;
/// `RelationView.flags` bit 0 = `is_symmetric`.
const RELATION_FLAG_SYMMETRIC: u32 = 1;

/// Whether a relation read follows supersession by default (the dashboard wants
/// the current head unless told otherwise).
const fn default_follow_supersession() -> bool {
    true
}

/// A read-side relation view in the public JSON contract. Ids are UUID strings.
#[derive(Debug, Serialize)]
pub struct RelationDetailDto {
    /// The relation id (UUID).
    pub relation_id: String,
    /// The relation type (`namespace:name`).
    pub relation_type: String,
    /// The `from` endpoint entity (UUID).
    pub from_entity: String,
    /// The `to` endpoint entity (UUID).
    pub to_entity: String,
    /// Confidence in `[0,1]`.
    pub confidence: f32,
    /// Bi-temporal validity start (unix nanos).
    pub valid_from_unix_nanos: u64,
    /// Bi-temporal validity end (`0` = still valid).
    pub valid_to_unix_nanos: u64,
    /// Whether the relation type is symmetric.
    pub is_symmetric: bool,
    /// The opaque property blob, lowercase hex, or `null` when empty.
    ///
    /// Exposed because `POST /v1/relations` takes one and a supersede
    /// replaces it: without a way to read the current value, revising a
    /// relation's validity would silently drop its properties.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub properties: Option<String>,
    /// Version within the supersession chain, 1-based.
    pub version: u32,
    /// The relation that replaced this one (UUID), or `null` if current.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub superseded_by: Option<String>,
    /// The relation this one replaced (UUID), or `null` if it is the first.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub supersedes: Option<String>,
    /// The first relation in the chain (UUID) — the stable identity of the
    /// edge across every revision of it.
    pub chain_root: String,
    /// Which extractor produced it (`0` = written directly).
    pub extractor_id: u32,
    /// When it was extracted (unix nanos).
    pub extracted_at_unix_nanos: u64,
    /// When it was tombstoned (unix nanos; `0` = not tombstoned).
    pub tombstoned_at_unix_nanos: u64,
    /// Whether the relation is tombstoned.
    pub tombstoned: bool,

    // --- resolved display names -------------------------------------------
    //
    // Both endpoints are entity ids. Same reason as on a statement: without
    // the names a client re-queries each endpoint just to label an edge it
    // already has. The hosted gateway resolved these and a self-hosted edge
    // did not, so the SDK field was populated against one and null against
    // the other.
    /// The `from` endpoint's display name, when it resolves; `null` otherwise.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub from_name: Option<String>,
    /// The `to` endpoint's display name, when it resolves; `null` otherwise.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub to_name: Option<String>,
}

impl RelationDetailDto {
    /// Both endpoint ids, for name resolution.
    pub fn entity_ids(view: &RelationView) -> [WireUuid; 2] {
        [view.from_entity, view.to_entity]
    }

    /// Fill the endpoint names from a resolved map.
    pub fn apply_names(&mut self, view: &RelationView, names: &HashMap<WireUuid, String>) {
        self.from_name = names.get(&view.from_entity).cloned();
        self.to_name = names.get(&view.to_entity).cloned();
    }
}

impl From<RelationView> for RelationDetailDto {
    fn from(v: RelationView) -> Self {
        Self {
            relation_id: uuid_string(&v.relation_id),
            relation_type: v.relation_type,
            from_entity: uuid_string(&v.from_entity),
            to_entity: uuid_string(&v.to_entity),
            confidence: v.confidence,
            valid_from_unix_nanos: v.valid_from_unix_nanos,
            valid_to_unix_nanos: v.valid_to_unix_nanos,
            is_symmetric: v.flags & RELATION_FLAG_SYMMETRIC != 0,
            tombstoned: v.tombstoned,
            properties: (!v.properties_blob.is_empty()).then(|| hex_encode(&v.properties_blob)),
            version: v.version,
            superseded_by: optional_uuid(&v.superseded_by),
            supersedes: optional_uuid(&v.supersedes),
            chain_root: uuid_string(&v.chain_root),
            extractor_id: v.extractor_id,
            extracted_at_unix_nanos: v.extracted_at_unix_nanos,
            tombstoned_at_unix_nanos: v.tombstoned_at_unix_nanos,
            // Unresolved here; the handler fills these via `apply_names`.
            from_name: None,
            to_name: None,
        }
    }
}

/// An all-zero 16-byte id means "unset" on the wire, not the nil UUID.
fn optional_uuid(b: &[u8; 16]) -> Option<String> {
    (b != &[0u8; 16]).then(|| uuid_string(b))
}

/// `GET /v1/relations/{id}` query parameters.
#[derive(Debug, Deserialize)]
pub struct GetRelationQuery {
    /// Follow supersession to the current chain head (default `true`).
    #[serde(default = "default_follow_supersession")]
    pub follow_supersession: bool,
}

/// Build a wire `RELATION_GET` request from the path id and query.
pub fn get_request_from(id: &str, query: &GetRelationQuery) -> Result<RelationGetRequest, String> {
    Ok(RelationGetRequest {
        relation_id: parse_uuid(id)?,
        follow_supersession: query.follow_supersession,
        act_as: None,
    })
}

/// Which side of a relation the anchor entity sits on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RelationSide {
    /// Anchor is the `from` endpoint (outgoing).
    From,
    /// Anchor is the `to` endpoint (incoming).
    To,
}

/// `GET /v1/entities/{id}/relations` query parameters. The anchor entity comes
/// from the path id.
#[derive(Debug, Default, Deserialize)]
pub struct ListRelationsQuery {
    /// `from`/outgoing (default) or `to`/incoming.
    #[serde(default)]
    pub direction: String,
    /// Relation-type filter; omitted → any type.
    #[serde(default, rename = "type")]
    pub relation_type: String,
    /// Include superseded relations (default `false`).
    #[serde(default)]
    pub include_superseded: bool,
    /// Include tombstoned relations (default `false`).
    #[serde(default)]
    pub include_tombstoned: bool,
    /// Page size; omitted → 100, clamped to `1..=1000`.
    pub limit: Option<u32>,
    /// Opaque keyset cursor (hex) from a previous page's `next_cursor`. The
    /// cursor is bound to the direction and filters above, so they must be
    /// repeated unchanged on every page.
    #[serde(default)]
    pub cursor: Option<String>,
}

/// The resolved side + limit for a relation-list query.
fn parse_side(raw: &str) -> Result<RelationSide, String> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "" | "from" | "outgoing" | "out" => Ok(RelationSide::From),
        "to" | "incoming" | "in" => Ok(RelationSide::To),
        _ => Err("direction must be one of: from (outgoing), to (incoming)".into()),
    }
}

impl ListRelationsQuery {
    /// Resolve the requested side (outgoing vs incoming).
    pub fn side(&self) -> Result<RelationSide, String> {
        parse_side(&self.direction)
    }

    fn limit(&self) -> Result<u32, String> {
        super::bounded("limit", self.limit, DEFAULT_LIST_LIMIT, MAX_LIST_LIMIT)
    }

    /// The decoded cursor bytes; an absent or empty cursor starts at the top.
    fn cursor(&self) -> Result<Vec<u8>, String> {
        match self.cursor.as_deref() {
            Some(c) if !c.is_empty() => hex_decode(c),
            _ => Ok(Vec::new()),
        }
    }

    /// Build the outgoing (`RELATION_LIST_FROM`) wire request from the path id.
    ///
    /// # Errors
    /// The id is not a UUID, or the cursor is not hex.
    pub fn to_from_request(&self, id: &str) -> Result<RelationListFromRequest, String> {
        Ok(RelationListFromRequest {
            from_entity: parse_uuid(id)?,
            relation_type_filter: self.relation_type.clone(),
            time_range_start_unix_nanos: 0,
            time_range_end_unix_nanos: 0,
            include_superseded: self.include_superseded,
            include_tombstoned: self.include_tombstoned,
            limit: self.limit()?,
            cursor: self.cursor()?,
            act_as: None,
        })
    }

    /// Build the incoming (`RELATION_LIST_TO`) wire request from the path id.
    ///
    /// # Errors
    /// The id is not a UUID, or the cursor is not hex.
    pub fn to_to_request(&self, id: &str) -> Result<RelationListToRequest, String> {
        Ok(RelationListToRequest {
            to_entity: parse_uuid(id)?,
            relation_type_filter: self.relation_type.clone(),
            time_range_start_unix_nanos: 0,
            time_range_end_unix_nanos: 0,
            include_superseded: self.include_superseded,
            include_tombstoned: self.include_tombstoned,
            limit: self.limit()?,
            cursor: self.cursor()?,
            act_as: None,
        })
    }
}

/// The resume cursor a relation-list page carries: the LAST frame's,
/// hex-encoded, or `None` when the enumeration is exhausted. Earlier frames
/// carry intermediate positions, and resuming from one of those would replay
/// rows this page already returned.
fn tail_cursor(last: Option<&[u8]>) -> Option<String> {
    last.filter(|c| !c.is_empty()).map(hex_encode)
}

/// Split the streamed `RELATION_LIST_FROM` frames into the flattened views and
/// the page's resume cursor.
///
/// Split rather than folded straight into the DTO because the handler resolves
/// endpoint display names from the views before it can build one. Written once
/// per direction because the two verbs stream structurally identical frames
/// under distinct types.
pub fn split_from_frames(
    frames: Vec<RelationListFromResponseFrame>,
) -> (Vec<RelationView>, Option<String>) {
    let next_cursor = tail_cursor(frames.last().map(|f| f.next_cursor.as_slice()));
    (
        frames.into_iter().flat_map(|f| f.items).collect(),
        next_cursor,
    )
}

/// Split the streamed `RELATION_LIST_TO` frames. See [`split_from_frames`].
pub fn split_to_frames(
    frames: Vec<RelationListToResponseFrame>,
) -> (Vec<RelationView>, Option<String>) {
    let next_cursor = tail_cursor(frames.last().map(|f| f.next_cursor.as_slice()));
    (
        frames.into_iter().flat_map(|f| f.items).collect(),
        next_cursor,
    )
}

/// `GET /v1/entities/{id}/relations` response: a page of relations plus its
/// count.
#[derive(Debug, Serialize)]
pub struct ListRelationsResponseDto {
    /// The relations in this page.
    pub relations: Vec<RelationDetailDto>,
    /// Number of relations returned.
    pub count: usize,
    /// Cursor for the next page, omitted when the enumeration is exhausted.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
}

impl ListRelationsResponseDto {
    /// Assemble from the flattened relation-list views.
    pub fn from_views(views: Vec<RelationView>, next_cursor: Option<String>) -> Self {
        let relations: Vec<RelationDetailDto> =
            views.into_iter().map(RelationDetailDto::from).collect();
        let count = relations.len();
        Self {
            relations,
            count,
            next_cursor,
        }
    }

    /// Assemble and fill the resolved endpoint names.
    pub fn from_views_named(
        views: Vec<RelationView>,
        names: &HashMap<WireUuid, String>,
        next_cursor: Option<String>,
    ) -> Self {
        let relations: Vec<RelationDetailDto> = views
            .iter()
            .map(|v| {
                let mut dto = RelationDetailDto::from(v.clone());
                dto.apply_names(v, names);
                dto
            })
            .collect();
        let count = relations.len();
        Self {
            relations,
            count,
            next_cursor,
        }
    }
}

#[cfg(test)]
mod relation_tests {
    use super::*;
    use brain_db_sdk::wire::types::EvidenceRefWire;

    fn sample_view(flags: u32) -> RelationView {
        RelationView {
            relation_id: [0x01u8; 16],
            chain_root: [0u8; 16],
            relation_type: "brain:works_at".into(),
            from_entity: [0x02u8; 16],
            to_entity: [0x03u8; 16],
            properties_blob: Vec::new(),
            evidence: EvidenceRefWire::Inline(Vec::new()),
            extractor_id: 0,
            extracted_at_unix_nanos: 0,
            confidence: 0.9,
            valid_from_unix_nanos: 10,
            valid_to_unix_nanos: 0,
            version: 1,
            superseded_by: [0u8; 16],
            supersedes: [0u8; 16],
            tombstoned: false,
            tombstoned_at_unix_nanos: 0,
            flags,
        }
    }

    #[test]
    fn detail_reads_symmetric_from_flags_and_uuidifies() {
        let dto = RelationDetailDto::from(sample_view(RELATION_FLAG_SYMMETRIC));
        assert!(dto.is_symmetric);
        assert!(dto.relation_id.contains('-'));
        assert!(dto.from_entity.contains('-') && dto.to_entity.contains('-'));

        let dto = RelationDetailDto::from(sample_view(0));
        assert!(!dto.is_symmetric);
    }

    #[test]
    fn direction_parses_both_sides_and_rejects_junk() {
        assert_eq!(
            ListRelationsQuery::default().side().unwrap(),
            RelationSide::From
        );
        assert_eq!(
            ListRelationsQuery {
                direction: "to".into(),
                ..Default::default()
            }
            .side()
            .unwrap(),
            RelationSide::To
        );
        assert_eq!(
            ListRelationsQuery {
                direction: "incoming".into(),
                ..Default::default()
            }
            .side()
            .unwrap(),
            RelationSide::To
        );
        assert!(
            ListRelationsQuery {
                direction: "sideways".into(),
                ..Default::default()
            }
            .side()
            .is_err()
        );
    }

    #[test]
    fn from_and_to_requests_target_correct_endpoint() {
        let id = "00000000-0000-0000-0000-000000000005";
        let q = ListRelationsQuery {
            direction: "from".into(),
            relation_type: "brain:knows".into(),
            include_superseded: true,
            include_tombstoned: false,
            limit: Some(MAX_LIST_LIMIT),
            cursor: Some("2a00ff".into()),
        };
        let from = q.to_from_request(id).unwrap();
        assert_eq!(from.from_entity[15], 5);
        assert_eq!(from.relation_type_filter, "brain:knows");
        assert_eq!(from.limit, MAX_LIST_LIMIT);

        // An out-of-range limit is refused on both verbs rather than clamped.
        let over = ListRelationsQuery {
            limit: Some(MAX_LIST_LIMIT + 1),
            ..Default::default()
        };
        assert!(over.to_from_request(id).is_err());
        assert!(over.to_to_request(id).is_err());
        assert!(from.include_superseded);
        assert_eq!(from.cursor, vec![0x2a, 0x00, 0xff]);

        // Both verbs carry the cursor: the handler picks one on `direction`,
        // and a cursor threaded into only one of them makes the other a dead
        // end that still looks paginated.
        let to = q.to_to_request(id).unwrap();
        assert_eq!(to.to_entity[15], 5);
        assert_eq!(to.cursor, vec![0x2a, 0x00, 0xff]);
        assert!(q.to_from_request("bad").is_err());

        let junk = ListRelationsQuery {
            cursor: Some("zz".into()),
            ..Default::default()
        };
        assert!(junk.to_from_request(id).is_err());
        assert!(junk.to_to_request(id).is_err());
    }

    #[test]
    fn list_frames_split_into_views_and_the_tail_cursor() {
        let view = sample_view(0);
        let (views, next) = split_from_frames(vec![
            RelationListFromResponseFrame {
                items: vec![view.clone()],
                next_cursor: vec![0x01],
                cumulative_count: 1,
                is_final: false,
            },
            RelationListFromResponseFrame {
                items: vec![view.clone()],
                next_cursor: vec![0x02],
                cumulative_count: 2,
                is_final: true,
            },
        ]);
        assert_eq!(views.len(), 2);
        assert_eq!(next.as_deref(), Some("02"));

        let (_, exhausted) = split_to_frames(vec![RelationListToResponseFrame {
            items: vec![view],
            next_cursor: Vec::new(),
            cumulative_count: 1,
            is_final: true,
        }]);
        assert!(exhausted.is_none());
    }

    #[test]
    fn get_request_defaults_follow_supersession() {
        let q = GetRelationQuery {
            follow_supersession: true,
        };
        let req = get_request_from("00000000-0000-0000-0000-000000000001", &q).unwrap();
        assert!(req.follow_supersession);
        assert_eq!(req.relation_id[15], 1);
        assert!(get_request_from("bad", &q).is_err());
    }
}

// --- Authoring --------------------------------------------------------------
//
// Asserting an edge directly, revising it, and retiring it. Reads were already
// here; without these the typed graph could only ever be what the extractor
// inferred.

/// `POST /v1/relations` body — assert a typed edge between two entities.
#[derive(Debug, Deserialize)]
pub struct CreateRelationBody {
    /// The relation type, as declared in the schema.
    pub relation_type: String,
    /// The source entity (UUID).
    pub from_entity: String,
    /// The target entity (UUID).
    pub to_entity: String,
    /// Confidence in `[0,1]`. Defaults to certain.
    #[serde(default = "default_confidence")]
    pub confidence: f32,
    /// Bi-temporal validity start (unix nanos). `0` = now, server-side.
    #[serde(default)]
    pub valid_from_unix_nanos: u64,
    /// Bi-temporal validity end (unix nanos). `0` = still valid.
    #[serde(default)]
    pub valid_to_unix_nanos: u64,
    /// Which extractor to attribute it to. `0` = written directly.
    #[serde(default)]
    pub extractor_id: u32,
    /// Session to attribute it to. `0` = the default session.
    #[serde(default)]
    pub session_id: u64,
    /// Memory ids this edge rests on (128-bit decimal strings). In a space
    /// created with `SPACE_CREATE`, 1–8 ids, each naming an active memory.
    #[serde(default)]
    pub evidence: Vec<String>,
    /// An opaque property blob, lowercase hex. A supersede REPLACES it, which
    /// is why `GET /v1/relations/{id}` returns it. Must be absent or empty in
    /// a space created with `SPACE_CREATE`.
    #[serde(default)]
    pub properties: Option<String>,
}

const fn default_confidence() -> f32 {
    1.0
}

impl CreateRelationBody {
    /// Build the wire request.
    ///
    /// # Errors
    /// A blank relation type, an id that will not parse, a self-edge, a
    /// confidence outside `[0,1]`, a backwards validity window, or a property
    /// blob that is not hex.
    pub fn to_request(&self) -> Result<RelationCreateRequest, String> {
        let relation_type = self.relation_type.trim().to_owned();
        if relation_type.is_empty() {
            return Err("relation_type must not be blank".into());
        }
        let from_entity = parse_uuid(&self.from_entity)?;
        let to_entity = parse_uuid(&self.to_entity)?;
        if from_entity == to_entity {
            return Err("from_entity and to_entity must differ".into());
        }
        if !(0.0..=1.0).contains(&self.confidence) {
            return Err("confidence must be between 0.0 and 1.0".into());
        }
        // `0` means "still valid", so only a real end before a real start is
        // backwards.
        if self.valid_to_unix_nanos != 0 && self.valid_to_unix_nanos < self.valid_from_unix_nanos {
            return Err("valid_to_unix_nanos must not precede valid_from_unix_nanos".into());
        }
        let evidence = self
            .evidence
            .iter()
            .map(|id| parse_memory_id(id).map(u128::to_be_bytes))
            .collect::<Result<Vec<_>, _>>()?;

        Ok(RelationCreateRequest {
            relation_type,
            from_entity,
            to_entity,
            properties_blob: match self.properties.as_deref() {
                Some(hex) => hex_decode(hex)?,
                None => Vec::new(),
            },
            evidence: EvidenceRefWire::Inline(evidence),
            extractor_id: self.extractor_id,
            confidence: self.confidence,
            valid_from_unix_nanos: self.valid_from_unix_nanos,
            valid_to_unix_nanos: self.valid_to_unix_nanos,
            session_id: self.session_id,
            request_id: brain_db_sdk::new_id(),
            act_as: None,
        })
    }
}

/// `POST /v1/relations/{id}/supersede` body — replace an edge with a revised
/// one, keeping both and the link between them.
#[derive(Debug, Deserialize)]
pub struct SupersedeRelationBody {
    /// The replacement edge.
    #[serde(flatten)]
    pub relation: CreateRelationBody,
}

impl SupersedeRelationBody {
    /// Build the wire request replacing `old_id`.
    ///
    /// # Errors
    /// The old id is not a UUID, or the replacement edge is invalid.
    pub fn to_request(&self, old_id: &str) -> Result<RelationSupersedeRequest, String> {
        Ok(RelationSupersedeRequest {
            old_relation_id: parse_uuid(old_id)?,
            new_relation: self.relation.to_request()?,
            request_id: brain_db_sdk::new_id(),
            act_as: None,
        })
    }
}

/// `DELETE /v1/relations/{id}` query.
///
/// Mirrors [`StatementRetireQuery`](super::statement::StatementRetireQuery):
/// a retired relation and a retired statement are classified by the same
/// closed audit set, so one trail reads the same way for both.
#[derive(Debug, Deserialize)]
pub struct TombstoneRelationQuery {
    /// Why it is being retired, from Brain's closed audit set:
    /// `1=SourceMemoryForgotten / 2=UserRequest / 3=SchemaInvalidation /
    /// 4=ExtractorRetraction`. Defaults to `UserRequest`, which is what a
    /// caller retiring an edge by hand is doing.
    #[serde(default = "user_request_reason")]
    pub reason: u8,
    /// A human note kept alongside it.
    #[serde(default)]
    pub message: Option<String>,
}

/// `TombstoneReason::UserRequest`, the audit code for a retirement a caller
/// asked for.
fn user_request_reason() -> u8 {
    2
}

impl Default for TombstoneRelationQuery {
    fn default() -> Self {
        Self {
            reason: user_request_reason(),
            message: None,
        }
    }
}

impl TombstoneRelationQuery {
    /// Build the wire request for `id`.
    ///
    /// # Errors
    /// The id is not a UUID.
    pub fn to_request(&self, id: &str) -> Result<RelationTombstoneRequest, String> {
        Ok(RelationTombstoneRequest {
            relation_id: parse_uuid(id)?,
            reason: self.reason,
            reason_message: self.message.clone().unwrap_or_default(),
            request_id: brain_db_sdk::new_id(),
            act_as: None,
        })
    }
}

/// `POST /v1/relations` response.
#[derive(Debug, Serialize)]
pub struct CreateRelationResponseDto {
    /// The new edge's id (UUID).
    pub relation_id: String,
}

impl From<RelationCreateResponse> for CreateRelationResponseDto {
    fn from(r: RelationCreateResponse) -> Self {
        Self {
            relation_id: uuid_string(&r.relation_id),
        }
    }
}

/// `POST /v1/relations/{id}/supersede` response.
#[derive(Debug, Serialize)]
pub struct SupersedeRelationResponseDto {
    /// The replacement's id (UUID).
    pub new_relation_id: String,
    /// The replacement's version within the chain.
    pub version: u32,
}

impl From<RelationSupersedeResponse> for SupersedeRelationResponseDto {
    fn from(r: RelationSupersedeResponse) -> Self {
        Self {
            new_relation_id: uuid_string(&r.new_relation_id),
            version: r.version,
        }
    }
}

/// `DELETE /v1/relations/{id}` response.
#[derive(Debug, Serialize)]
pub struct TombstoneRelationResponseDto {
    /// When the tombstone took effect (unix nanos).
    pub tombstoned_at_unix_nanos: u64,
}

impl From<RelationTombstoneResponse> for TombstoneRelationResponseDto {
    fn from(r: RelationTombstoneResponse) -> Self {
        Self {
            tombstoned_at_unix_nanos: r.tombstoned_at_unix_nanos,
        }
    }
}

#[cfg(test)]
mod relation_authoring_tests {
    use super::*;

    const FROM: &str = "019faf38-50c7-7820-9048-980d79a1aa27";
    const TO: &str = "019faf38-50c7-7820-9048-980d79a1aa28";
    const RID: &str = "019faf38-50f1-7202-a06f-fc0f4a810aad";

    fn body() -> CreateRelationBody {
        CreateRelationBody {
            relation_type: "works_at".into(),
            from_entity: FROM.into(),
            to_entity: TO.into(),
            confidence: 1.0,
            valid_from_unix_nanos: 0,
            valid_to_unix_nanos: 0,
            extractor_id: 0,
            session_id: 0,
            evidence: Vec::new(),
            properties: None,
        }
    }

    #[test]
    fn create_maps_endpoints_evidence_and_properties() {
        let req = CreateRelationBody {
            properties: Some("0a0b".into()),
            evidence: vec!["11".into()],
            ..body()
        }
        .to_request()
        .unwrap();
        assert_eq!(req.from_entity[15], 0x27);
        assert_eq!(req.to_entity[15], 0x28);
        assert_eq!(req.properties_blob, vec![0x0a, 0x0b]);
        // One variant on the wire, so this binding is total.
        let EvidenceRefWire::Inline(ids) = req.evidence;
        assert_eq!(u128::from_be_bytes(ids[0]), 11);
        assert!(req.act_as.is_none());
    }

    #[test]
    fn create_refuses_a_self_edge() {
        let err = CreateRelationBody {
            to_entity: FROM.into(),
            ..body()
        }
        .to_request()
        .unwrap_err();
        assert!(err.contains("must differ"));
    }

    #[test]
    fn create_rejects_blank_type_bad_confidence_and_backwards_windows() {
        assert!(
            CreateRelationBody {
                relation_type: "  ".into(),
                ..body()
            }
            .to_request()
            .is_err()
        );
        assert!(
            CreateRelationBody {
                confidence: -0.5,
                ..body()
            }
            .to_request()
            .is_err()
        );
        assert!(
            CreateRelationBody {
                valid_from_unix_nanos: 9,
                valid_to_unix_nanos: 1,
                ..body()
            }
            .to_request()
            .is_err()
        );
        assert!(
            CreateRelationBody {
                properties: Some("zz".into()),
                ..body()
            }
            .to_request()
            .is_err(),
            "properties that are not hex"
        );
    }

    #[test]
    fn the_read_exposes_the_properties_a_supersede_replaces() {
        let view = RelationView {
            relation_id: [1u8; 16],
            chain_root: [9u8; 16],
            relation_type: "works_at".into(),
            from_entity: [2u8; 16],
            to_entity: [3u8; 16],
            properties_blob: vec![0xbe, 0xef],
            evidence: EvidenceRefWire::Inline(vec![]),
            extractor_id: 4,
            extracted_at_unix_nanos: 5,
            confidence: 1.0,
            valid_from_unix_nanos: 0,
            valid_to_unix_nanos: 0,
            version: 2,
            superseded_by: [0u8; 16],
            supersedes: [7u8; 16],
            tombstoned: false,
            tombstoned_at_unix_nanos: 0,
            flags: 0,
        };
        let dto = RelationDetailDto::from(view);
        // Without this, revising an edge's validity would silently drop its
        // properties, since a supersede replaces the whole edge.
        assert_eq!(dto.properties.as_deref(), Some("beef"));
        assert_eq!(dto.version, 2);
        assert!(dto.superseded_by.is_none(), "unset reads as absent");
        assert!(dto.supersedes.is_some());
        assert_eq!(dto.extractor_id, 4);
    }

    #[test]
    fn supersede_nests_the_replacement_under_the_old_id() {
        let req = SupersedeRelationBody { relation: body() }
            .to_request(RID)
            .unwrap();
        assert_eq!(req.old_relation_id[15], 0xad);
        assert_eq!(req.new_relation.relation_type, "works_at");
    }

    #[test]
    fn tombstone_defaults_to_a_reason_brain_accepts() {
        // The old default was `0`, which is not a member of Brain's audit set:
        // omitting `reason` made the request fail outright.
        let bare = TombstoneRelationQuery::default().to_request(RID).unwrap();
        assert_eq!((bare.reason, bare.reason_message.as_str()), (2, ""));

        let given = TombstoneRelationQuery {
            reason: 3,
            message: Some("superseded by hand".into()),
        }
        .to_request(RID)
        .unwrap();
        assert_eq!(
            (given.reason, given.reason_message.as_str()),
            (3, "superseded by hand")
        );

        assert!(
            TombstoneRelationQuery::default()
                .to_request("nope")
                .is_err()
        );
    }
}
