//! Memory-graph edge verbs (link / unlink) + the typed-graph export
//! (GRAPH_FETCH).

// The DTOs below mirror the HTTP contract one-for-one: the JSON field names are
// the API, and `tools/http_manifest.py` emits every one of them — with its type
// and serde attributes — into `contract/http-routes.json`, which the three SDK
// clients are checked against. A doc comment on each of ~312 fields would
// restate the field name; the ones that carry meaning beyond their name have
// one written below.
#![allow(missing_docs)]

use brain_db_sdk::wire::types::{
    EdgeKindWire, GraphEdge, GraphEdgeKindWire, GraphFetchRequest, GraphFetchResponseFrame,
    GraphNode, GraphNodeKindWire, GraphStatementRef, LinkResponse, Modality, Polarity, Recurrence,
    UnlinkResponse, WireMemoryId,
};
use serde::{Deserialize, Serialize};

use super::memory::ClaimStateDto;
use super::relation::RelationIdentityDto;
use super::{hex_decode, hex_encode, mem_id_decimal, parse_memory_id, uuid_string};

/// Parse an edge-kind name to its wire variant; only the exact snake_case
/// names are accepted.
fn parse_edge_kind(s: &str) -> Result<EdgeKindWire, String> {
    Ok(match s {
        "caused" => EdgeKindWire::Caused,
        "followed_by" => EdgeKindWire::FollowedBy,
        "derived_from" => EdgeKindWire::DerivedFrom,
        "similar_to" => EdgeKindWire::SimilarTo,
        "contradicts" => EdgeKindWire::Contradicts,
        "supports" => EdgeKindWire::Supports,
        "references" => EdgeKindWire::References,
        "part_of" => EdgeKindWire::PartOf,
        "supersedes" => EdgeKindWire::Supersedes,
        other => return Err(format!("unknown edge kind `{other}`")),
    })
}

/// Render an edge kind as its snake-case name.
pub(crate) fn edge_kind_str(k: EdgeKindWire) -> &'static str {
    match k {
        EdgeKindWire::Caused => "caused",
        EdgeKindWire::FollowedBy => "followed_by",
        EdgeKindWire::DerivedFrom => "derived_from",
        EdgeKindWire::SimilarTo => "similar_to",
        EdgeKindWire::Contradicts => "contradicts",
        EdgeKindWire::Supports => "supports",
        EdgeKindWire::References => "references",
        EdgeKindWire::PartOf => "part_of",
        EdgeKindWire::Supersedes => "supersedes",
    }
}

/// `POST /v1/links` body — create/overwrite a directed edge between two memories.
#[derive(Debug, Deserialize)]
pub struct LinkBody {
    pub source: String,
    pub target: String,
    pub kind: String,
    /// `[0, 1]` for most kinds; `[-1, 1]` for `contradicts`. Defaults to `1.0`.
    #[serde(default = "default_weight")]
    pub weight: f32,
}

fn default_weight() -> f32 {
    1.0
}

impl LinkBody {
    /// Parse into `(source, target, kind, weight)`.
    pub fn parts(&self) -> Result<(WireMemoryId, WireMemoryId, EdgeKindWire, f32), String> {
        Ok((
            parse_memory_id(&self.source)?,
            parse_memory_id(&self.target)?,
            parse_edge_kind(&self.kind)?,
            self.weight,
        ))
    }
}

/// `POST /v1/links` response.
#[derive(Debug, Serialize)]
pub struct LinkResponseDto {
    pub source: String,
    pub target: String,
    pub kind: &'static str,
    pub weight: f32,
    pub created_at_unix_nanos: u64,
    pub already_existed: bool,
}

impl From<LinkResponse> for LinkResponseDto {
    fn from(r: LinkResponse) -> Self {
        Self {
            source: r.source.to_string(),
            target: r.target.to_string(),
            kind: edge_kind_str(r.kind),
            weight: r.weight,
            created_at_unix_nanos: r.created_at_unix_nanos,
            already_existed: r.already_existed,
        }
    }
}

/// `DELETE /v1/links` body — remove a directed edge (idempotent).
#[derive(Debug, Deserialize)]
pub struct UnlinkBody {
    pub source: String,
    pub target: String,
    pub kind: String,
}

