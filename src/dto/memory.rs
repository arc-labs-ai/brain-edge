//! Memory verbs: encode / recall / forget.

// The DTOs below mirror the HTTP contract one-for-one: the JSON field names are
// the API, and `tools/http_manifest.py` emits every one of them — with its type
// and serde attributes — into `contract/http-routes.json`, which the three SDK
// clients are checked against. A doc comment on each of ~312 fields would
// restate the field name; the ones that carry meaning beyond their name have
// one written below.
#![allow(missing_docs)]

use brain_db_sdk::wire::types::{
    AnswerShapeWire, EdgeDirectionWire, EncodeGraphEdge, EncodeGraphNode, EncodeResponse,
    EncodeStageArtifact, EncodeStageGraph, EncodeStageKeywordField, EncodeStageRecord,
    EncodeVectorDirectRequest, ForgetResponse, MaterializeProceduralRequest,
    MaterializeProceduralResponse, MemoryEdgeWire, MemoryInspectResponse, MemoryKindWire,
    MemoryListDirWire, MemoryListItem, MemoryListRequest, MemoryListSortWire,
    MemoryListTimeAxisWire, MemoryResult, RecallResponseFrame as RecallResponseFrameWire,
    WireMemoryId,
};
use brain_db_sdk::wire::types::{
    EnrichedEntity as WireEnrichedEntity, EnrichedRelation as WireEnrichedRelation,
    EnrichedStatement as WireEnrichedStatement, GraphEnrichment as WireGraphEnrichment,
};
use serde::{Deserialize, Serialize};

use super::{hex_decode, hex_encode, parse_memory_id, uuid_string};

/// `POST /v1/memories` body.
#[derive(Debug, Deserialize)]
pub struct EncodeBody {
    /// The text to remember.
    pub text: String,
    /// Optional session id.
    #[serde(default)]
    pub session: Option<u64>,
    /// Optional event time, unix nanoseconds.
    ///
    /// Spelled with its unit, like every other temporal field on this surface
    /// and like the read side of this same value
    /// (`MemoryListItemDto.occurred_at_unix_nanos`).
    #[serde(default)]
    pub occurred_at_unix_nanos: Option<u64>,
    //
    // NOT IMPLEMENTED ON THIS ROUTE: `wait` / `WaitMode::Derived`.
    //
    // A Brain write has two halves. The synchronous half is durable the moment
    // it acks — that is what `POST /v1/memories` returns. It covers the
    // embedding and the HNSW insert, so the memory is in the vector index
    // before the ack. The asynchronous half is where the lexical index entry,
    // the HyPE questions and the knowledge-graph extraction happen, and it
    // runs afterwards, taking seconds because it involves provider round
    // trips. A write to a space created with `SPACE_CREATE` runs extraction
    // only: HyPE is not part of it, and only the extractor is pending.
    //
    // The wire protocol lets a caller wait for the second half
    // (`WaitMode::Derived`), which is what makes read-your-writes possible and
    // what populates `EncodeResponse.trace`. This route does not expose it, so
    // over HTTP every write is ack-only. Two consequences a caller will meet:
    //
    //   * RECALL right after an encode may not return the memory yet, though
    //     the semantic retriever already holds it: the vector index is
    //     populated before the ack, but the lexical index entry is
    //     group-committed about a second later. RECALL fuses the two lanes, so
    //     until the lexical entry lands a fresh memory scores on one lane
    //     only and can rank below a small `max_results` window. Poll, rather
    //     than assuming the write was lost.
    //   * The write trace is never returned here, because it only exists on a
    //     derived write.
    //
    // Left unimplemented deliberately rather than overlooked. The edge pools
    // connections, and a derived write holds one for the whole provider round
    // trip, so exposing it needs a decision about what that does to pool
    // occupancy and to the request timeout — not just a field. The wire client
    // (`brain_db_sdk::BrainClient`) has it today for callers who need it.
}

/// `POST /v1/memories` response.
#[derive(Debug, Serialize)]
pub struct EncodeResponseDto {
    pub memory_id: String,
    pub was_deduplicated: bool,
    pub salience: f32,
    pub kind: u8,
    pub created_at_unix_nanos: u64,
    pub auto_edges_added: u32,
}

impl From<EncodeResponse> for EncodeResponseDto {
    fn from(r: EncodeResponse) -> Self {
        Self {
            memory_id: r.memory_id.to_string(),
            was_deduplicated: r.was_deduplicated,
            salience: r.salience,
            kind: r.kind as u8,
            created_at_unix_nanos: r.created_at_unix_nanos,
            auto_edges_added: r.auto_edges_added,
        }
    }
}

/// `POST /v1/recall` body.
#[derive(Debug, Deserialize)]
pub struct RecallBody {
    /// The cue to recall against.
    pub query: String,
    #[serde(default)]
    pub max_results: Option<u32>,
    #[serde(default)]
    pub subject: Option<String>,
    /// Read scope: `"space"` (default — the caller's own space) or
    /// `"namespace"` (every space in the caller's namespace, fanned out across
    /// shards and merged). Case-insensitive; anything else is rejected.
    #[serde(default)]
    pub scope: Option<String>,
    /// Ask for Brain's read-pipeline trace alongside the hits: which
    /// retrievers ran, what each contributed, how the filter chain narrowed
    /// the candidates, and where the latency went.
    ///
    /// Off by default and free when off — the server only builds the trace
    /// when the request asks for it. All three SDKs have exposed this
    /// parameter since they were written; the edge never read it, so it was
    /// serialized, ignored, and the `trace` field came back null every time.
    ///
    /// It is a large response, and the size does NOT follow `max_results`:
    /// the trace reports every candidate each retriever lane considered, so it
    /// grows with the space being searched. A three-hit recall over ~700
    /// memories measures ~121 KB, nearly all of it per-lane candidate lists.
    /// Fine for debugging one bad answer; not something to leave on.
    #[serde(default)]
    pub include_trace: Option<bool>,
    /// Ask for each hit's typed-graph enrichment: the entities, statements
    /// and relations the extractor attached to that memory — what a recalled
    /// memory is connected to.
    ///
    /// Off by default and free when off; the engine walks the graph only when
    /// the request asks. Costs a handful of point reads per hit, capped by the
    /// engine at 16 entities, 5 statements and 5 relations per memory.
    #[serde(default)]
    pub include_graph: Option<bool>,
}

/// One recalled memory in the response.
///
/// Hits keep the order Brain ranked them in. That order follows `fused_score`
/// descending, with three exceptions Brain applies after fusion: when the
/// reranker ran, a hit's place is a blend of its normalized `fused_score` and
/// `rerank_score`; a list-intent query's diversity pass moves near-duplicates
/// down; and graph-only hits off the query's topic go behind every other hit.
/// `similarity_score` never decides the order.
#[derive(Debug, Serialize)]
pub struct MemoryHit {
    pub memory_id: String,
    pub text: String,
    /// Cosine similarity between the query and this memory from the semantic
    /// retriever lane only. `0` when the hit was found only by another lane
    /// (lexical or graph), so it is not the ranking score and does not
    /// descend down the list.
    pub similarity_score: f32,
    /// Reciprocal-rank fusion of every retriever lane that found this hit:
    /// the primary ranking score, higher first. An unbounded sum, not a
    /// probability: it grows with the number of lanes that agree. Always
    /// present.
    pub fused_score: f32,
    /// The cross-encoder reranker's raw score for this hit. `null` when the
    /// reranker did not score it: the reranker did not run for this recall,
    /// the hit was outside its window, or it is a write not yet committed.
    pub rerank_score: Option<f32>,
    pub confidence: f32,
    pub salience: f32,
    pub kind: u8,
    pub created_at_unix_nanos: u64,
    /// What this memory is connected to, when the request set
    /// `include_graph`. Omitted entirely otherwise, so a caller that did not
    /// ask sees exactly the response it always saw.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub graph: Option<RecallGraphDto>,
}

impl From<MemoryResult> for MemoryHit {
    fn from(m: MemoryResult) -> Self {
        Self {
            memory_id: m.memory_id.to_string(),
            text: m.text,
            similarity_score: m.similarity_score,
            fused_score: m.fused_score,
            rerank_score: m.rerank_score,
            confidence: m.confidence,
            salience: m.salience,
            kind: m.kind as u8,
            created_at_unix_nanos: m.created_at_unix_nanos,
            graph: m.graph.map(RecallGraphDto::from),
        }
    }
}

