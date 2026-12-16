//! Relation-graph request/response DTOs — the public JSON contract for the
//! `/v1/relations/{id}` verb and `/v1/entities/{id}/relations` (list by
//! direction).
//!
//! Typed relation and entity IDs are canonical UUID strings. Open projections
//! are identified by their source assertion and projection ordinal.

use crate::dto::DecimalU64;
use brain_db_sdk::wire::types::{
    EvidenceRefWire, GenericRelationIdentity, GenericRelationSlot, Modality, OpenRelationLabel,
    Polarity, Recurrence, RelationCreateRequest, RelationCreateResponse, RelationGetRequest,
    RelationIdentity, RelationListFromRequest, RelationListFromResponseFrame,
    RelationListToRequest, RelationListToResponseFrame, RelationSupersedeRequest,
    RelationSupersedeResponse, RelationTombstoneRequest, RelationTombstoneResponse, RelationView,
    TypedRelationIdentity, ValidityFilterWire,
};
use serde::{Deserialize, Serialize};

use super::receipt::AssertionIdDto;
use super::statement::RetireReasonDto;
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

/// The label and identity shared by relation reads and graph exports.
///
/// Every key is always present. A typed edge carries `relation_id` and a null
/// `ordinal`; an edge projected from an assertion carries `assertion_id` and
/// `ordinal` and a null `relation_id`. A typed edge projected from an assertion
/// also carries its `assertion_id`.
#[derive(Debug, Serialize)]
pub struct RelationIdentityDto {
    label: RelationLabelDto,
    relation_id: Option<String>,
    assertion_id: Option<AssertionIdDto>,
    ordinal: Option<u32>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "snake_case")]
enum RelationLabelDto {
    Typed {
        relation_type: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        open_label: Option<OpenRelationLabel>,
    },
    Generic {
        slot: GenericRelationSlot,
        /// The role's name when one names it: a qualifier's label (always
        /// present for `qualifier`) or the bound schema role.
        #[serde(skip_serializing_if = "Option::is_none")]
        role: Option<String>,
        base_form: String,
        definition: String,
        lang: String,
    },
}

impl From<TypedRelationIdentity> for RelationIdentityDto {
    fn from(identity: TypedRelationIdentity) -> Self {
        Self {
            label: RelationLabelDto::Typed {
                relation_type: identity.relation_type,
                open_label: identity.open_label,
            },
            relation_id: Some(uuid_string(&identity.relation_id)),
            assertion_id: identity.assertion_id.map(AssertionIdDto::from),
            ordinal: None,
        }
    }
}

impl From<GenericRelationIdentity> for RelationIdentityDto {
    fn from(identity: GenericRelationIdentity) -> Self {
        Self {
            label: RelationLabelDto::Generic {
                slot: identity.slot,
                role: identity.role,
                base_form: identity.base_form,
                definition: identity.definition,
                lang: identity.lang,
            },
            relation_id: None,
            assertion_id: Some(AssertionIdDto::from(identity.assertion_id)),
            ordinal: Some(identity.ordinal),
        }
    }
}

impl From<RelationIdentity> for RelationIdentityDto {
    fn from(identity: RelationIdentity) -> Self {
        match identity {
            RelationIdentity::Typed(typed) => typed.into(),
            RelationIdentity::Generic(generic) => generic.into(),
        }
    }
}

/// A read-side projection shared by relation detail and both list directions.
///
/// One shape for every row: the identity, the qualification and endpoints,
/// and `record` — the stored relation's lifecycle, null for an edge projected
/// from an assertion, which has no stored row of its own.
#[derive(Debug, Serialize)]
pub struct RelationDetailDto {
    #[serde(flatten)]
    identity: RelationIdentityDto,
    /// Whether the assertion is positive or negative.
    pub polarity: Polarity,
    /// The modality of the relation assertion.
    pub modality: Modality,
    /// Whether the assertion describes one instance or a recurring pattern.
    pub recurrence: Recurrence,
    /// The `from` endpoint entity (UUID).
    pub from_entity: String,
    /// The `to` endpoint entity (UUID).
    pub to_entity: String,
    /// The stored relation's lifecycle; null for an assertion projection.
    record: Option<RelationRecordDto>,
}