impl UnlinkBody {
    /// Parse into `(source, target, kind)`.
    pub fn parts(&self) -> Result<(WireMemoryId, WireMemoryId, EdgeKindWire), String> {
        Ok((
            parse_memory_id(&self.source)?,
            parse_memory_id(&self.target)?,
            parse_edge_kind(&self.kind)?,
        ))
    }
}

/// `DELETE /v1/links` response.
#[derive(Debug, Serialize)]
pub struct UnlinkResponseDto {
    pub source: String,
    pub target: String,
    pub kind: &'static str,
    pub removed: bool,
}

impl From<UnlinkResponse> for UnlinkResponseDto {
    fn from(r: UnlinkResponse) -> Self {
        Self {
            source: r.source.to_string(),
            target: r.target.to_string(),
            kind: edge_kind_str(r.kind),
            removed: r.removed,
        }
    }
}

// ---- typed-graph export (GET /v1/graph) ----------------------------------

/// Default / max statements consumed off the spine per `GET /v1/graph` page.
const GRAPH_DEFAULT_LIMIT: u32 = 200;
const GRAPH_MAX_LIMIT: u32 = 500;

/// Render a 16-byte node id per its kind: memory ids are 128-bit decimals
/// (matching `/v1/memories` + `/v1/recall`); entity/statement ids are UUIDs.
fn node_id_str(id: &[u8; 16], kind: GraphNodeKindWire) -> String {
    if kind == GraphNodeKindWire::Memory {
        mem_id_decimal(id)
    } else {
        uuid_string(id)
    }
}

/// `GET /v1/graph` query parameters. Default layer is the concept map
/// (entities + Relation/Fact edges); the toggles add value-object statement
/// nodes and source-memory provenance nodes. A parameter this route does not
/// take is refused (`422`).
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GraphFetchQuery {
    /// Most rows (nodes + edges) on one page, in `1..=500` (default 200).
    #[serde(default)]
    pub limit: Option<u32>,
    /// Opaque keyset cursor (hex) from a previous page's `next_cursor`.
    #[serde(default)]
    pub cursor: Option<String>,
    /// Emit value-object statement nodes + `has_statement` edges.
    #[serde(default)]
    pub include_statements: Option<bool>,
    /// Emit source memory nodes + `mentions` edges.
    #[serde(default)]
    pub include_memories: Option<bool>,
    /// Emit the stored memory↔memory edges (`similar_to`, `followed_by`, …)
    /// between the page's memory nodes. Requires `include_memories`; asking
    /// for it alone is rejected up front rather than by the server, so the
    /// caller gets a 400 naming the missing layer instead of a wire error.
    #[serde(default)]
    pub include_memory_edges: Option<bool>,
    /// Include tombstoned statements/relations (default false).
    #[serde(default)]
    pub include_tombstoned: Option<bool>,
    /// Keep only relations and statements valid at this instant.
    #[serde(default)]
    pub as_of_unix_nanos: Option<u64>,
    /// Keep only relations and statements whose validity overlaps
    /// `[valid_from, valid_to)`; either bound may be omitted.
    #[serde(default)]
    pub valid_from_unix_nanos: Option<u64>,
    /// End of the validity window (exclusive).
    #[serde(default)]
    pub valid_to_unix_nanos: Option<u64>,
}

impl GraphFetchQuery {
    pub fn to_request(&self) -> Result<GraphFetchRequest, String> {
        let limit = super::bounded("limit", self.limit, GRAPH_DEFAULT_LIMIT, GRAPH_MAX_LIMIT)?;
        let cursor = match &self.cursor {
            Some(c) if !c.is_empty() => hex_decode(c)?,
            _ => Vec::new(),
        };
        let include_memories = self.include_memories.unwrap_or(false);
        let include_memory_edges = self.include_memory_edges.unwrap_or(false);
        if include_memory_edges && !include_memories {
            return Err(
                "include_memory_edges requires include_memories: memory↔memory edges hang off \
                 memory nodes, and without that layer their endpoints would not be in the page"
                    .to_string(),
            );
        }
        Ok(GraphFetchRequest {
            limit,
            cursor,
            include_statements: self.include_statements.unwrap_or(false),
            include_memories,
            include_memory_edges,
            include_tombstoned: self.include_tombstoned.unwrap_or(false),
            validity: super::validity_filter(
                self.as_of_unix_nanos,
                self.valid_from_unix_nanos,
                self.valid_to_unix_nanos,
            )?,
            act_as: None,
        })
    }
}