/// One hit's typed-graph enrichment.
///
/// Flat lists rather than the node/edge shape `artifact.graph` uses on
/// `/v1/memories/{id}/inspect`. The two are different objects: that one is
/// what the extractor built at write time, this is what the recalled memory
/// is connected to now — a wider set, including typed relations incident to
/// entities the memory merely mentions.
#[derive(Debug, Serialize)]
pub struct RecallGraphDto {
    pub entities: Vec<RecallEntityDto>,
    pub statements: Vec<RecallStatementDto>,
    pub relations: Vec<RecallRelationDto>,
}

impl From<WireGraphEnrichment> for RecallGraphDto {
    fn from(g: WireGraphEnrichment) -> Self {
        Self {
            entities: g.entities.into_iter().map(RecallEntityDto::from).collect(),
            statements: g
                .statements
                .into_iter()
                .map(RecallStatementDto::from)
                .collect(),
            relations: g
                .relations
                .into_iter()
                .map(RecallRelationDto::from)
                .collect(),
        }
    }
}

/// A resolved entity the memory mentions.
#[derive(Debug, Serialize)]
pub struct RecallEntityDto {
    /// Lowercase hex, like every other 16-byte id this API returns.
    pub id: String,
    /// The entity's display name, or `null` when no readable spelling is
    /// left — every subject who named it has been erased. The hit is still a
    /// hit and the entity is still identified, by `id` and `type_qname`.
    /// Always present as a key; never `""`.
    pub name: Option<String>,
    /// `"<namespace>:<Name>"` — `brain:Person` for a built-in, the tenant's
    /// own namespace for a type it declared.
    pub type_qname: String,
}

impl From<WireEnrichedEntity> for RecallEntityDto {
    fn from(e: WireEnrichedEntity) -> Self {
        Self {
            id: hex_encode(&e.id),
            name: e.name,
            type_qname: e.type_qname,
        }
    }
}

/// A typed claim this memory is evidence for.
#[derive(Debug, Serialize)]
pub struct RecallStatementDto {
    pub id: String,
    /// The subject's display name, or `null` when every subject who named
    /// that entity has been erased. The claim still holds; only the label is
    /// gone.
    pub subject_name: Option<String>,
    pub predicate: String,
    /// The object rendered for display, or `null`. A literal always carries
    /// its text, so `null` here means the object IS an entity whose every
    /// naming subject has been erased — pair it with `object_entity_id` to
    /// tell that case from a literal.
    pub object_label: Option<String>,
    /// The object's entity id when the object is an entity; absent for a
    /// literal. `object_label` stringifies both, so a consumer guessing by
    /// name is wrong whenever a literal's text equals an entity's name.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub object_entity_id: Option<String>,
    pub confidence: f32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub event_at_unix_nanos: Option<u64>,
}

impl From<WireEnrichedStatement> for RecallStatementDto {
    fn from(s: WireEnrichedStatement) -> Self {
        Self {
            id: hex_encode(&s.id),
            subject_name: s.subject_name,
            predicate: s.predicate,
            object_label: s.object_label,
            object_entity_id: s.object_entity_id.as_ref().map(|b| hex_encode(b)),
            confidence: s.confidence,
            event_at_unix_nanos: s.event_at_unix_nanos,
        }
    }
}

/// A typed edge between two entities around this memory.
#[derive(Debug, Serialize)]
pub struct RecallRelationDto {
    /// The source endpoint's display name, or `null` when every subject who
    /// named that entity has been erased. The edge is still real.
    pub from_name: Option<String>,
    pub predicate: String,
    /// The target endpoint's display name, or `null`, for the same reason.
    pub to_name: Option<String>,
}

impl From<WireEnrichedRelation> for RecallRelationDto {
    fn from(r: WireEnrichedRelation) -> Self {
        Self {
            from_name: r.from_name,
            predicate: r.predicate,
            to_name: r.to_name,
        }
    }
}

/// `POST /v1/recall` response.
#[derive(Debug, Serialize)]
pub struct RecallResponseDto {
    /// The shape of the answer: `singular`, `set`, `contested`, `scalar`,
    /// `empty`, `passages`, or `unknown` from a server this build cannot
    /// name.
    ///
    /// **On this route it is always `passages`**, and that is a property of
    /// the request, not of the data. A claim shape is reachable only when the
    /// caller declares the `(subject, predicate)` cell the question is about;
    /// this body has no way to declare one, so the engine reports the only
    /// honest shape for a question it could not locate. `empty` in
    /// particular can never appear here: it means a cell was read and held no
    /// claim in force, which is a different answer from `passages` with no
    /// memories — that one is a question the engine could not place.
    ///
    /// Replaces `answer_kind`, which reported `single`/`many`/`none`. That
    /// distinction was the size of the returned set, and nothing on the wire
    /// carries it any more.
    pub shape: &'static str,
    /// Whether every memory the answer rests on is in `memories`.
    ///
    /// False means *this is the answer and I could not show you all of it*:
    /// a filter, the result bound, the token budget or a declining retriever
    /// lane removed evidence. For a `passages` answer the returned set IS
    /// the evidence, so any drop makes it false — most often because
    /// `max_results` cut a longer list. It never changes the shape.
    pub evidence_complete: bool,
    pub memories: Vec<MemoryHit>,
    /// The read-pipeline trace, as a JSON **string**, when `include_trace`
    /// asked for one. Omitted entirely otherwise, so a caller that did not ask
    /// sees the response it always saw.
    ///
    /// A string rather than a nested object, and that is the contract, not an
    /// implementation detail: the trace carries 128-bit memory ids, and a
    /// JSON number cannot hold one — `JSON.parse` in a browser would round it
    /// and hand back a different id. Every id this API returns is a decimal
    /// string for the same reason; embedding the trace as a string keeps the
    /// ids inside it out of a number type on the way through.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trace: Option<String>,
}

impl RecallResponseDto {
    /// Serialize the trace off the frames, without consuming them.
    ///
    /// The server puts the trace on the final frame only. Pulled out so the
    /// blob is produced at most once per recall even when both the caller and
    /// the deployment's metering sink want it.
    #[must_use]
    pub fn serialize_trace(frames: &[RecallResponseFrameWire]) -> Option<String> {
        frames.iter().rev().find_map(|f| f.trace.as_ref()).map(|t| {
            // A trace that will not serialize is not worth failing the recall
            // over — the hits are the answer, the trace is diagnostics. Report
            // it in place of the trace instead.
            serde_json::to_string(t)
                .unwrap_or_else(|e| format!("{{\"error\":\"trace could not be serialized: {e}\"}}"))
        })
    }

    /// Build from the streamed frames, with an already-serialized trace or
    /// none.
    ///
    /// Frames rather than the SDK's aggregating `recall()` because the server
    /// puts the trace on the final frame only, and the aggregate keeps the
    /// memories and drops the frames it read them from.
    ///
    /// `None` is what the caller gets when the trace was fetched only because
    /// the metering sink wanted the signals derived from it: those are read
    /// off the frames beforehand, and the blob is diagnostics this client did
    /// not ask for.
    #[must_use]
    pub fn from_frames_with_trace(
        frames: Vec<RecallResponseFrameWire>,
        trace: Option<String>,
    ) -> Self {
        // The shape and the evidence verdict are decided by a cell-index
        // lookup before retrieval runs, so every frame of one recall carries
        // them identically and the last one speaks for all of them. A recall
        // that streamed no frame at all answered nothing, which is a
        // `passages` answer with no memories — never `empty`, which would
        // claim a cell was read.
        let shape = frames.last().map_or(AnswerShapeWire::Passages, |f| f.shape);
        let evidence_complete = frames.last().is_some_and(|f| f.evidence_complete);
        let memories = frames.into_iter().flat_map(|f| f.memories).collect();
        Self::build(shape, evidence_complete, memories, trace)
    }

    fn build(
        shape: AnswerShapeWire,
        evidence_complete: bool,
        memories: Vec<MemoryResult>,
        trace: Option<String>,
    ) -> Self {
        Self {
            shape: answer_shape_str(shape),
            evidence_complete,
            memories: memories.into_iter().map(MemoryHit::from).collect(),
            trace,
        }
    }
}

/// The JSON spelling of an answer shape.
///
/// A name rather than the wire's integer: the number is a protocol detail and
/// a reader of this API should not have to hold the table. `unknown` is a
/// shape a newer server named and this build cannot — it is not evidence of
/// any known shape, and in particular must not be read as `passages`.
fn answer_shape_str(shape: AnswerShapeWire) -> &'static str {
    match shape {
        AnswerShapeWire::Singular => "singular",
        AnswerShapeWire::Set => "set",
        AnswerShapeWire::Contested => "contested",
        AnswerShapeWire::Scalar => "scalar",
        AnswerShapeWire::Empty => "empty",
        AnswerShapeWire::Passages => "passages",
        AnswerShapeWire::Unknown => "unknown",
    }
}