/// The lifecycle of a stored (typed) relation row.
#[derive(Debug, Serialize)]
struct RelationRecordDto {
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
    pub properties: Option<String>,
    /// Version within the supersession chain, 1-based.
    pub version: u32,
    /// The relation that replaced this one (UUID), or `null` if current.
    pub superseded_by: Option<String>,
    /// The relation this one replaced (UUID), or `null` if it is the first.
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
}

impl From<RelationView> for RelationDetailDto {
    fn from(v: RelationView) -> Self {
        match v {
            RelationView::Typed(v) => Self {
                identity: v.identity.into(),
                polarity: v.polarity,
                modality: v.modality,
                recurrence: v.recurrence,
                from_entity: uuid_string(&v.from_entity),
                to_entity: uuid_string(&v.to_entity),
                record: Some(RelationRecordDto {
                    confidence: v.confidence,
                    valid_from_unix_nanos: v.valid_from_unix_nanos,
                    valid_to_unix_nanos: v.valid_to_unix_nanos,
                    is_symmetric: v.flags & RELATION_FLAG_SYMMETRIC != 0,
                    tombstoned: v.tombstoned,
                    properties: (!v.properties_blob.is_empty())
                        .then(|| hex_encode(&v.properties_blob)),
                    version: v.version,
                    superseded_by: optional_uuid(&v.superseded_by),
                    supersedes: optional_uuid(&v.supersedes),
                    chain_root: uuid_string(&v.chain_root),
                    extractor_id: v.extractor_id,
                    extracted_at_unix_nanos: v.extracted_at_unix_nanos,
                    tombstoned_at_unix_nanos: v.tombstoned_at_unix_nanos,
                }),
            },
            RelationView::Generic(v) => Self {
                identity: v.identity.into(),
                polarity: v.polarity,
                modality: v.modality,
                recurrence: v.recurrence,
                from_entity: uuid_string(&v.from_entity),
                to_entity: uuid_string(&v.to_entity),
                record: None,
            },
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
/// from the path id. A parameter this route does not take is refused (`422`).
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ListRelationsQuery {
    /// `from`/outgoing (default) or `to`/incoming.
    #[serde(default)]
    pub direction: String,
    /// Relation-type filter; omitted → any type.
    #[serde(default, rename = "type")]
    pub relation_type: String,
    /// Open-label filter: keeps edges whose open label has this wording, case
    /// and punctuation aside (`moved to` matches `Moved-To`); omitted → any.
    #[serde(default)]
    pub label: String,
    /// Keep only relations valid at this instant.
    #[serde(default)]
    pub as_of_unix_nanos: Option<u64>,
    /// Keep only relations whose validity overlaps `[valid_from, valid_to)`;
    /// either bound may be omitted.
    #[serde(default)]
    pub valid_from_unix_nanos: Option<u64>,
    /// End of the validity window (exclusive).
    #[serde(default)]
    pub valid_to_unix_nanos: Option<u64>,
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
    match raw {
        "" | "from" => Ok(RelationSide::From),
        "to" => Ok(RelationSide::To),
        _ => Err("direction must be one of: from, to".into()),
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

    fn validity(&self) -> Result<ValidityFilterWire, String> {
        super::validity_filter(
            self.as_of_unix_nanos,
            self.valid_from_unix_nanos,
            self.valid_to_unix_nanos,
        )
    }

    /// Build the outgoing (`RELATION_LIST_FROM`) wire request from the path id.
    ///
    /// # Errors
    /// The id is not a UUID, the cursor is not hex, or the validity
    /// parameters conflict.
    pub fn to_from_request(&self, id: &str) -> Result<RelationListFromRequest, String> {
        Ok(RelationListFromRequest {
            from_entity: parse_uuid(id)?,
            relation_type_filter: self.relation_type.clone(),
            label_filter: self.label.clone(),
            validity: self.validity()?,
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
    /// As [`Self::to_from_request`].
    pub fn to_to_request(&self, id: &str) -> Result<RelationListToRequest, String> {
        Ok(RelationListToRequest {
            to_entity: parse_uuid(id)?,
            relation_type_filter: self.relation_type.clone(),
            label_filter: self.label.clone(),
            validity: self.validity()?,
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
    fn from_views(views: impl Iterator<Item = RelationView>, next_cursor: Option<String>) -> Self {
        let relations: Vec<_> = views.map(RelationDetailDto::from).collect();
        let count = relations.len();
        Self {
            relations,
            count,
            next_cursor,
        }
    }
}

impl From<Vec<RelationListFromResponseFrame>> for ListRelationsResponseDto {
    fn from(frames: Vec<RelationListFromResponseFrame>) -> Self {
        let next_cursor = tail_cursor(frames.last().map(|f| f.next_cursor.as_slice()));
        Self::from_views(frames.into_iter().flat_map(|f| f.items), next_cursor)
    }
}

impl From<Vec<RelationListToResponseFrame>> for ListRelationsResponseDto {
    fn from(frames: Vec<RelationListToResponseFrame>) -> Self {
        let next_cursor = tail_cursor(frames.last().map(|f| f.next_cursor.as_slice()));
        Self::from_views(frames.into_iter().flat_map(|f| f.items), next_cursor)
    }
}

#[cfg(test)]
mod relation_tests {
    use super::*;
    use brain_db_sdk::wire::types::TypedRelationView;

    fn sample_view(flags: u32) -> RelationView {
        RelationView::Typed(TypedRelationView {
            identity: TypedRelationIdentity {
                relation_id: [0x01u8; 16],
                relation_type: "test:assigned_to".into(),
                assertion_id: None,
                open_label: None,
            },
            chain_root: [0u8; 16],
            polarity: Polarity::Negative,
            modality: Modality::Scheduled,
            recurrence: Recurrence::Single,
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
        })
    }

    #[test]
    fn detail_reads_symmetric_from_flags_and_uuidifies() {
        let dto = RelationDetailDto::from(sample_view(RELATION_FLAG_SYMMETRIC));
        assert!(dto.record.unwrap().is_symmetric);
        assert!(dto.identity.relation_id.unwrap().contains('-'));
        assert!(dto.from_entity.contains('-') && dto.to_entity.contains('-'));

        let dto = RelationDetailDto::from(sample_view(0));
        assert!(!dto.record.unwrap().is_symmetric);
    }

    /// A typed edge and an edge projected from an assertion are one row
    /// shape: the same keys, with the absent identity and lifecycle as null.
    #[test]
    fn typed_and_projected_relation_rows_share_one_shape() {
        use brain_db_sdk::wire::types::{AssertionId, GenericRelationView};

        let keys = |view| {
            let row = serde_json::to_value(RelationDetailDto::from(view)).unwrap();
            let keys: Vec<String> = row.as_object().unwrap().keys().cloned().collect();
            (keys, row)
        };
        let (typed_keys, typed) = keys(sample_view(0));
        let (generic_keys, generic) = keys(RelationView::Generic(GenericRelationView {
            identity: GenericRelationIdentity {
                assertion_id: AssertionId {
                    memory_id: 7,
                    generation: 1,
                    ordinal: 2,
                },
                ordinal: 0,
                slot: GenericRelationSlot::Participant,
                role: None,
                base_form: "work alongside".into(),
                definition: "collaborate with on assigned work".into(),
                lang: "en".into(),
            },
            from_entity: [0x02u8; 16],
            to_entity: [0x03u8; 16],
            polarity: Polarity::Positive,
            modality: Modality::Actual,
            recurrence: Recurrence::Recurring,
        }));
        assert_eq!(typed_keys, generic_keys);
        assert!(typed["ordinal"].is_null() && typed["assertion_id"].is_null());
        assert!(typed["record"]["chain_root"].is_string());
        assert!(typed["record"]["superseded_by"].is_null());
        assert!(generic["relation_id"].is_null() && generic["record"].is_null());
        assert_eq!(generic["ordinal"], 0);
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
        for other in ["incoming", "outgoing", "TO", "sideways"] {
            assert!(
                ListRelationsQuery {
                    direction: other.into(),
                    ..Default::default()
                }
                .side()
                .is_err(),
                "{other}"
            );
        }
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
    fn a_list_carries_the_label_and_validity_filters_to_both_directions() {
        let id = "00000000-0000-0000-0000-000000000005";
        let q = ListRelationsQuery {
            label: "moved to".into(),
            valid_from_unix_nanos: Some(100),
            ..Default::default()
        };
        let window = ValidityFilterWire::Window {
            from_unix_nanos: Some(100),
            to_unix_nanos: None,
        };
        let from = q.to_from_request(id).unwrap();
        assert_eq!(
            (from.label_filter.as_str(), from.validity),
            ("moved to", window)
        );
        let to = q.to_to_request(id).unwrap();
        assert_eq!(
            (to.label_filter.as_str(), to.validity),
            ("moved to", window)
        );

        let conflicting = ListRelationsQuery {
            as_of_unix_nanos: Some(5),
            valid_to_unix_nanos: Some(9),
            ..Default::default()
        };
        assert!(conflicting.to_from_request(id).is_err());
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
            ..Default::default()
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
        let page = ListRelationsResponseDto::from(vec![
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
        assert_eq!(page.relations.len(), 2);
        assert_eq!(page.count, 2);
        assert_eq!(page.next_cursor.as_deref(), Some("02"));

        let page = ListRelationsResponseDto::from(vec![RelationListToResponseFrame {
            items: vec![view],
            next_cursor: Vec::new(),
            cumulative_count: 1,
            is_final: true,
        }]);
        assert!(page.next_cursor.is_none());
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

    /// "Ana is the lead at Vega": the projected edge to Vega names the
    /// qualifier role it fills, on both the typed `related_to` edge and the
    /// generic edge; an authored edge carries no role.
    #[test]
    fn a_projected_edge_names_the_role_its_target_fills() {
        use brain_db_sdk::wire::types::{AssertionId, RelationRole};

        let assertion_id = AssertionId {
            memory_id: 7,
            generation: 1,
            ordinal: 2,
        };
        let typed = RelationIdentityDto::from(TypedRelationIdentity {
            relation_id: [0x02u8; 16],
            relation_type: "brain:related_to".into(),
            assertion_id: Some(assertion_id),
            open_label: Some(OpenRelationLabel {
                text: "is the lead at".into(),
                definition: "holds a leading position in an organization".into(),
                role: Some(RelationRole {
                    slot: GenericRelationSlot::Qualifier,
                    name: Some("organization".into()),
                }),
            }),
        });
        let typed = serde_json::to_value(typed).unwrap();
        assert_eq!(
            typed["label"]["typed"]["open_label"]["role"],
            serde_json::json!({"slot": "qualifier", "name": "organization"})
        );

        let generic = |slot, role: Option<&str>| {
            serde_json::to_value(RelationIdentityDto::from(GenericRelationIdentity {
                assertion_id,
                ordinal: 0,
                slot,
                role: role.map(Into::into),
                base_form: "move".into(),
                definition: "change residence".into(),
                lang: "en".into(),
            }))
            .unwrap()
        };
        let qualifier = generic(GenericRelationSlot::Qualifier, Some("organization"));
        assert_eq!(qualifier["label"]["generic"]["slot"], "qualifier");
        assert_eq!(qualifier["label"]["generic"]["role"], "organization");
        let origin = generic(GenericRelationSlot::Origin, None);
        assert_eq!(origin["label"]["generic"]["slot"], "origin");
        assert!(origin["label"]["generic"].get("role").is_none());

        let authored = RelationIdentityDto::from(TypedRelationIdentity {
            relation_id: [0x03u8; 16],
            relation_type: "brain:related_to".into(),
            assertion_id: None,
            open_label: Some(OpenRelationLabel {
                text: "worked alongside".into(),
                definition: "collaborated with on assigned work".into(),
                role: None,
            }),
        });
        let authored = serde_json::to_value(authored).unwrap();
        assert!(
            authored["label"]["typed"]["open_label"]
                .get("role")
                .is_none()
        );
    }
}

// --- Authoring --------------------------------------------------------------
//
// Asserting an edge directly, revising it, and retiring it. Reads were already
// here; without these the typed graph could only ever be what the extractor
// inferred.

/// `POST /v1/relations` body — assert an edge between two entities.
#[derive(Debug, Deserialize)]
pub struct CreateRelationBody {
    /// A declared relation type or the wording of an open relation.
    pub relation_type: String,
    /// Meaning of the wording when no active declaration matches it.
    pub definition: Option<String>,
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
    /// Session to attribute it to as a canonical decimal string.
    /// `"0"` = the default session.
    #[serde(default)]
    pub session_id: DecimalU64,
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
            definition: self.definition.clone(),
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
            session_id: self.session_id.get(),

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

            act_as: None,
        })
    }
}

/// `DELETE /v1/relations/{id}` query.
///
/// Takes the same audit reasons as
/// [`StatementRetireQuery`](super::statement::StatementRetireQuery), so one
/// trail reads the same way for statements and relations.
#[derive(Debug, Default, Deserialize)]
pub struct TombstoneRelationQuery {
    /// Why it is being retired; `user_request` when omitted.
    #[serde(default)]
    pub reason: RetireReasonDto,
    /// A human note kept alongside it.
    #[serde(default)]
    pub message: Option<String>,
}

impl TombstoneRelationQuery {
    /// Build the wire request for `id`.
    ///
    /// # Errors
    /// The id is not a UUID.
    pub fn to_request(&self, id: &str) -> Result<RelationTombstoneRequest, String> {
        Ok(RelationTombstoneRequest {
            relation_id: parse_uuid(id)?,
            reason: self.reason.into(),
            reason_message: self.message.clone().unwrap_or_default(),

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
    use brain_db_sdk::wire::types::TypedRelationView;

    #[test]
    fn create_maps_a_canonical_decimal_session_id() {
        let body_json = |id: &str| {
            format!(
                r#"{{"relation_type":"works_at","from_entity":"{FROM}","to_entity":"{TO}","session_id":{id}}}"#
            )
        };
        let body: CreateRelationBody =
            serde_json::from_str(&body_json(r#""9007199254740993""#)).unwrap();
        let req = body.to_request().unwrap();
        assert_eq!(req.session_id, 9_007_199_254_740_993);
        assert!(req.act_as.is_none());
    }

    #[test]
    fn create_refuses_invalid_session_ids() {
        for id in ["7", r#""07""#] {
            let json = format!(
                r#"{{"relation_type":"works_at","from_entity":"{FROM}","to_entity":"{TO}","session_id":{id}}}"#
            );
            assert!(
                serde_json::from_str::<CreateRelationBody>(&json).is_err(),
                "{json}"
            );
        }
    }

    const FROM: &str = "019faf38-50c7-7820-9048-980d79a1aa27";
    const TO: &str = "019faf38-50c7-7820-9048-980d79a1aa28";
    const RID: &str = "019faf38-50f1-7202-a06f-fc0f4a810aad";

    fn body() -> CreateRelationBody {
        CreateRelationBody {
            relation_type: "works_at".into(),
            definition: None,
            from_entity: FROM.into(),
            to_entity: TO.into(),
            confidence: 1.0,
            valid_from_unix_nanos: 0,
            valid_to_unix_nanos: 0,
            extractor_id: 0,
            session_id: DecimalU64::default(),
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
        let view = RelationView::Typed(TypedRelationView {
            identity: TypedRelationIdentity {
                relation_id: [1u8; 16],
                relation_type: "test:assigned_to".into(),
                assertion_id: None,
                open_label: None,
            },
            chain_root: [9u8; 16],
            polarity: Polarity::Positive,
            modality: Modality::Permitted,
            recurrence: Recurrence::Single,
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
        });
        let dto = RelationDetailDto::from(view).record.unwrap();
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
        // An omitted reason is the caller retiring the edge by hand.
        let bare = TombstoneRelationQuery::default().to_request(RID).unwrap();
        assert_eq!((bare.reason, bare.reason_message.as_str()), (2, ""));

        let given = TombstoneRelationQuery {
            reason: RetireReasonDto::SchemaInvalidation,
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

    #[test]
    fn tombstone_reason_is_a_name_and_a_number_is_refused() {
        let parse = |query: &str| {
            let uri: axum::http::Uri = format!("/v1/relations/x?{query}").parse().unwrap();
            axum::extract::Query::<TombstoneRelationQuery>::try_from_uri(&uri).map(|q| q.0)
        };
        let q = parse("reason=extractor_retraction").unwrap();
        assert_eq!(q.to_request(RID).unwrap().reason, 4);
        assert!(parse("reason=3").is_err());
        assert!(parse("reason=ExtractorRetraction").is_err());
    }
}