/// One graph node. `kind`: `entity` | `statement` | `memory`.
#[derive(Debug, Serialize)]
pub struct GraphNodeDto {
    /// Entity/statement UUID or memory decimal id, per `kind`.
    pub id: String,
    pub kind: &'static str,
    pub label: String,
    /// Declared entity type qname (e.g. `acme:Person`); `null` for an entity
    /// of open type and for every other node.
    pub type_qname: Option<String>,
    /// Open entity kind (`person`, `organization`, `place`, `thing` or a user
    /// detection label); `null` for an entity without labelled evidence and
    /// for every other node.
    pub entity_kind: Option<String>,
    /// A statement node's claim state (`current`, `contested`, …); omitted on
    /// every other node.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub state: Option<ClaimStateDto>,
}

impl From<GraphNode> for GraphNodeDto {
    fn from(n: GraphNode) -> Self {
        let kind = match n.kind {
            GraphNodeKindWire::Entity => "entity",
            GraphNodeKindWire::Statement => "statement",
            GraphNodeKindWire::Memory => "memory",
        };
        Self {
            id: node_id_str(&n.id, n.kind),
            kind,
            label: n.label,
            type_qname: n.type_qname,
            entity_kind: n.entity_kind,
            state: n.state.map(ClaimStateDto::from),
        }
    }
}

/// One graph edge. `kind` is `relation` | `fact` | `has_statement` |
/// `mentions` for the typed-graph projections, or one of the nine
/// memory↔memory link names (`caused` | `followed_by` | `derived_from` |
/// `similar_to` | `contradicts` | `supports` | `references` | `part_of` |
/// `supersedes`).
#[derive(Debug, Serialize)]
pub struct GraphEdgeDto {
    pub from_id: String,
    pub to_id: String,
    pub kind: &'static str,
    /// Relation projection identity or the display label of a non-relation edge.
    #[serde(flatten)]
    identity: GraphEdgeIdentityDto,
    /// The statement a `fact` or `has_statement` edge projects; omitted on
    /// every other edge.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub statement: Option<GraphStatementDto>,
    /// Relation edges carry polarity, modality and recurrence.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub polarity: Option<Polarity>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub modality: Option<Modality>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub recurrence: Option<Recurrence>,
}

/// The statement behind a `fact` or `has_statement` edge. The edge's `label`
/// is the readable predicate; `predicate` is its registry qname.
#[derive(Debug, Serialize)]
pub struct GraphStatementDto {
    /// The statement id (UUID).
    pub statement_id: String,
    pub predicate: String,
    pub state: ClaimStateDto,
    /// `negative`: the source denies the claim; it is never a value of its
    /// subject.
    pub polarity: Polarity,
}

impl From<GraphStatementRef> for GraphStatementDto {
    fn from(s: GraphStatementRef) -> Self {
        Self {
            statement_id: uuid_string(&s.statement_id),
            predicate: s.predicate,
            state: s.state.into(),
            polarity: s.polarity,
        }
    }
}

#[derive(Debug, Serialize)]
#[serde(untagged)]
enum GraphEdgeIdentityDto {
    Relation(Box<RelationIdentityDto>),
    Display { label: String },
}