/// `DELETE /v1/memories` body.
#[derive(Debug, Deserialize)]
pub struct ForgetBody {
    /// Decimal string of the 128-bit memory id.
    pub memory_id: String,
    #[serde(default)]
    pub hard: bool,
}

impl ForgetBody {
    /// Parse the decimal id string to a wire id.
    pub fn parse_id(&self) -> Result<WireMemoryId, String> {
        parse_memory_id(&self.memory_id)
    }
}

/// `DELETE /v1/memories` response.
#[derive(Debug, Serialize)]
pub struct ForgetResponseDto {
    pub memory_id: String,
    pub was_already_forgotten: bool,
    pub edges_removed: u32,
}

impl From<ForgetResponse> for ForgetResponseDto {
    fn from(r: ForgetResponse) -> Self {
        Self {
            memory_id: r.memory_id.to_string(),
            was_already_forgotten: r.was_already_forgotten,
            edges_removed: r.edges_removed,
        }
    }
}

// ---- memory list (GET /v1/memories) --------------------------------------

/// Default and max page size for `GET /v1/memories`.
const LIST_DEFAULT_LIMIT: u32 = 50;
const LIST_MAX_LIMIT: u32 = 100;

/// `GET /v1/memories` query parameters — a non-ranked, paginated enumeration
/// of the caller's memories. Only the server-backed `created_at` axis is
/// exposed; ranking/filtering beyond direction + tombstone state is left to
/// RECALL and future filters.
#[derive(Debug, Deserialize)]
pub struct MemoryListQuery {
    /// Page size, clamped to `1..=100` (default 50).
    #[serde(default)]
    pub limit: Option<u32>,
    /// Opaque keyset cursor (hex) from a previous page's `next_cursor`.
    #[serde(default)]
    pub cursor: Option<String>,
    /// `desc` (default, newest first) or `asc`.
    #[serde(default)]
    pub dir: Option<String>,
    /// Include tombstoned memories (default false).
    #[serde(default)]
    pub include_tombstoned: Option<bool>,
}

impl MemoryListQuery {
    /// Build the wire request. Fails on a malformed cursor or `dir`.
    pub fn to_request(&self) -> Result<MemoryListRequest, String> {
        let limit = super::bounded("limit", self.limit, LIST_DEFAULT_LIMIT, LIST_MAX_LIMIT)?;
        let dir = match self.dir.as_deref().map(str::trim) {
            None | Some("" | "desc") => MemoryListDirWire::Desc,
            Some("asc") => MemoryListDirWire::Asc,
            Some(other) => return Err(format!("dir must be asc|desc, got `{other}`")),
        };
        let cursor = match &self.cursor {
            Some(c) if !c.is_empty() => hex_decode(c)?,
            _ => Vec::new(),
        };
        Ok(MemoryListRequest {
            sort: MemoryListSortWire::Created,
            dir,
            limit,
            cursor,
            kinds: Vec::new(),
            include_tombstoned: self.include_tombstoned.unwrap_or(false),
            time_axis: MemoryListTimeAxisWire::Created,
            from_unix_nanos: 0,
            to_unix_nanos: 0,
            salience_min: 0.0,
            salience_max: 1.0,
            text_contains: String::new(),
            act_as: None,
        })
    }
}

/// One memory in a `GET /v1/memories` page. Carries the enumeration fields
/// plus typed-graph handle counts so a UI row can show link counts without a
/// second call.
#[derive(Debug, Serialize)]
pub struct MemoryListItemDto {
    /// 128-bit memory id, decimal string.
    pub memory_id: String,
    pub text: String,
    /// 0 = Episodic, 1 = Semantic, 2 = Consolidated.
    pub kind: u8,
    /// 0 = active, 1 = tombstoned.
    pub state: u8,
    pub created_at_unix_nanos: u64,
    pub occurred_at_unix_nanos: u64,
    pub last_accessed_at_unix_nanos: u64,
    pub salience: f32,
    pub access_count: u32,
    pub statement_count: u32,
    pub entity_count: u32,
    pub relation_count: u32,
}

impl From<MemoryListItem> for MemoryListItemDto {
    fn from(m: MemoryListItem) -> Self {
        Self {
            memory_id: m.memory_id.to_string(),
            text: m.text,
            kind: m.kind,
            state: m.state,
            created_at_unix_nanos: m.created_at_unix_nanos,
            occurred_at_unix_nanos: m.occurred_at_unix_nanos,
            last_accessed_at_unix_nanos: m.last_accessed_at_unix_nanos,
            salience: m.salience,
            access_count: m.access_count,
            statement_count: m.statement_count,
            entity_count: m.entity_count,
            relation_count: m.relation_count,
        }
    }
}

/// `GET /v1/memories` response: a page of items plus the resume cursor.
/// `next_cursor` is omitted when the enumeration is exhausted.
#[derive(Debug, Serialize)]
pub struct MemoryListPageDto {
    pub items: Vec<MemoryListItemDto>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
}

impl MemoryListPageDto {
    /// Assemble from the streamed frames: flatten items, carry the tail
    /// frame's cursor (hex, or omitted when empty).
    pub fn from_frames(frames: Vec<brain_db_sdk::wire::types::MemoryListResponseFrame>) -> Self {
        let next = frames
            .last()
            .map(|f| f.next_cursor.clone())
            .filter(|c| !c.is_empty())
            .map(|c| hex_encode(&c));
        let items = frames
            .into_iter()
            .flat_map(|f| f.items)
            .map(MemoryListItemDto::from)
            .collect();
        Self {
            items,
            next_cursor: next,
        }
    }
}

// ---- memory inspect (GET /v1/memories/{id}/inspect) ----------------------

/// `GET /v1/memories/{id}/inspect` response — one memory's durable
/// write-artifact bundle in a friendly, per-stage shape: what each write
/// stage produced (embedding vector, stored record, analyzed keyword terms,
/// write-time HyPE questions, extracted knowledge graph) plus the memory text.
/// A stage that did not run leaves its field empty; a memory in a space
/// created with `SPACE_CREATE` has no HyPE questions.
///
/// An absent memory is a `404`, the same as every other single-resource read
/// on this edge (`/v1/entities/{id}`, `/v1/statements/{id}`,
/// `/v1/relations/{id}`). No special handling here produces that: Brain
/// answers `MemoryNotFound` in the `NotFound` category and
/// [`crate::error::ApiError::from_brain`] maps the category, exactly as it does for the
/// siblings.
///
/// An existing memory whose artifact bundle has not been written yet is a
/// different case and still a `200`: the memory is there, with an empty
/// `artifact`.
#[derive(Debug, Serialize)]
pub struct MemoryInspectDto {
    /// Decimal string of the 128-bit memory id (matches `/v1/memories`).
    pub memory_id: String,
    pub text: String,
    pub artifact: StageArtifactDto,
    /// Memory↔memory edges anchored at this memory, both directions.
    ///
    /// This is the read side of `POST /v1/links`. `artifact.graph` is a
    /// different thing — the extractor's write-time knowledge graph — and an
    /// edge asserted with `/v1/links` never appears there, which left linking
    /// write-only over HTTP.
    pub edges: Vec<MemoryEdgeDto>,
    /// How many memory↔memory edges are anchored at this memory in total,
    /// counted before the engine's per-direction cap. This is the number to
    /// show a caller who asked how connected a memory is; `edges.len()` is
    /// only how much of the set this response carried.
    /// `None` means the server did not report a total; it is distinct from a
    /// reported total of zero.
    pub edge_total_count: Option<u32>,
    /// True when `edges` is a capped view of the set rather than the whole of
    /// it. The engine answers inspect with a bounded view because it is a
    /// single-shot diagnostic; a caller that needs the full enumeration reads
    /// it from `GET /v1/graph`, which paginates. Without this flag a capped
    /// view is indistinguishable from a complete one.
    pub edges_truncated: bool,
}

/// One memory↔memory edge.
///
/// `peer` is a decimal string like `memory_id`, so it can be fed straight
/// back into `/v1/memories/{id}` or `/v1/links` without conversion.
#[derive(Debug, Serialize)]
pub struct MemoryEdgeDto {
    /// Snake-case kind name — the same vocabulary `POST /v1/links` accepts.
    pub kind: &'static str,
    /// `outgoing` = this memory is the edge's source.
    pub direction: &'static str,
    /// Decimal string of the memory at the other end.
    pub peer: String,
    pub weight: f32,
    pub created_at_unix_nanos: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub annotation: Option<String>,
}

impl From<MemoryEdgeWire> for MemoryEdgeDto {
    fn from(e: MemoryEdgeWire) -> Self {
        Self {
            kind: super::graph::edge_kind_str(e.kind),
            direction: match e.direction {
                EdgeDirectionWire::Outgoing => "outgoing",
                EdgeDirectionWire::Incoming => "incoming",
                // A newer server's direction is not evidence of either
                // direction, just as it is not evidence of no edge.
                EdgeDirectionWire::Unknown => "unknown",
            },
            peer: e.peer.to_string(),
            weight: e.weight,
            created_at_unix_nanos: e.created_at_unix_nanos,
            annotation: e.annotation,
        }
    }
}

impl From<MemoryInspectResponse> for MemoryInspectDto {
    fn from(r: MemoryInspectResponse) -> Self {
        // The engine's own verdict on completeness, which also catches an
        // engine that reports a total without the flag.
        let edges_truncated = !r.edges_are_complete();
        // A total below the number of edges actually carried cannot be true,
        // so the count of what arrived is the floor.
        let carried = u32::try_from(r.edges.len()).unwrap_or(u32::MAX);
        Self {
            memory_id: r.memory_id.to_string(),
            text: r.text,
            artifact: StageArtifactDto::from(r.artifact),
            edge_total_count: r.edge_total_count.map(|total| total.max(carried)),
            edges: r.edges.into_iter().map(MemoryEdgeDto::from).collect(),
            edges_truncated,
        }
    }
}

/// The per-stage output bag. Every field is optional; a stage that produced
/// nothing leaves its field empty/null.
#[derive(Debug, Serialize)]
pub struct StageArtifactDto {
    /// The embedding vector the `embed` stage produced.
    pub vector: Vec<f32>,
    /// The metadata row the `persist` stage committed.
    pub record: Option<StageRecordDto>,
    /// Hypothetical questions the write-time HyPE step generated. Empty when
    /// HyPE did not run, which is always the case in a created space.
    pub hype_questions: Vec<String>,
    /// Analyzed keyword terms per text-index field.
    pub keyword_fields: Vec<StageKeywordFieldDto>,
    /// The knowledge graph the extractor produced.
    pub graph: Option<StageGraphDto>,
}

impl From<EncodeStageArtifact> for StageArtifactDto {
    fn from(a: EncodeStageArtifact) -> Self {
        Self {
            vector: a.vector,
            record: a.record.map(StageRecordDto::from),
            hype_questions: a.hype_questions,
            keyword_fields: a
                .keyword_fields
                .into_iter()
                .map(StageKeywordFieldDto::from)
                .collect(),
            graph: a.graph.map(StageGraphDto::from),
        }
    }
}

/// The stored metadata row a `persist` stage wrote.
#[derive(Debug, Serialize)]
pub struct StageRecordDto {
    pub memory_id: String,
    pub kind: u8,
    pub salience: f32,
    pub created_at_unix_nanos: u64,
    pub occurred_at_unix_nanos: u64,
    pub vector_dim: u32,
    pub text_len: u32,
    pub lsn: u64,
}

impl From<EncodeStageRecord> for StageRecordDto {
    fn from(r: EncodeStageRecord) -> Self {
        Self {
            memory_id: r.memory_id.to_string(),
            kind: r.kind,
            salience: r.salience,
            created_at_unix_nanos: r.created_at_unix_nanos,
            occurred_at_unix_nanos: r.occurred_at_unix_nanos,
            vector_dim: r.vector_dim,
            text_len: r.text_len,
            lsn: r.lsn,
        }
    }
}

/// One text-index field and the analyzed terms it will match on.
#[derive(Debug, Serialize)]
pub struct StageKeywordFieldDto {
    pub field: String,
    pub terms: Vec<String>,
}

impl From<EncodeStageKeywordField> for StageKeywordFieldDto {
    fn from(k: EncodeStageKeywordField) -> Self {
        Self {
            field: k.field,
            terms: k.terms,
        }
    }
}

/// The knowledge graph an ENCODE produced — nodes + directed edges.
#[derive(Debug, Serialize)]
pub struct StageGraphDto {
    pub nodes: Vec<StageGraphNodeDto>,
    pub edges: Vec<StageGraphEdgeDto>,
}

impl From<EncodeStageGraph> for StageGraphDto {
    fn from(g: EncodeStageGraph) -> Self {
        Self {
            nodes: g.nodes.into_iter().map(StageGraphNodeDto::from).collect(),
            edges: g.edges.into_iter().map(StageGraphEdgeDto::from).collect(),
        }
    }
}

#[derive(Debug, Serialize)]
pub struct StageGraphNodeDto {
    /// Hex of the 16-byte node id.
    pub id: String,
    /// The node's display name, or `null` when every subject who named it
    /// has been erased. The node is still addressable by `id` and still
    /// carries its edges.
    pub name: Option<String>,
    pub kind: String,
    pub type_qname: String,
}

impl From<EncodeGraphNode> for StageGraphNodeDto {
    fn from(n: EncodeGraphNode) -> Self {
        Self {
            id: hex_encode(&n.id),
            name: n.name,
            kind: n.kind,
            type_qname: n.type_qname,
        }
    }
}

#[derive(Debug, Serialize)]
pub struct StageGraphEdgeDto {
    /// Hex of the 16-byte source node id.
    pub source: String,
    /// Hex of the 16-byte target node id.
    pub target: String,
    pub predicate: String,
    pub kind: String,
    pub confidence: f32,
    /// When the EVENT this edge records happened, in unix nanos —
    /// denormalised from the backing statement. Omitted for an undated
    /// statement and for every non-statement edge kind.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub event_at_unix_nanos: Option<u64>,
}

impl From<EncodeGraphEdge> for StageGraphEdgeDto {
    fn from(e: EncodeGraphEdge) -> Self {
        Self {
            source: hex_encode(&e.source),
            target: hex_encode(&e.target),
            predicate: e.predicate,
            kind: e.kind,
            confidence: e.confidence,
            event_at_unix_nanos: e.event_at_unix_nanos,
        }
    }
}

#[cfg(test)]
mod memory_tests {
    use super::*;
    use brain_db_sdk::wire::types::{
        AnswerShapeWire, EdgeKindWire, EncodeGraphEdge, EncodeGraphNode, EncodeResponse,
        EncodeStageArtifact, EncodeStageGraph, EncodeStageKeywordField, EncodeStageRecord,
        ForgetResponse, MemoryInspectResponse, MemoryKindWire, MemoryListItem,
        MemoryListResponseFrame, MemoryResult,
    };

    fn recall_frame(
        shape: AnswerShapeWire,
        evidence_complete: bool,
        memories: Vec<MemoryResult>,
    ) -> brain_db_sdk::wire::types::RecallResponseFrame {
        brain_db_sdk::wire::types::RecallResponseFrame {
            shape,
            shape_disposition: brain_db_sdk::wire::types::ShapeDispositionWire::NotDeclared,
            empty_reason: None,
            emptied_by_state: None,
            cell: None,
            claims: Vec::new(),
            claims_next_cursor: Vec::new(),
            evidence_complete,
            cumulative_count: u32::try_from(memories.len()).unwrap_or(u32::MAX),
            memories,
            is_final: true,
            estimated_remaining: Some(0),
            trace: None,
        }
    }

    fn sample_result(tag: u8, text: &str) -> MemoryResult {
        MemoryResult {
            memory_id: u128::from(tag),
            text: text.into(),
            similarity_score: 0.9,
            confidence: 0.8,
            salience: 0.5,
            kind: MemoryKindWire::Semantic,
            space_id: [tag; 16],
            session_id: 0,
            created_at_unix_nanos: 1,
            last_accessed_at_unix_nanos: 1,
            edges: None,
            contributing_retrievers: vec![],
            fused_score: 0.7,
            rerank_score: None,
            salience_initial: 0.5,
            access_count: 0,
            lsn: 1,
            flags: 0,
            consolidated_at_unix_nanos: None,
            occurred_at_unix_nanos: None,
            edges_out_count: 0,
            edges_in_count: 0,
            graph: None,
        }
    }