impl From<GraphEdge> for GraphEdgeDto {
    fn from(e: GraphEdge) -> Self {
        use GraphEdgeKindWire as Edge;
        use GraphNodeKindWire::{Entity, Memory, Statement};

        let (kind, from_kind, to_kind) = match e.kind {
            Edge::Relation => ("relation", Entity, Entity),
            Edge::Fact => ("fact", Entity, Entity),
            Edge::HasStatement => ("has_statement", Entity, Statement),
            Edge::Mentions => ("mentions", Memory, Entity),
            Edge::Caused => (edge_kind_str(EdgeKindWire::Caused), Memory, Memory),
            Edge::FollowedBy => (edge_kind_str(EdgeKindWire::FollowedBy), Memory, Memory),
            Edge::DerivedFrom => (edge_kind_str(EdgeKindWire::DerivedFrom), Memory, Memory),
            Edge::SimilarTo => (edge_kind_str(EdgeKindWire::SimilarTo), Memory, Memory),
            Edge::Contradicts => (edge_kind_str(EdgeKindWire::Contradicts), Memory, Memory),
            Edge::Supports => (edge_kind_str(EdgeKindWire::Supports), Memory, Memory),
            Edge::References => (edge_kind_str(EdgeKindWire::References), Memory, Memory),
            Edge::PartOf => (edge_kind_str(EdgeKindWire::PartOf), Memory, Memory),
            Edge::Supersedes => (edge_kind_str(EdgeKindWire::Supersedes), Memory, Memory),
        };
        Self {
            from_id: node_id_str(&e.from_id, from_kind),
            to_id: node_id_str(&e.to_id, to_kind),
            kind,
            identity: match e.relation {
                Some(identity) => GraphEdgeIdentityDto::Relation(Box::new(identity.into())),
                None => GraphEdgeIdentityDto::Display { label: e.label },
            },
            statement: e.statement.map(GraphStatementDto::from),
            polarity: e.polarity,
            modality: e.modality,
            recurrence: e.recurrence,
        }
    }
}

/// `GET /v1/graph` response: a page of at most `limit` rows (nodes + edges)
/// plus the resume cursor. No row appears on two pages; an edge may name a
/// node from another page, so join by id. `next_cursor` is omitted when the
/// export is exhausted.
#[derive(Debug, Serialize)]
pub struct GraphPageDto {
    pub nodes: Vec<GraphNodeDto>,
    pub edges: Vec<GraphEdgeDto>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
}

impl GraphPageDto {
    pub fn from_frames(frames: Vec<GraphFetchResponseFrame>) -> Self {
        let next = frames
            .last()
            .map(|f| f.next_cursor.clone())
            .filter(|c| !c.is_empty())
            .map(|c| hex_encode(&c));
        let mut nodes = Vec::new();
        let mut edges = Vec::new();
        for f in frames {
            nodes.extend(f.nodes.into_iter().map(GraphNodeDto::from));
            edges.extend(f.edges.into_iter().map(GraphEdgeDto::from));
        }
        Self {
            nodes,
            edges,
            next_cursor: next,
        }
    }
}

#[cfg(test)]
mod graph_tests {
    use super::*;

    #[test]
    fn query_refuses_an_out_of_range_limit_and_defaults_layers() {
        for bad in [0, GRAPH_MAX_LIMIT + 1, 9999] {
            let err = GraphFetchQuery {
                limit: Some(bad),
                cursor: None,
                include_statements: None,
                include_memories: Some(true),
                include_memory_edges: None,
                include_tombstoned: None,
                ..Default::default()
            }
            .to_request()
            .expect_err("an out-of-range limit must be refused");
            assert!(err.contains("limit"), "limit {bad} gave {err}");
        }
        let q = GraphFetchQuery {
            limit: Some(GRAPH_MAX_LIMIT),
            cursor: None,
            include_statements: None,
            include_memories: Some(true),
            include_memory_edges: None,
            include_tombstoned: None,
            ..Default::default()
        };
        let r = q.to_request().unwrap();
        assert_eq!(r.limit, GRAPH_MAX_LIMIT);
        assert!(!r.include_statements);
        assert!(r.include_memories);
        assert!(!r.include_memory_edges);
        assert_eq!(r.cursor, [] as [u8; 0]);
    }

    #[test]
    fn memory_edges_require_the_memory_layer() {
        let alone = GraphFetchQuery {
            limit: None,
            cursor: None,
            include_statements: None,
            include_memories: None,
            include_memory_edges: Some(true),
            include_tombstoned: None,
            ..Default::default()
        };
        let err = alone.to_request().unwrap_err();
        assert!(err.contains("include_memories"), "{err}");

        let together = GraphFetchQuery {
            limit: None,
            cursor: None,
            include_statements: None,
            include_memories: Some(true),
            include_memory_edges: Some(true),
            include_tombstoned: None,
            ..Default::default()
        };
        let r = together.to_request().unwrap();
        assert!(r.include_memories && r.include_memory_edges);
    }