    #[test]
    fn list_query_refuses_a_bad_limit_or_dir_and_defaults_the_rest() {
        // An out-of-range limit is refused, not adjusted — the same answer
        // Brain gives, and consistent with `dir`, which was always rejected.
        for bad in [0, LIST_MAX_LIMIT + 1, 9999] {
            let err = MemoryListQuery {
                limit: Some(bad),
                cursor: None,
                dir: None,
                include_tombstoned: None,
            }
            .to_request()
            .expect_err("an out-of-range limit must be refused");
            assert!(err.contains("limit"), "limit {bad} gave {err}");
        }
        let over = MemoryListQuery {
            limit: Some(LIST_MAX_LIMIT),
            cursor: None,
            dir: None,
            include_tombstoned: None,
        };
        let req = over.to_request().unwrap();
        assert_eq!(req.limit, LIST_MAX_LIMIT);
        assert!(matches!(req.dir, MemoryListDirWire::Desc)); // default
        assert_eq!(req.cursor, [] as [u8; 0]);
        assert!(!req.include_tombstoned);

        let asc = MemoryListQuery {
            limit: None,
            cursor: Some("2a00ff".into()),
            dir: Some(" asc ".into()),
            include_tombstoned: Some(true),
        }
        .to_request()
        .unwrap();
        assert_eq!(asc.limit, LIST_DEFAULT_LIMIT);
        assert!(matches!(asc.dir, MemoryListDirWire::Asc));
        assert_eq!(asc.cursor, vec![0x2a, 0x00, 0xff]); // hex-decoded
        assert!(asc.include_tombstoned);

        assert!(
            MemoryListQuery {
                limit: None,
                cursor: None,
                dir: Some("sideways".into()),
                include_tombstoned: None,
            }
            .to_request()
            .is_err()
        );
        // A malformed cursor is rejected too.
        assert!(
            MemoryListQuery {
                limit: None,
                cursor: Some("zz".into()),
                dir: None,
                include_tombstoned: None,
            }
            .to_request()
            .is_err()
        );
    }

    #[test]
    fn forget_body_parses_decimal_id_and_rejects_junk() {
        let ok = ForgetBody {
            memory_id: "42".into(),
            hard: true,
        };
        assert_eq!(ok.parse_id().unwrap(), 42u128);
        assert!(
            ForgetBody {
                memory_id: "not-a-number".into(),
                hard: false,
            }
            .parse_id()
            .is_err()
        );
    }

    #[test]
    fn encode_response_maps_every_field_and_kind_byte() {
        let resp = EncodeResponse {
            memory_id: 7,
            was_deduplicated: true,
            salience: 0.42,
            auto_edges_added: 3,
            lsn: 99,
            space_id: [0xAB; 16],
            session_id: 5,
            kind: MemoryKindWire::Consolidated,
            created_at_unix_nanos: 1_700_000_000,
            edges_out_count: 0,
            embedding_model_fp: [0; 16],
            pending_stages: vec![],
            has_active_schema: true,
            trace: None,
        };
        let dto = EncodeResponseDto::from(resp);
        assert_eq!(dto.memory_id, "7"); // 128-bit id -> decimal string
        assert!(dto.was_deduplicated);
        assert_eq!(dto.salience.to_bits(), 0.42f32.to_bits());
        assert_eq!(dto.kind, 2); // Consolidated
        assert_eq!(dto.created_at_unix_nanos, 1_700_000_000);
        assert_eq!(dto.auto_edges_added, 3);
    }

    /// Every shape gets a name of its own. `unknown` is the one that matters:
    /// a shape a newer server named must not collapse into `passages`, which
    /// would report a question the engine could not place when in fact it
    /// answered one this build cannot read.
    #[test]
    fn every_answer_shape_has_its_own_json_name() {
        let cases = [
            (AnswerShapeWire::Singular, "singular"),
            (AnswerShapeWire::Set, "set"),
            (AnswerShapeWire::Contested, "contested"),
            (AnswerShapeWire::Scalar, "scalar"),
            (AnswerShapeWire::Empty, "empty"),
            (AnswerShapeWire::Passages, "passages"),
            (AnswerShapeWire::Unknown, "unknown"),
        ];
        for (shape, expected) in cases {
            let dto = RecallResponseDto::from_frames_with_trace(
                vec![recall_frame(shape, true, vec![sample_result(0xAA, "hit")])],
                None,
            );
            assert_eq!(dto.shape, expected);
            assert_eq!(dto.memories.len(), 1);
            assert_eq!(dto.memories[0].memory_id, "170"); // 0xAA decimal
            assert_eq!(dto.memories[0].text, "hit");
            assert_eq!(dto.memories[0].kind, 1); // Semantic
        }
    }

    /// The answer header is decided before retrieval runs, so every frame
    /// carries it identically and the final one speaks for the recall. An
    /// incomplete verdict must survive the fold: it is the engine saying
    /// *this is the answer and I could not show you all of it*.
    #[test]
    fn the_evidence_verdict_survives_the_fold_across_frames() {
        let dto = RecallResponseDto::from_frames_with_trace(
            vec![
                recall_frame(
                    AnswerShapeWire::Passages,
                    false,
                    vec![sample_result(0xAA, "first")],
                ),
                recall_frame(
                    AnswerShapeWire::Passages,
                    false,
                    vec![sample_result(0xBB, "second")],
                ),
            ],
            None,
        );
        assert!(!dto.evidence_complete);
        assert_eq!(dto.memories.len(), 2, "frames are flattened");
    }

    /// A recall that streamed nothing answered nothing. That is `passages`
    /// with no memories — never `empty`, which would claim a cell was read
    /// and found to hold no claim in force.
    #[test]
    fn a_recall_that_streamed_no_frame_is_passages_and_not_empty() {
        let dto = RecallResponseDto::from_frames_with_trace(Vec::new(), None);
        assert_eq!(dto.shape, "passages");
        assert!(!dto.evidence_complete);
        assert!(dto.memories.is_empty());
    }

    #[test]
    fn forget_response_maps_fields() {
        let dto = ForgetResponseDto::from(ForgetResponse {
            memory_id: 42,
            was_already_forgotten: true,
            edges_removed: 4,
        });
        assert_eq!(dto.memory_id, "42");
        assert!(dto.was_already_forgotten);
        assert_eq!(dto.edges_removed, 4);
    }

    fn sample_list_item(tag: u8) -> MemoryListItem {
        MemoryListItem {
            memory_id: u128::from_be_bytes([tag; 16]),
            space_id: [0; 16],
            session_id: 0,
            text: "row".into(),
            kind: 1,
            state: 0,
            created_at_unix_nanos: 10,
            occurred_at_unix_nanos: 0,
            last_accessed_at_unix_nanos: 11,
            salience: 0.5,
            access_count: 2,
            source_request_id: [0; 16],
            statement_count: 1,
            entity_count: 2,
            relation_count: 3,
        }
    }

    #[test]
    fn list_page_flattens_frames_and_hex_encodes_tail_cursor() {
        // Two frames; the tail carries a resume cursor -> surfaced as hex.
        let frames = vec![
            MemoryListResponseFrame {
                items: vec![sample_list_item(1)],
                next_cursor: Vec::new(),
                cumulative_count: 1,
                is_final: false,
            },
            MemoryListResponseFrame {
                items: vec![sample_list_item(2)],
                next_cursor: vec![0x2a, 0xff],
                cumulative_count: 2,
                is_final: true,
            },
        ];
        let dto = MemoryListPageDto::from_frames(frames);
        assert_eq!(dto.items.len(), 2);
        assert_eq!(dto.items[0].statement_count, 1);
        assert_eq!(dto.items[1].relation_count, 3);
        assert_eq!(dto.next_cursor.as_deref(), Some("2aff"));

        // An empty tail cursor means "exhausted" -> omitted.
        let done = MemoryListPageDto::from_frames(vec![MemoryListResponseFrame {
            items: vec![sample_list_item(3)],
            next_cursor: Vec::new(),
            cumulative_count: 1,
            is_final: true,
        }]);
        assert!(done.next_cursor.is_none());
    }

    /// A caller that does not set `include_graph` sees no `graph` key at all,
    /// not `null` — `skip_serializing_if` keeps the response unchanged for
    /// them.
    #[test]
    fn a_hit_without_enrichment_gains_no_key() {
        let hit = MemoryHit {
            memory_id: "7".to_string(),
            text: "t".to_string(),
            similarity_score: 0.5,
            fused_score: 0.03,
            rerank_score: None,
            confidence: 0.5,
            salience: 0.5,
            kind: 0,
            created_at_unix_nanos: 1,
            graph: None,
        };
        let json = serde_json::to_value(&hit).expect("serialize");
        assert!(
            json.get("graph").is_none(),
            "an unasked-for graph must be absent, not null: {json}"
        );
    }

    /// The hit as a client parses it off the wire: `to_value` keeps an `f32`
    /// widened to `f64`, while the serialized text carries its shortest
    /// decimal.
    fn wire_json(hit: &MemoryHit) -> serde_json::Value {
        let text = serde_json::to_string(hit).expect("serialize");
        serde_json::from_str(&text).expect("parse")
    }

    /// Both ranking scores travel from the Brain frame unchanged; a hit the
    /// reranker scored carries the number, one it did not carries `null`.
    #[test]
    fn a_hit_carries_fused_and_rerank_scores() {
        let reranked = MemoryHit::from(MemoryResult {
            similarity_score: 0.0,
            fused_score: 0.0635,
            rerank_score: Some(4.25),
            ..sample_result(1, "lexical only")
        });
        let json = wire_json(&reranked);
        assert_eq!(json["similarity_score"].as_f64(), Some(0.0));
        assert_eq!(json["fused_score"].as_f64(), Some(0.0635));
        assert_eq!(json["rerank_score"].as_f64(), Some(4.25));

        let unreranked = MemoryHit::from(MemoryResult {
            rerank_score: None,
            ..sample_result(2, "not reranked")
        });
        let json = wire_json(&unreranked);
        assert_eq!(json["fused_score"].as_f64(), Some(0.7));
        assert!(
            json.get("rerank_score")
                .is_some_and(serde_json::Value::is_null),
            "an unreranked hit carries rerank_score: null, not an absent key: {json}"
        );
    }

    /// Ids are hex-encoded, like every other 16-byte id this API returns; a
    /// raw byte array arrives as a JSON number list no caller can use as a
    /// handle.
    #[test]
    fn enrichment_maps_across_and_hex_encodes_its_ids() {
        let g = WireGraphEnrichment {
            entities: vec![WireEnrichedEntity {
                id: [0x11; 16],
                name: Some("Lina".to_string()),
                type_qname: "brain:Person".to_string(),
            }],
            statements: vec![WireEnrichedStatement {
                id: [0x22; 16],
                subject_name: Some("Lina".to_string()),
                predicate: "acme:owns".to_string(),
                object_label: Some("the cart".to_string()),
                object_entity_id: Some([0x33; 16]),
                confidence: 0.82,
                event_at_unix_nanos: Some(99),
            }],
            relations: vec![WireEnrichedRelation {
                from_name: Some("Lina".to_string()),
                predicate: "brain:reports_to".to_string(),
                to_name: Some("Mira".to_string()),
            }],
        };
        let dto = RecallGraphDto::from(g);

        assert_eq!(dto.entities[0].id, "11".repeat(16));
        assert_eq!(dto.entities[0].type_qname, "brain:Person");
        assert_eq!(dto.statements[0].id, "22".repeat(16));
        // Entity-ness comes from the id, not the label: a literal whose text
        // equals an entity's name breaks a label-based guess.
        assert_eq!(
            dto.statements[0].object_entity_id.as_deref(),
            Some("33".repeat(16).as_str())
        );
        assert_eq!(dto.relations[0].to_name.as_deref(), Some("Mira"));
    }

    /// A literal object carries no entity id, and the key is absent rather
    /// than null so `"object_entity_id" in s` is a usable test.
    #[test]
    fn a_literal_object_carries_no_entity_id() {
        let g = WireGraphEnrichment {
            entities: Vec::new(),
            statements: vec![WireEnrichedStatement {
                id: [0x44; 16],
                subject_name: Some("Lina".to_string()),
                predicate: "acme:status".to_string(),
                object_label: Some("Lina".to_string()),
                object_entity_id: None,
                confidence: 0.4,
                event_at_unix_nanos: None,
            }],
            relations: Vec::new(),
        };
        let dto = RecallGraphDto::from(g);
        let json = serde_json::to_value(&dto.statements[0]).expect("serialize");
        assert!(json.get("object_entity_id").is_none(), "{json}");
        assert!(json.get("event_at_unix_nanos").is_none(), "{json}");
    }

    #[test]
    fn inspect_maps_stages_and_hex_encodes_graph_ids() {
        let resp = MemoryInspectResponse {
            memory_id: 0,
            text: "hello".into(),
            artifact: EncodeStageArtifact {
                vector: vec![0.1, 0.2],
                record: Some(EncodeStageRecord {
                    memory_id: 0,
                    kind: 1,
                    salience: 0.5,
                    created_at_unix_nanos: 1,
                    occurred_at_unix_nanos: 0,
                    vector_dim: 384,
                    text_len: 5,
                    lsn: 7,
                }),
                hype_questions: vec!["who?".into()],
                keyword_fields: vec![EncodeStageKeywordField {
                    field: "text".into(),
                    terms: vec!["hello".into()],
                }],
                graph: Some(EncodeStageGraph {
                    nodes: vec![EncodeGraphNode {
                        id: [0x11; 16],
                        name: Some("Ada".into()),
                        kind: "entity".into(),
                        type_qname: "brain:Person".into(),
                    }],
                    edges: vec![EncodeGraphEdge {
                        source: [0x11; 16],
                        target: [0x22; 16],
                        predicate: "born_in".into(),
                        kind: "statement".into(),
                        confidence: 0.9,
                        event_at_unix_nanos: Some(123),
                    }],
                }),
            },
            edges: vec![
                MemoryEdgeWire {
                    kind: EdgeKindWire::Caused,
                    direction: EdgeDirectionWire::Outgoing,
                    peer: 42,
                    weight: 0.75,
                    created_at_unix_nanos: 900,
                    annotation: Some("manually asserted".into()),
                },
                MemoryEdgeWire {
                    kind: EdgeKindWire::Supports,
                    direction: EdgeDirectionWire::Incoming,
                    peer: 7,
                    weight: 0.25,
                    created_at_unix_nanos: 901,
                    annotation: None,
                },
            ],
            edge_total_count: Some(2),
            edges_truncated: false,
        };
        let dto = MemoryInspectDto::from(resp);
        assert_eq!(dto.text, "hello");
        assert_eq!(dto.artifact.vector, vec![0.1, 0.2]);
        assert_eq!(dto.artifact.record.as_ref().unwrap().vector_dim, 384);
        assert_eq!(dto.artifact.hype_questions, vec!["who?".to_string()]);
        let graph = dto.artifact.graph.unwrap();
        assert_eq!(graph.nodes[0].id, "11".repeat(16)); // 16-byte id, lowercase hex
        assert_eq!(graph.edges[0].source, "11".repeat(16));
        assert_eq!(graph.edges[0].target, "22".repeat(16));
        assert_eq!(graph.edges[0].event_at_unix_nanos, Some(123));

        // The memory-edge read side: both directions survive, the kind keeps
        // the wire vocabulary `POST /v1/links` accepts, and `peer` is the
        // decimal form that can be fed straight back into a path parameter.
        // `artifact.graph` above is a different thing entirely — these two must
        // not be conflated, which is why both are asserted in one test.
        assert_eq!(dto.edges.len(), 2);
        assert_eq!(dto.edges[0].kind, "caused");
        assert_eq!(dto.edges[0].direction, "outgoing");
        assert_eq!(dto.edges[0].peer, "42");
        assert_eq!(dto.edges[0].weight, 0.75);
        assert_eq!(dto.edges[0].created_at_unix_nanos, 900);
        assert_eq!(
            dto.edges[0].annotation.as_deref(),
            Some("manually asserted")
        );
        assert_eq!(dto.edges[1].kind, "supports");
        assert_eq!(dto.edges[1].direction, "incoming");
        assert_eq!(dto.edges[1].peer, "7");
        assert!(dto.edges[1].annotation.is_none());
        // A complete view reports the count it carried and claims no cut.
        assert_eq!(dto.edge_total_count, Some(2));
        assert!(!dto.edges_truncated);
    }

    /// Inspect answers with a bounded edge view, so a caller needs the true
    /// total and an explicit cut flag to tell a capped answer from a whole
    /// one. A total below what arrived is reported as what arrived, because a
    /// count smaller than the edges in hand cannot be right.
    #[test]
    fn inspect_reports_the_edge_total_and_whether_the_view_was_cut() {
        let edge = || MemoryEdgeWire {
            kind: EdgeKindWire::Caused,
            direction: EdgeDirectionWire::Outgoing,
            peer: 5,
            weight: 0.5,
            created_at_unix_nanos: 1,
            annotation: None,
        };
        let bundle = || EncodeStageArtifact {
            vector: Vec::new(),
            record: None,
            hype_questions: Vec::new(),
            keyword_fields: Vec::new(),
            graph: None,
        };

        let cut = MemoryInspectDto::from(MemoryInspectResponse {
            memory_id: 1,
            text: String::new(),
            artifact: bundle(),
            edges: vec![edge()],
            edge_total_count: Some(900),
            edges_truncated: true,
        });
        assert_eq!(cut.edges.len(), 1);
        assert_eq!(cut.edge_total_count, Some(900));
        assert!(cut.edges_truncated);

        let understated = MemoryInspectDto::from(MemoryInspectResponse {
            memory_id: 2,
            text: String::new(),
            artifact: bundle(),
            edges: vec![edge(), edge()],
            edge_total_count: Some(0),
            edges_truncated: false,
        });
        assert_eq!(understated.edge_total_count, Some(2));
        assert!(!understated.edges_truncated);
    }
}