    /// Every memory↔memory kind a link names round-trips through its name,
    /// `supersedes` included.
    #[test]
    fn link_kind_names_round_trip_through_the_wire_kinds() {
        for kind in [
            EdgeKindWire::Caused,
            EdgeKindWire::FollowedBy,
            EdgeKindWire::DerivedFrom,
            EdgeKindWire::SimilarTo,
            EdgeKindWire::Contradicts,
            EdgeKindWire::Supports,
            EdgeKindWire::References,
            EdgeKindWire::PartOf,
            EdgeKindWire::Supersedes,
        ] {
            assert_eq!(parse_edge_kind(edge_kind_str(kind)), Ok(kind));
        }
        assert_eq!(edge_kind_str(EdgeKindWire::Supersedes), "supersedes");
        assert!(parse_edge_kind("superseded_by").is_err());
    }

    #[test]
    fn memory_edge_kinds_name_each_kind_and_read_both_ends_as_memories() {
        let mut a = [0u8; 16];
        a[15] = 11;
        let mut b = [0u8; 16];
        b[15] = 12;
        let expected = [
            (GraphEdgeKindWire::Caused, "caused"),
            (GraphEdgeKindWire::FollowedBy, "followed_by"),
            (GraphEdgeKindWire::DerivedFrom, "derived_from"),
            (GraphEdgeKindWire::SimilarTo, "similar_to"),
            (GraphEdgeKindWire::Contradicts, "contradicts"),
            (GraphEdgeKindWire::Supports, "supports"),
            (GraphEdgeKindWire::References, "references"),
            (GraphEdgeKindWire::PartOf, "part_of"),
            (GraphEdgeKindWire::Supersedes, "supersedes"),
        ];
        for (kind, name) in expected {
            let e = GraphEdgeDto::from(GraphEdge {
                from_id: a,
                to_id: b,
                kind,
                label: name.to_string(),
                statement: None,
                relation: None,
                polarity: None,
                modality: None,
                recurrence: None,
            });
            assert_eq!(e.kind, name, "kind {kind:?}");
            // Both ends are memories → 128-bit decimals, never UUIDs.
            assert_eq!(e.from_id, "11");
            assert_eq!(e.to_id, "12");
        }
    }

    #[test]
    fn a_fact_edge_carries_its_statement_and_a_statement_node_its_state() {
        use brain_db_sdk::wire::types::ClaimStateWire;

        let fact = GraphEdgeDto::from(GraphEdge {
            from_id: [0x01; 16],
            to_id: [0x02; 16],
            kind: GraphEdgeKindWire::Fact,
            label: "works_at".into(),
            statement: Some(GraphStatementRef {
                statement_id: [0x05; 16],
                predicate: "brain:works_at--0a1b2c3d4e5f6071".into(),
                state: ClaimStateWire::Current,
                polarity: Polarity::Negative,
            }),
            relation: None,
            polarity: None,
            modality: None,
            recurrence: None,
        });
        let json = serde_json::to_value(&fact).unwrap();
        assert_eq!(json["label"], "works_at");
        assert_eq!(
            json["statement"]["predicate"],
            "brain:works_at--0a1b2c3d4e5f6071"
        );
        assert_eq!(json["statement"]["state"], "current");
        assert_eq!(json["statement"]["polarity"], "negative");
        assert!(
            json["statement"]["statement_id"]
                .as_str()
                .unwrap()
                .contains('-')
        );

        let node = GraphNodeDto::from(GraphNode {
            id: [0x05; 16],
            kind: GraphNodeKindWire::Statement,
            label: "dose: 20 mg".into(),
            type_qname: None,
            entity_kind: None,
            state: Some(ClaimStateWire::Contested),
        });
        let json = serde_json::to_value(&node).unwrap();
        assert_eq!(json["state"], "contested");
        assert!(json["type_qname"].is_null());
    }