// --- Direct vector encode ---------------------------------------------------

/// `POST /v1/memories/vector` body — store a memory with a caller-supplied
/// embedding (`ENCODE_VECTOR_DIRECT`).
///
/// For callers that already embed with their own model and want Brain to skip
/// its embedder. `model_fingerprint` identifies that model: vectors from
/// different models are not comparable, so a recall that mixed them would
/// return nonsense ranked confidently. It is required for that reason.
#[derive(Debug, Deserialize)]
pub struct EncodeVectorBody {
    /// The text the vector was computed from. Stored as the memory's content.
    pub text: String,
    /// The embedding.
    pub vector: Vec<f32>,
    /// A 16-byte identifier for the model that produced it, lowercase hex
    /// (32 characters).
    pub model_fingerprint: String,
    /// Optional session id.
    #[serde(default)]
    pub session: Option<u64>,
    /// Memory kind byte (`0` = episodic, `1` = semantic, `2` = consolidated).
    #[serde(default)]
    pub kind: Option<u8>,
    /// A salience hint in `[0,1]`; Brain decides the final value.
    #[serde(default)]
    pub salience_hint: Option<f32>,
    /// Skip the write when an identical memory already exists — identical
    /// meaning the same text in the same session and space. Defaults to
    /// skipping it: this route carries a fresh request id per call, so the
    /// engine's idempotency cache cannot absorb a transport retry and content
    /// dedup is the only thing that keeps a retried write from storing a
    /// second copy. Send `false` to store the duplicate anyway.
    #[serde(default = "default_deduplicate")]
    pub deduplicate: bool,
}

const fn default_deduplicate() -> bool {
    true
}

impl EncodeVectorBody {
    /// Build the wire request.
    ///
    /// # Errors
    /// Blank text, an empty vector, a fingerprint that is not 32 hex
    /// characters, an unknown kind, or a salience hint outside `[0,1]`.
    pub fn to_request(self) -> Result<EncodeVectorDirectRequest, String> {
        let text = self.text.trim().to_owned();
        if text.is_empty() {
            return Err("text must not be blank".into());
        }
        if self.vector.is_empty() {
            return Err("vector must not be empty".into());
        }
        let fp = hex_decode(&self.model_fingerprint)?;
        let model_fingerprint: [u8; 16] = fp
            .try_into()
            .map_err(|_| "model_fingerprint must be 16 bytes (32 hex characters)".to_string())?;
        if self
            .salience_hint
            .is_some_and(|s| !(0.0..=1.0).contains(&s))
        {
            return Err("salience_hint must be between 0.0 and 1.0".into());
        }
        let kind = match self.kind.unwrap_or(0) {
            0 => MemoryKindWire::Episodic,
            1 => MemoryKindWire::Semantic,
            2 => MemoryKindWire::Consolidated,
            other => return Err(format!("`{other}` is not a memory kind")),
        };
        Ok(EncodeVectorDirectRequest {
            text,
            vector: self.vector,
            model_fingerprint,
            session_id: self.session.unwrap_or(0),
            kind,
            salience_hint: self.salience_hint.unwrap_or(0.0),
            edges: Vec::new(),
            request_id: brain_db_sdk::new_id(),
            txn_id: None,
            deduplicate: self.deduplicate,
            act_as: None,
        })
    }
}

// --- Procedural materialisation ---------------------------------------------

/// `POST /v1/procedural/materialize` body — render the caller's directives
/// into a system prompt block (`MATERIALIZE_PROCEDURAL`).
///
/// This is the op that turns remembered preferences and directives into text
/// an agent can put in front of a model, which is otherwise something every
/// caller reimplements over `/v1/recall`.
#[derive(Debug, Default, Deserialize)]
pub struct MaterializeProceduralBody {
    /// Only directives from these sessions. At most `MAX_SESSION_FILTER`
    /// (1024) of them — Brain refuses a longer list, so a caller wanting a
    /// wider read drops the filter rather than enumerating every session.
    #[serde(default)]
    pub sessions: Vec<u64>,
    /// How many to consider. `0` = the server default.
    #[serde(default)]
    pub top_k: u32,
    /// Drop anything below this confidence.
    #[serde(default)]
    pub min_confidence: f32,
    /// Only these directive categories.
    #[serde(default)]
    pub categories: Vec<String>,
}

impl MaterializeProceduralBody {
    /// Build the wire request. The space is the caller's own, so `space_id`
    /// is left zero for Brain to fill from `act_as`.
    ///
    /// # Errors
    /// A confidence floor outside `[0,1]`, or a session list past
    /// `MAX_SESSION_FILTER`.
    pub fn to_request(self) -> Result<MaterializeProceduralRequest, String> {
        if !(0.0..=1.0).contains(&self.min_confidence) {
            return Err("min_confidence must be between 0.0 and 1.0".into());
        }
        Ok(MaterializeProceduralRequest {
            space_id: [0u8; 16],
            session_filter: super::session_filter(self.sessions)?,
            top_k: self.top_k,
            min_confidence: self.min_confidence,
            categories: self.categories,
            request_id: brain_db_sdk::new_id(),
            act_as: None,
        })
    }
}

/// `POST /v1/procedural/materialize` response.
#[derive(Debug, Serialize)]
pub struct MaterializeProceduralResponseDto {
    /// The rendered block, ready to put in a system prompt.
    pub system_block: String,
    /// The statements it was rendered from (UUIDs) — so a caller can show its
    /// work, or follow one back to the memory it came from.
    pub statement_ids: Vec<String>,
    /// How many candidates were considered before trimming.
    pub total_candidates: u32,
    /// Whether the block was cut short by the token budget, meaning some
    /// directives did not make it in.
    pub trimmed_by_budget: bool,
}

impl From<MaterializeProceduralResponse> for MaterializeProceduralResponseDto {
    fn from(r: MaterializeProceduralResponse) -> Self {
        Self {
            system_block: r.system_block,
            statement_ids: r.statement_ids.iter().map(uuid_string).collect(),
            total_candidates: r.total_candidates,
            trimmed_by_budget: r.trimmed_by_budget,
        }
    }
}

#[cfg(test)]
mod memory_extras_tests {
    use super::*;

    fn vector_body() -> EncodeVectorBody {
        EncodeVectorBody {
            text: "hello".into(),
            vector: vec![0.1, 0.2],
            model_fingerprint: "000102030405060708090a0b0c0d0e0f".into(),
            session: None,
            kind: None,
            salience_hint: None,
            deduplicate: false,
        }
    }