    #[test]
    fn graph_query_takes_one_validity_filter_and_refuses_unknown_parameters() {
        use brain_db_sdk::wire::types::ValidityFilterWire;

        let parse = |q: &str| {
            let uri: axum::http::Uri = format!("/v1/graph?{q}").parse().unwrap();
            axum::extract::Query::<GraphFetchQuery>::try_from_uri(&uri).map(|q| q.0)
        };
        let r = parse("as_of_unix_nanos=150").unwrap().to_request().unwrap();
        assert_eq!(r.validity, ValidityFilterWire::AsOf { at_unix_nanos: 150 });
        let r = parse("valid_from_unix_nanos=1&valid_to_unix_nanos=9")
            .unwrap()
            .to_request()
            .unwrap();
        assert_eq!(
            r.validity,
            ValidityFilterWire::Window {
                from_unix_nanos: Some(1),
                to_unix_nanos: Some(9)
            }
        );
        assert!(
            parse("as_of_unix_nanos=1&valid_to_unix_nanos=9")
                .unwrap()
                .to_request()
                .is_err()
        );
        assert!(
            parse("as_of=150").is_err(),
            "an unknown parameter is refused"
        );
    }

    #[test]
    fn foreign_graph_classifiers_are_refused() {
        use brain_db_sdk::wire::cbor::{from_cbor_bytes, to_cbor_bytes};

        let foreign = to_cbor_bytes(&99u8);
        assert!(from_cbor_bytes::<GraphEdgeKindWire>(&foreign).is_err());
        assert!(from_cbor_bytes::<GraphNodeKindWire>(&foreign).is_err());
    }

    #[test]
    fn entity_node_is_uuid_memory_node_is_decimal() {
        let mut id = [0u8; 16];
        id[15] = 5;
        let ent = GraphNodeDto::from(GraphNode {
            id,
            kind: GraphNodeKindWire::Entity,
            label: "Sarah Chen".into(),
            type_qname: None,
            entity_kind: Some("person".into()),
            state: None,
        });
        assert_eq!(ent.kind, "entity");
        assert_eq!(ent.id, "00000000-0000-0000-0000-000000000005");

        let mem = GraphNodeDto::from(GraphNode {
            id,
            kind: GraphNodeKindWire::Memory,
            label: "a memory".into(),
            type_qname: None,
            entity_kind: None,
            state: None,
        });
        assert_eq!(mem.kind, "memory");
        assert_eq!(mem.id, "5"); // 128-bit decimal, not UUID
    }

    #[test]
    fn mentions_edge_source_is_decimal_memory() {
        let mut mem = [0u8; 16];
        mem[15] = 7;
        let ent = [0x11u8; 16];
        let e = GraphEdgeDto::from(GraphEdge {
            from_id: mem,
            to_id: ent,
            kind: GraphEdgeKindWire::Mentions,
            label: String::new(),
            statement: None,
            relation: None,
            polarity: None,
            modality: None,
            recurrence: None,
        });
        assert_eq!(e.kind, "mentions");
        assert_eq!(e.from_id, "7"); // memory → decimal
        assert!(e.to_id.contains('-')); // entity → uuid
    }

    #[test]
    fn relation_edge_both_ends_uuid() {
        use brain_db_sdk::wire::types::{RelationEvidence, RelationIdentity};

        let a = [0x01u8; 16];
        let b = [0x02u8; 16];
        let e = GraphEdgeDto::from(GraphEdge {
            from_id: a,
            to_id: b,
            kind: GraphEdgeKindWire::Relation,
            label: "test:assigned_to".into(),
            statement: None,
            relation: Some(RelationIdentity {
                relation_id: [0x03; 16],
                relation_type: "test:assigned_to".into(),
                open_label: None,
                symmetric: true,
                evidence: RelationEvidence {
                    count: 2,
                    sources: Vec::new(),
                    assertion_times: Vec::new(),
                },
            }),
            polarity: Some(Polarity::Positive),
            modality: Some(Modality::Actual),
            recurrence: Some(Recurrence::Single),
        });
        assert_eq!(e.kind, "relation");
        assert!(e.from_id.contains('-') && e.to_id.contains('-'));
        let json = serde_json::to_value(&e).unwrap();
        assert_eq!(json["symmetric"], true);
        assert_eq!(json["evidence"]["count"], 2);
        assert_eq!(json["evidence"]["assertion_times"], serde_json::json!([]));
        assert!(json["open_label"].is_null());
    }
}