    #[test]
    fn occurred_at_has_one_spelling_and_it_carries_its_unit() {
        // An unrecognised key lands in serde's unknown-field bucket, which this
        // body ignores, so the time is silently not set. Asserted rather than
        // assumed: silence is exactly what makes a misspelled field hard to
        // notice from the caller's side.
        let named: EncodeBody =
            serde_json::from_str(r#"{"text":"x","occurred_at_unix_nanos":7}"#).unwrap();
        assert_eq!(named.occurred_at_unix_nanos, Some(7));

        let short: EncodeBody = serde_json::from_str(r#"{"text":"x","occurred_at":7}"#).unwrap();
        assert_eq!(short.occurred_at_unix_nanos, None);
    }

    #[test]
    fn a_vector_encode_requires_the_model_that_produced_it() {
        let req = vector_body().to_request().unwrap();
        assert_eq!(req.model_fingerprint[15], 0x0f);
        assert_eq!(req.vector, vec![0.1, 0.2]);
        assert_eq!(req.kind, MemoryKindWire::Episodic, "0 is the default kind");

        // Vectors from different models are not comparable, so a recall that
        // mixed them would rank nonsense confidently. A wrong-length
        // fingerprint must not silently become a zero one.
        assert!(
            EncodeVectorBody {
                model_fingerprint: "00ff".into(),
                ..vector_body()
            }
            .to_request()
            .is_err()
        );
        assert!(
            EncodeVectorBody {
                model_fingerprint: "nothex".repeat(6),
                ..vector_body()
            }
            .to_request()
            .is_err()
        );
    }

    const VECTOR_FINGERPRINT: &str = "000102030405060708090a0b0c0d0e0f";

    #[test]
    fn a_vector_encode_that_omits_deduplicate_still_deduplicates() {
        // This route mints a fresh request id per call, so the engine's
        // idempotency cache cannot absorb a transport retry. An omitted
        // `deduplicate` must therefore still dedup, or a retried write stores
        // a second copy of the same memory.
        let omitted: EncodeVectorBody = serde_json::from_str(&format!(
            r#"{{"text":"x","vector":[0.1],"model_fingerprint":"{VECTOR_FINGERPRINT}"}}"#
        ))
        .unwrap();
        assert!(omitted.deduplicate);
        assert!(omitted.to_request().unwrap().deduplicate);
    }

    #[test]
    fn a_vector_encode_can_ask_for_the_duplicate_to_be_stored() {
        // An explicit `false` wins over the default: a caller that wants the
        // second copy gets it.
        let opted_out: EncodeVectorBody = serde_json::from_str(&format!(
            r#"{{"text":"x","vector":[0.1],"model_fingerprint":"{VECTOR_FINGERPRINT}","deduplicate":false}}"#
        ))
        .unwrap();
        assert!(!opted_out.deduplicate);
        assert!(!opted_out.to_request().unwrap().deduplicate);
    }

    #[test]
    fn a_vector_encode_rejects_empty_text_vector_and_bad_hint() {
        assert!(
            EncodeVectorBody {
                text: "  ".into(),
                ..vector_body()
            }
            .to_request()
            .is_err()
        );
        assert!(
            EncodeVectorBody {
                vector: vec![],
                ..vector_body()
            }
            .to_request()
            .is_err(),
            "an empty vector is not an embedding"
        );
        assert!(
            EncodeVectorBody {
                salience_hint: Some(2.0),
                ..vector_body()
            }
            .to_request()
            .is_err()
        );
        assert!(
            EncodeVectorBody {
                kind: Some(9),
                ..vector_body()
            }
            .to_request()
            .is_err(),
            "an unknown kind byte"
        );
    }

    #[test]
    fn materialize_defaults_to_no_filters() {
        let req = MaterializeProceduralBody::default().to_request().unwrap();
        assert!(
            req.session_filter.is_none(),
            "an empty list is no filter, not a filter matching nothing"
        );
        assert_eq!(req.categories, Vec::<String>::new());
        assert_eq!(req.space_id, [0u8; 16], "the space comes from act_as");
    }

    #[test]
    fn materialize_carries_filters_and_guards_confidence() {
        let req = MaterializeProceduralBody {
            sessions: vec![1, 2],
            top_k: 5,
            min_confidence: 0.4,
            categories: vec!["tone".into()],
        }
        .to_request()
        .unwrap();
        assert_eq!(req.session_filter.unwrap(), vec![1, 2]);
        assert_eq!(req.top_k, 5);
        assert_eq!(req.categories, vec!["tone".to_string()]);

        assert!(
            MaterializeProceduralBody {
                min_confidence: 1.5,
                ..MaterializeProceduralBody::default()
            }
            .to_request()
            .is_err()
        );
    }

    #[test]
    fn a_materialize_session_filter_past_the_cap_is_refused_here() {
        use super::super::MAX_SESSION_FILTER;

        let req = MaterializeProceduralBody {
            sessions: vec![1; MAX_SESSION_FILTER],
            ..MaterializeProceduralBody::default()
        }
        .to_request()
        .expect("a list at the cap is accepted");
        assert_eq!(req.session_filter.unwrap().len(), MAX_SESSION_FILTER);

        let err = MaterializeProceduralBody {
            sessions: vec![1; MAX_SESSION_FILTER + 1],
            ..MaterializeProceduralBody::default()
        }
        .to_request()
        .expect_err("past the cap Brain answers InvalidArgument; name it here");
        assert!(err.contains("1024"), "names the cap: {err}");
    }

    #[test]
    fn a_trimmed_block_says_so() {
        let dto = MaterializeProceduralResponseDto::from(MaterializeProceduralResponse {
            system_block: "Be terse.".into(),
            statement_ids: vec![[1u8; 16]],
            total_candidates: 9,
            trimmed_by_budget: true,
        });
        // Without this a caller assumes the block is complete and silently
        // drops directives it never learned about.
        assert!(dto.trimmed_by_budget);
        assert_eq!(dto.total_candidates, 9);
        assert_eq!(dto.statement_ids.len(), 1);
        assert!(dto.statement_ids[0].contains('-'));
    }
}

#[cfg(test)]
mod recall_trace_tests {
    use super::RecallResponseDto;
    use brain_db_sdk::wire::types::{
        AnswerShapeWire, RankedItemKindWire, RecallResponseFrame, RecallTrace, RecallTraceAssembly,
        RecallTraceDropReason, RecallTraceDroppedId, RecallTraceEmbed, RecallTraceFilterChain,
        RecallTraceGap, RecallTraceResolution, RecallTraceResolutionOutcome, ShapeDispositionWire,
    };

    fn frame_with_trace() -> RecallResponseFrame {
        RecallResponseFrame {
            shape: AnswerShapeWire::Passages,
            shape_disposition: ShapeDispositionWire::NotDeclared,
            empty_reason: None,
            emptied_by_state: None,
            cell: None,
            claims: Vec::new(),
            claims_next_cursor: Vec::new(),
            evidence_complete: true,
            memories: Vec::new(),
            is_final: true,
            cumulative_count: 0,
            estimated_remaining: Some(0),
            trace: Some(Box::new(RecallTrace {
                retrievers: Vec::new(),
                space_reads: Vec::new(),
                filter_chain: RecallTraceFilterChain {
                    before: 9,
                    after_type: 9,
                    after_temporal: 9,
                    after_confidence: 9,
                    after_tombstone: 9,
                    after_supersession: 4,
                    after_as_of: 4,
                    after_limit: 4,
                    dropped_by_type: Vec::new(),
                    dropped_by_temporal: Vec::new(),
                    dropped_by_confidence: Vec::new(),
                    dropped_by_tombstone: Vec::new(),
                    dropped_by_supersession: Vec::new(),
                    dropped_by_as_of: Vec::new(),
                    dropped_by_limit: Vec::new(),
                },
                rerank: None,
                total_latency_ms: 1.5,
                fusion: None,
                assembly: RecallTraceAssembly {
                    graph_only_demoted: Vec::new(),
                    statement_sourced: Vec::new(),
                    projector_dropped: Vec::new(),
                    order_into_resolution: vec![7, 9],
                },
                resolution: RecallTraceResolution {
                    outcome: RecallTraceResolutionOutcome::NotDeclared,
                    gaps: vec![RecallTraceGap {
                        item: RecallTraceDroppedId {
                            kind: RankedItemKindWire::Memory,
                            id: 9,
                        },
                        reason: Some(RecallTraceDropReason::Budget),
                    }],
                },
                embed: RecallTraceEmbed {
                    cue_latency_ms: 1.25,
                    query_latency_ms: 0.0,
                    query_reused_cue: true,
                },
            })),
        }
    }

    /// The deployment's metering sink and the caller ask independently. When
    /// only the sink wanted the trace, the blob must not leak into the body of
    /// a response that did not request it.
    #[test]
    fn a_trace_fetched_for_the_sink_stays_out_of_the_response() {
        let frames = vec![frame_with_trace()];
        let serialized = RecallResponseDto::serialize_trace(&frames);
        assert!(
            serialized.is_some(),
            "the sink's copy is produced from the frames"
        );

        let dto = RecallResponseDto::from_frames_with_trace(frames, None);
        assert!(
            dto.trace.is_none(),
            "a caller that did not ask for the trace must not receive it"
        );
    }

    /// And when the caller did ask, it is the same serialization, not a second
    /// one — `serialize_trace` runs once per recall and both consumers share it.
    #[test]
    fn the_caller_gets_the_same_serialization_the_sink_saw() {
        let frames = vec![frame_with_trace()];
        let serialized = RecallResponseDto::serialize_trace(&frames);
        let dto = RecallResponseDto::from_frames_with_trace(frames, serialized.clone());
        assert_eq!(dto.trace, serialized);
    }

    #[test]
    fn no_trace_on_the_frames_means_nothing_to_serialize() {
        let mut frame = frame_with_trace();
        frame.trace = None;
        assert!(RecallResponseDto::serialize_trace(&[frame]).is_none());
    }
}
