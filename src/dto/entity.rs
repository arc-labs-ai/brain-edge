//! Entity-graph request/response DTOs — the public JSON contract for the
//! `/v1/entities*` verbs (create, resolve, get, list, traverse).
//!
//! Deliberately identical to the Arc cloud gateway's contract: snake_case
//! fields, 16-byte entity/relation ids as hyphenated UUID strings.

use brain_db_sdk::wire::types::{
    ENTITY_TYPE_LIST_MAX_LIMIT, EntityCreateRequest, EntityCreateResponse, EntityGetRequest,
    EntityGetResponse, EntityListRequest, EntityListResponseFrame, EntityMergeRequest,
    EntityMergeResponse, EntityRenameRequest, EntityResolveRequest, EntityResolveResponse,
    EntityTombstoneRequest, EntityTombstoneResponse, EntityTypeListRequest,
    EntityTypeListResponseFrame, EntityUnmergeRequest, EntityUnmergeResponse, EntityUpdateRequest,
    EntityView, Modality, Polarity, Recurrence, RelationTraverseRequest,
    RelationTraverseResponseFrame, ResolutionOutcomeWire, StepDirectionWire, TraversalNodeWire,
    TraversalPathWire,
};
use serde::{Deserialize, Serialize};

use super::relation::RelationIdentityDto;
use super::{hex_decode, hex_encode, parse_uuid, uuid_string};
use crate::error::ApiError;

/// Default page size for `GET /v1/entities` when the client omits `limit`.
const DEFAULT_LIST_LIMIT: u32 = 100;
/// Hard ceiling on the page size (mirrors Brain's `1..=1000`).
const MAX_LIST_LIMIT: u32 = 1000;
/// Default traversal depth when the client omits `max_depth`.
const DEFAULT_TRAVERSE_DEPTH: u32 = 3;
/// Hard ceiling on traversal depth (mirrors Brain's `MAX_DEPTH = 5`).
const MAX_TRAVERSE_DEPTH: u32 = 5;
/// Default node budget when the client omits `max_nodes`.
const DEFAULT_TRAVERSE_NODES: u32 = 100;
/// Hard ceiling on the node budget (mirrors Brain's `max_nodes ≤ 1000`).
const MAX_TRAVERSE_NODES: u32 = 1000;

/// Whether an entity is unmerged: the wire carries an all-zero `merged_into`
/// sentinel for "not merged".
fn merged_into_string(id: &[u8; 16]) -> Option<String> {
    (id != &[0u8; 16]).then(|| uuid_string(id))
}

// --- Resolve ---------------------------------------------------------------

/// `POST /v1/entities/resolve` body.
#[derive(Debug, Deserialize)]
pub struct ResolveEntityBody {
    /// The candidate name to resolve (e.g. `"Ada Lovelace"`).
    pub candidate_name: String,
    /// Optional free-text context to disambiguate. Omitted → empty.
    #[serde(default)]
    pub resolution_context: String,
    /// Entity type hint; `0` (the default) resolves across every declared type.
    #[serde(default)]
    pub type_hint: u32,
    /// Whether to mint a new entity on a miss. Defaults to `false` (pure read).
    #[serde(default)]
    pub allow_create: bool,
}

impl ResolveEntityBody {
    /// Build the wire request. Fails on a blank candidate name.
    pub fn to_request(&self) -> Result<EntityResolveRequest, String> {
        let candidate_name = self.candidate_name.trim().to_owned();
        if candidate_name.is_empty() {
            return Err("candidate_name must not be blank".into());
        }
        Ok(EntityResolveRequest {
            candidate_name,
            resolution_context: self.resolution_context.clone(),
            entity_type_hint: self.type_hint,
            allow_create: self.allow_create,

            act_as: None,
        })
    }
}

/// `POST /v1/entities/resolve` response.
#[derive(Debug, Serialize)]
pub struct ResolveEntityResponseDto {
    /// The resolution outcome: `resolved`, `created`, `ambiguous`, `not_found`.
    pub outcome: &'static str,
    /// Which resolver tier decided the outcome; `none` when no tier matched.
    pub tier: ResolutionTierDto,
    /// Match confidence in `[0,1]`.
    pub confidence: f32,
    /// The resolved (or created) entity id as a UUID; `null` when unresolved or
    /// ambiguous.
    pub entity_id: Option<String>,
    /// The entities the name may refer to (UUIDs) when `ambiguous`, which may
    /// be one: a short form made only of common words (`warehouse` for
    /// `warehouse B`) names a candidate, not a match. Empty otherwise.
    pub candidate_ids: Vec<String>,
    /// `true` when the name matched as a short form of an entity's name or
    /// alias (`Acme` for `Acme Corp`); its confidence is then 0.9 times the
    /// share of the name's words it keeps (`Acme`: 0.45).
    pub short_form: bool,
}

/// The resolver tier that decided an entity resolve, cheapest first.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ResolutionTierDto {
    /// No tier matched.
    None,
    /// The canonical name or an alias matched exactly.
    Exact,
    /// The name is a short form of exactly one entity's name or alias that
    /// keeps a word written as a name (its words a strict subset: `Acme` for
    /// `Acme Corp`, `short_form` set, confidence 0.9 times the share of the
    /// name's words it keeps), or an exact name once its leading words
    /// most of the space's memories use are set aside (`the patient` for
    /// `Patient`, confidence 0.9), else a trigram fuzzy match on the name. A
    /// short form of several entities, or one made only of common words, is
    /// `ambiguous`.
    Fuzzy,
    /// The nearest entity embedding.
    Embedding,
    /// A second-opinion check chose between candidates.
    Disambiguated,
    /// Nothing matched and a new entity was created.
    Created,
    /// A tier this edge does not recognise.
    Unknown,
}

impl From<u8> for ResolutionTierDto {
    fn from(raw: u8) -> Self {
        match raw {
            0 => Self::None,
            1 => Self::Exact,
            2 => Self::Fuzzy,
            3 => Self::Embedding,
            4 => Self::Disambiguated,
            5 => Self::Created,
            _ => Self::Unknown,
        }
    }
}

impl From<EntityResolveResponse> for ResolveEntityResponseDto {
    fn from(r: EntityResolveResponse) -> Self {
        // Surface a bound id only when the outcome actually bound one; the wire
        // carries an all-zero sentinel for `Ambiguous`/`NotFound`.
        let (outcome, bound) = match r.outcome {
            ResolutionOutcomeWire::Resolved => ("resolved", true),
            ResolutionOutcomeWire::Created => ("created", true),
            ResolutionOutcomeWire::Ambiguous => ("ambiguous", false),
            ResolutionOutcomeWire::NotFound => ("not_found", false),
        };
        Self {
            outcome,
            tier: ResolutionTierDto::from(r.tier),
            confidence: r.confidence,
            entity_id: bound.then(|| uuid_string(&r.resolved_entity)),
            candidate_ids: r.candidate_ids.iter().map(uuid_string).collect(),
            short_form: r.short_form,
        }
    }
}

// --- Create ----------------------------------------------------------------

/// `POST /v1/entities` body — create a typed entity.
///
/// In a space created with `SPACE_CREATE`, a name that already belongs to an
/// entity resolves to that entity instead of creating a second one. The
/// request needs no `X-Brain-Subject`: without one the entity is owned by the
/// tenant.
#[derive(Debug, Deserialize)]
pub struct CreateEntityBody {
    /// The registered entity type id (built-in Person=1, …, or a
    /// schema-declared type). Must be non-zero.
    pub entity_type_id: u32,
    /// The canonical display name.
    pub canonical_name: String,
    /// Alternate names, forwarded unchanged. Brain accepts at most 8, each
    /// non-blank and at most 256 bytes, deduplicated after normalising, and
    /// refuses a breach naming the `aliases` field.
    #[serde(default)]
    pub aliases: Vec<String>,
}

impl CreateEntityBody {
    /// Build the wire request. Fails on a zero type id or a blank name.
    pub fn to_request(&self) -> Result<EntityCreateRequest, String> {
        if self.entity_type_id == 0 {
            return Err("entity_type_id must be non-zero".into());
        }
        let canonical_name = self.canonical_name.trim().to_owned();
        if canonical_name.is_empty() {
            return Err("canonical_name must not be blank".into());
        }
        Ok(EntityCreateRequest {
            entity_type_id: self.entity_type_id,
            canonical_name,
            aliases: self.aliases.clone(),
            attributes_blob: Vec::new(),
            session_id: 0,

            act_as: None,
        })
    }
}

/// `POST /v1/entities` response.
#[derive(Debug, Serialize)]
pub struct CreateEntityResponseDto {
    /// The entity's id (UUID): the new entity's, or in a created space an
    /// existing one when a same-name entity exists.
    pub entity_id: String,
}

impl From<EntityCreateResponse> for CreateEntityResponseDto {
    fn from(r: EntityCreateResponse) -> Self {
        Self {
            entity_id: uuid_string(&r.entity_id),
        }
    }
}

// --- Get / List ------------------------------------------------------------

/// A read-side entity view in the public JSON contract. Ids are UUID strings.
#[derive(Debug, Serialize)]
pub struct EntityDetailDto {
    /// The entity id (UUID).
    pub entity_id: String,
    /// The declared entity type's registry id, as `GET /v1/entity-types`
    /// lists it; `null` for an entity of open type, whose `kind` says what it
    /// is.
    pub entity_type_id: Option<u32>,
    /// The entity's open, coarse kind — `person`, `organization`, `place`,
    /// `thing` or a user detection label — taken from the labelled evidence
    /// that created it. Not a declared type; `null` when no labelled
    /// evidence created the entity.
    pub kind: Option<String>,
    /// Canonical display name, or `null` when no readable spelling is left.
    ///
    /// An entity row holds no name of its own: the spelling lives on the
    /// mentions that supplied it, sealed under each contributing subject's
    /// key. Erase every one of those subjects and the name is unrecoverable
    /// while the entity itself remains — it keeps its type, its aliases, its
    /// edges and this id.
    ///
    /// **Always present, `null` when absent.** The key is never omitted: the
    /// name is a slot this entity has and cannot fill, not a concept the
    /// response does not carry. Do not substitute `""` — an empty name and an
    /// erased one are different facts, and only one of them is recoverable by
    /// renaming.
    pub canonical_name: Option<String>,
    /// Known aliases.
    pub aliases: Vec<String>,
    /// The opaque attribute blob, lowercase hex, or `null` when empty.
    ///
    /// Exposed because `PUT /v1/entities/{id}` REPLACES it: without a way to
    /// read the current value there is no way to write one back, and an
    /// update that only meant to change a name would clear attributes the
    /// caller never saw. The same hex form the cursor params use — the bytes
    /// are opaque here, so there is nothing to gain by interpreting them.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub attributes: Option<String>,
    /// How many memories mention this entity.
    pub mention_count: u32,
    /// First-mention time (unix nanos), or `null` when none is readable.
    ///
    /// An entity row carries no time of its own; this is read from a readable
    /// mention, so it is gone for the same reason the name is. **Never render
    /// `null` as `0`** — the entity was not first mentioned at the epoch, and
    /// a client that substitutes one will sort it to the beginning of every
    /// list it appears in.
    pub created_at_unix_nanos: Option<u64>,
    /// Last-mention time (unix nanos), or `null` when none is readable. Same
    /// rule as `created_at_unix_nanos`.
    pub updated_at_unix_nanos: Option<u64>,
    /// Survivor id (UUID) if merged away; `null` otherwise.
    pub merged_into: Option<String>,
    /// Merge-redirect chain walked by `ENTITY_GET` to reach this (surviving)
    /// entity, oldest first, EXCLUDING the survivor itself. Empty on a direct
    /// hit (the requested id was live) and on list/create responses, which
    /// carry no redirect chain. For `A → B → C`, `GET /v1/entities/A` returns
    /// entity `C` with `resolved_from = ["A", "B"]`.
    pub resolved_from: Vec<String>,
    /// Live entities (UUIDs) in the request's space that a merge proposal
    /// pairs with this entity, on either side: at most 8, distinct, never this
    /// entity. A non-empty list invites `POST /v1/entities/{id}/merge`; merging or
    /// deleting either side removes the pair. Empty when no proposal names the
    /// entity, and on list/create responses.
    pub duplicate_candidates: Vec<String>,
}

impl From<EntityView> for EntityDetailDto {
    fn from(v: EntityView) -> Self {
        Self {
            entity_id: uuid_string(&v.entity_id),
            entity_type_id: (v.entity_type_id != 0).then_some(v.entity_type_id),
            kind: v.kind,
            canonical_name: v.canonical_name,
            aliases: v.aliases,
            attributes: (!v.attributes_blob.is_empty()).then(|| hex_encode(&v.attributes_blob)),
            mention_count: v.mention_count,
            created_at_unix_nanos: v.created_at_unix_nanos,
            updated_at_unix_nanos: v.updated_at_unix_nanos,
            merged_into: merged_into_string(&v.merged_into),
            // A bare view carries no redirect chain or candidates; only
            // ENTITY_GET does.
            resolved_from: Vec::new(),
            duplicate_candidates: Vec::new(),
        }
    }
}

impl EntityDetailDto {
    /// Build from an `ENTITY_GET` response, surfacing the merge-redirect chain
    /// (`resolved_from`) and the duplicate candidates that a plain
    /// [`EntityView`] does not carry.
    pub fn from_get_response(resp: EntityGetResponse) -> Self {
        let resolved_from = resp.resolved_from.iter().map(uuid_string).collect();
        let duplicate_candidates = resp.duplicate_candidates.iter().map(uuid_string).collect();
        Self {
            resolved_from,
            duplicate_candidates,
            ..Self::from(resp.entity)
        }
    }
}

/// Build a wire `ENTITY_GET` request from a UUID path id.
pub fn get_request_from_id(id: &str) -> Result<EntityGetRequest, String> {
    Ok(EntityGetRequest {
        entity_id: parse_uuid(id)?,
        act_as: None,
    })
}

/// `GET /v1/entities` query parameters. Every filter is optional and an
/// omitted one does not filter; the page size defaults to 100.
///
/// The listing is keyset-paged in ascending `(entity_type_id, entity_id)`
/// order. The cursor is bound to the caller's space: one minted for another
/// space is refused. Repeat the filters unchanged on every page. A parameter
/// this route does not take is refused (`422`).
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ListEntitiesQuery {
    /// Entity type to list; `0`/omitted lists every type of the space.
    #[serde(default)]
    pub type_id: u32,
    /// Open kind to list (`person`, `organization`, `place`, `thing` or a
    /// user detection label); omitted lists every kind. An entity with no
    /// kind is listed only without this filter.
    #[serde(default)]
    pub kind: String,
    /// Empty/omitted = no name-prefix filter.
    #[serde(default)]
    pub prefix: String,
    /// Minimum mention count (`0`/omitted = no filter).
    #[serde(default)]
    pub mention_count_min: u32,
    /// Include tombstoned entities (default `false`).
    #[serde(default)]
    pub include_tombstoned: bool,
    /// Include merged-away entities (default `false`).
    #[serde(default)]
    pub include_merged: bool,
    /// Page size; omitted → 100, clamped to `1..=1000`.
    pub limit: Option<u32>,
    /// Opaque keyset cursor (hex) from a previous page's `next_cursor`,
    /// bound to the caller's space.
    #[serde(default)]
    pub cursor: Option<String>,
}

impl ListEntitiesQuery {
    /// Build the wire request.
    ///
    /// # Errors
    /// The cursor is not hex.
    pub fn to_request(&self) -> Result<EntityListRequest, String> {
        let limit = super::bounded("limit", self.limit, DEFAULT_LIST_LIMIT, MAX_LIST_LIMIT)?;
        Ok(EntityListRequest {
            entity_type_id: self.type_id,
            name_prefix: self.prefix.clone(),
            kind: self.kind.clone(),
            mention_count_min: self.mention_count_min,
            include_tombstoned: self.include_tombstoned,
            include_merged: self.include_merged,
            limit,
            cursor: match self.cursor.as_deref() {
                Some(c) if !c.is_empty() => hex_decode(c)?,
                _ => Vec::new(),
            },
            act_as: None,
        })
    }
}

/// `GET /v1/entities` response: a page of entities plus its count.
#[derive(Debug, Serialize)]
pub struct ListEntitiesResponseDto {
    /// The entities in this page.
    pub entities: Vec<EntityDetailDto>,
    /// Number of entities returned.
    pub count: usize,
    /// Cursor for the next page, omitted when the enumeration is exhausted.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
}

impl ListEntitiesResponseDto {
    /// Assemble from the streamed `ENTITY_LIST` frames.
    pub fn from_frames(frames: Vec<EntityListResponseFrame>) -> Self {
        // The cursor that matters is the LAST frame's: earlier frames carry
        // intermediate positions, and resuming from one of those would replay
        // rows this page already returned.
        let next_cursor = frames
            .last()
            .filter(|f| !f.next_cursor.is_empty())
            .map(|f| hex_encode(&f.next_cursor));
        let entities: Vec<EntityDetailDto> = frames
            .into_iter()
            .flat_map(|f| f.items)
            .map(|item| EntityDetailDto::from(item.entity))
            .collect();
        let count = entities.len();
        Self {
            entities,
            count,
            next_cursor,
        }
    }
}

// --- Traverse --------------------------------------------------------------

/// `POST /v1/entities/{id}/traverse` body. The anchor entity comes from the
/// path id; the body carries the walk parameters. All optional with sane
/// defaults (outgoing, depth 3, 100 nodes). A field this route does not take
/// is refused (`422`).
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TraverseBody {
    /// `outgoing` (default), `incoming`, or `both`.
    #[serde(default)]
    pub direction: String,
    /// Relation types to follow (empty = every type).
    #[serde(default)]
    pub relation_types: Vec<String>,
    /// Open labels to follow (empty = every label); an edge passes when its
    /// open label has the wording of one of them, case and punctuation aside.
    #[serde(default)]
    pub labels: Vec<String>,
    /// Max hop depth; omitted → 3, in `1..=5`.
    #[serde(default)]
    pub max_depth: Option<u32>,
    /// Most entities to reach besides the start; omitted → 100, in `1..=1000`.
    #[serde(default)]
    pub max_nodes: Option<u32>,
    /// Follow only relations valid at this instant.
    #[serde(default)]
    pub as_of_unix_nanos: Option<u64>,
    /// Follow only relations whose validity overlaps `[valid_from, valid_to)`;
    /// either bound may be omitted.
    #[serde(default)]
    pub valid_from_unix_nanos: Option<u64>,
    /// End of the validity window (exclusive).
    #[serde(default)]
    pub valid_to_unix_nanos: Option<u64>,
    /// Include superseded relations (default `false`).
    #[serde(default)]
    pub include_superseded: bool,
    /// Follow every relation whatever its polarity and modality (default
    /// `false`). Without it the walk follows affirmed actual or habitual
    /// relations, and affirmed intended or scheduled ones whose `valid_from`
    /// has come by `as_of_unix_nanos` when given, else by the time of the read.
    #[serde(default)]
    pub include_qualified: bool,
}

/// The traversal-direction wire byte (`0` = outgoing, `1` = incoming, `2` = both).
fn traverse_direction_wire(raw: &str) -> Result<u8, String> {
    match raw {
        "" | "outgoing" => Ok(0),
        "incoming" => Ok(1),
        "both" => Ok(2),
        _ => Err("direction must be one of: outgoing, incoming, both".into()),
    }
}

impl TraverseBody {
    /// Build the wire request from the path id and this body.
    ///
    /// # Errors
    /// The id is not a UUID, a bound is out of range, or the validity
    /// parameters conflict.
    pub fn to_request(&self, id: &str) -> Result<RelationTraverseRequest, String> {
        let start_entity = parse_uuid(id)?;
        let direction = traverse_direction_wire(&self.direction)?;
        let max_depth = super::bounded(
            "max_depth",
            self.max_depth,
            DEFAULT_TRAVERSE_DEPTH,
            MAX_TRAVERSE_DEPTH,
        )?;
        let max_nodes = super::bounded(
            "max_nodes",
            self.max_nodes,
            DEFAULT_TRAVERSE_NODES,
            MAX_TRAVERSE_NODES,
        )?;
        Ok(RelationTraverseRequest {
            start_entity,
            relation_types: self.relation_types.clone(),
            labels: self.labels.clone(),
            direction,
            max_depth,
            max_nodes,
            validity: super::validity_filter(
                self.as_of_unix_nanos,
                self.valid_from_unix_nanos,
                self.valid_to_unix_nanos,
            )?,
            include_superseded: self.include_superseded,
            include_qualified: self.include_qualified,
            act_as: None,
        })
    }
}

/// How a traversal step walked its relation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum StepDirectionDto {
    /// From the relation's stored source to its stored target.
    Forward,
    /// From the relation's stored target back to its stored source.
    Reverse,
}

impl From<StepDirectionWire> for StepDirectionDto {
    fn from(direction: StepDirectionWire) -> Self {
        match direction {
            StepDirectionWire::Forward => Self::Forward,
            StepDirectionWire::Reverse => Self::Reverse,
        }
    }
}

/// One hop in a traversal path (public JSON), in walk order: `from` is the
/// entity the walk left and `to` the entity it reached, so each step's `to`
/// is the next step's `from`. Ids are UUID strings.
#[derive(Debug, Serialize)]
pub struct TraversalStepDto {
    #[serde(flatten)]
    identity: RelationIdentityDto,
    /// The entity the walk left (UUID).
    pub from: String,
    /// The entity the walk reached (UUID).
    pub to: String,
    /// `forward` when the walk followed the relation from its source to its
    /// target, `reverse` when it walked it backwards (as `incoming` does).
    pub direction: StepDirectionDto,
    /// Hop depth (`1`-based).
    pub depth: u32,
    /// Whether the relation is positive or negative.
    pub polarity: Polarity,
    /// The relation's modality.
    pub modality: Modality,
    /// Whether the relation concerns one instance or a recurring pattern.
    pub recurrence: Recurrence,
}

/// One full path (public JSON).
#[derive(Debug, Serialize)]
pub struct TraversalPathDto {
    /// The ordered hops of this path.
    pub steps: Vec<TraversalStepDto>,
}

impl From<TraversalPathWire> for TraversalPathDto {
    fn from(p: TraversalPathWire) -> Self {
        Self {
            steps: p
                .steps
                .into_iter()
                .map(|s| TraversalStepDto {
                    identity: s.identity.into(),
                    from: uuid_string(&s.from),
                    to: uuid_string(&s.to),
                    direction: s.direction.into(),
                    depth: s.depth,
                    polarity: s.polarity,
                    modality: s.modality,
                    recurrence: s.recurrence,
                })
                .collect(),
        }
    }
}

/// One entity a traversal touched: the start or the end of a path.
#[derive(Debug, Serialize)]
pub struct TraversalNodeDto {
    /// The entity id (UUID).
    pub entity_id: String,
    /// Readable name, or `null` when no readable mention names it.
    pub name: Option<String>,
    /// Open kind (`person`, `organization`, …), or `null` when no labelled
    /// evidence created the entity.
    pub kind: Option<String>,
}

impl From<TraversalNodeWire> for TraversalNodeDto {
    fn from(n: TraversalNodeWire) -> Self {
        Self {
            entity_id: uuid_string(&n.entity_id),
            name: n.name,
            kind: n.kind,
        }
    }
}

/// `POST /v1/entities/{id}/traverse` response.
#[derive(Debug, Serialize)]
pub struct TraverseResponseDto {
    /// The paths found, one per entity reached.
    pub paths: Vec<TraversalPathDto>,
    /// The start and every entity a path reaches, named and kinded.
    pub nodes: Vec<TraversalNodeDto>,
    /// Paths found: equal to `paths.len()`, exact when `truncated` is `false`
    /// and a lower bound when it is `true`.
    pub total_paths: u32,
    /// Whether a bound cut the walk: `max_nodes` was reached while another
    /// entity was reachable, or an entity had more relations than one
    /// expansion reads. `max_depth` never sets it.
    pub truncated: bool,
}

impl TraverseResponseDto {
    /// Fold the `RELATION_TRAVERSE` frames into one response. Brain emits a
    /// single final frame; paths and nodes flatten across frames, `truncated`
    /// is true if any frame was cut, and `total_paths` sums the frames.
    pub fn from_frames(frames: Vec<RelationTraverseResponseFrame>) -> Self {
        let truncated = frames.iter().any(|f| f.truncated);
        let total_paths = frames.iter().map(|f| f.total_paths).sum();
        let mut paths = Vec::new();
        let mut nodes = Vec::new();
        for f in frames {
            paths.extend(f.paths.into_iter().map(TraversalPathDto::from));
            nodes.extend(f.nodes.into_iter().map(TraversalNodeDto::from));
        }
        Self {
            paths,
            nodes,
            total_paths,
            truncated,
        }
    }
}

#[cfg(test)]
mod entity_tests {
    use super::*;
    use brain_db_sdk::wire::types::{
        EntityListItem, RelationEvidence, RelationIdentity, RelationSource, TraversalPathWire,
        TraversalStepWire,
    };

    #[test]
    fn create_body_rejects_zero_type_and_blank_name() {
        let bad_type = CreateEntityBody {
            entity_type_id: 0,
            canonical_name: "Ada".into(),
            aliases: vec![],
        };
        assert!(bad_type.to_request().is_err());
        let blank = CreateEntityBody {
            entity_type_id: 1,
            canonical_name: "   ".into(),
            aliases: vec![],
        };
        assert!(blank.to_request().is_err());
        let ok = CreateEntityBody {
            entity_type_id: 1,
            canonical_name: "  Ada Lovelace  ".into(),
            aliases: vec!["Ada".into()],
        };
        let req = ok.to_request().unwrap();
        assert_eq!(req.canonical_name, "Ada Lovelace"); // trimmed
        assert_eq!(req.entity_type_id, 1);
        assert_eq!(req.attributes_blob, [] as [u8; 0]);
    }

    #[test]
    fn entity_get_response_surfaces_resolved_from_chain() {
        let mut survivor = [0u8; 16];
        survivor[15] = 3; // C, the surviving entity
        let mut a = [0u8; 16];
        a[15] = 1;
        let mut b = [0u8; 16];
        b[15] = 2;
        let view = EntityView {
            entity_id: survivor,
            entity_type_id: 1,
            kind: Some("person".into()),
            canonical_name: Some("Ada Lovelace".into()),
            normalized_name: Some("ada lovelace".into()),
            aliases: vec![],
            attributes_blob: vec![],
            mention_count: 4,
            created_at_unix_nanos: Some(1),
            updated_at_unix_nanos: Some(2),
            merged_into: [0u8; 16],
            embedding_version: 1,
            flags: 0,
        };
        let resp = EntityGetResponse {
            entity: view.clone(),
            resolved_from: vec![a, b],
            duplicate_candidates: Vec::new(),
        };
        let dto = EntityDetailDto::from_get_response(resp);
        assert_eq!(dto.entity_id, uuid_string(&survivor));
        // The redirect chain is surfaced, oldest-first, as UUID strings.
        assert_eq!(dto.resolved_from, vec![uuid_string(&a), uuid_string(&b)]);
        // A bare view (list/create paths) carries no chain.
        assert_eq!(EntityDetailDto::from(view).resolved_from, [] as [String; 0]);
    }

    #[test]
    fn entity_get_response_surfaces_duplicate_candidates_in_order() {
        let mut survivor = [0u8; 16];
        survivor[15] = 3;
        let mut d1 = [0u8; 16];
        d1[15] = 9;
        let mut d2 = [0u8; 16];
        d2[0] = 0xab;
        let view = EntityView {
            entity_id: survivor,
            entity_type_id: 1,
            kind: Some("person".into()),
            canonical_name: Some("Ada Lovelace".into()),
            normalized_name: Some("ada lovelace".into()),
            aliases: vec![],
            attributes_blob: vec![],
            mention_count: 4,
            created_at_unix_nanos: Some(1),
            updated_at_unix_nanos: Some(2),
            merged_into: [0u8; 16],
            embedding_version: 1,
            flags: 0,
        };
        let dto = EntityDetailDto::from_get_response(EntityGetResponse {
            entity: view.clone(),
            resolved_from: Vec::new(),
            duplicate_candidates: vec![d1, d2],
        });
        assert_eq!(
            dto.duplicate_candidates,
            vec![uuid_string(&d1), uuid_string(&d2)]
        );
        assert_eq!(dto.resolved_from, [] as [String; 0]);
        let json = serde_json::to_value(&dto).unwrap();
        assert_eq!(
            json["duplicate_candidates"],
            serde_json::json!([uuid_string(&d1), uuid_string(&d2)])
        );
        // List and create responses carry no candidates, and say so with `[]`.
        let bare = serde_json::to_value(EntityDetailDto::from(view)).unwrap();
        assert_eq!(bare["duplicate_candidates"], serde_json::json!([]));
    }

    #[test]
    fn resolve_body_maps_type_hint_and_rejects_blank() {
        assert!(
            ResolveEntityBody {
                candidate_name: " ".into(),
                resolution_context: String::new(),
                type_hint: 0,
                allow_create: false,
            }
            .to_request()
            .is_err()
        );
        let req = ResolveEntityBody {
            candidate_name: "Ada".into(),
            resolution_context: "the mathematician".into(),
            type_hint: 5,
            allow_create: true,
        }
        .to_request()
        .unwrap();
        assert_eq!(req.entity_type_hint, 5);
        assert!(req.allow_create);
        assert_eq!(req.resolution_context, "the mathematician");
    }

    #[test]
    fn resolve_response_surfaces_id_only_when_bound() {
        let mut id = [0u8; 16];
        id[15] = 9;
        let resolved = EntityResolveResponse {
            outcome: ResolutionOutcomeWire::Resolved,
            tier: 1,
            confidence: 1.0,
            resolved_entity: id,
            candidate_ids: vec![],
            audit_id: [0u8; 16],
            short_form: false,
        };
        let dto = ResolveEntityResponseDto::from(resolved);
        assert_eq!(dto.outcome, "resolved");
        assert_eq!(serde_json::to_value(dto.tier).unwrap(), "exact");
        assert_eq!(
            dto.entity_id.as_deref(),
            Some("00000000-0000-0000-0000-000000000009")
        );

        let ambiguous = EntityResolveResponse {
            outcome: ResolutionOutcomeWire::Ambiguous,
            tier: 0,
            confidence: 0.0,
            resolved_entity: id, // sentinel present on the wire, must be dropped
            candidate_ids: vec![[0x11u8; 16], [0x22u8; 16]],
            audit_id: [0u8; 16],
            short_form: false,
        };
        let dto = ResolveEntityResponseDto::from(ambiguous);
        assert_eq!(dto.outcome, "ambiguous");
        assert_eq!(serde_json::to_value(dto.tier).unwrap(), "none");
        assert_eq!(ResolutionTierDto::from(9), ResolutionTierDto::Unknown);
        assert!(dto.entity_id.is_none());
        assert_eq!(dto.candidate_ids.len(), 2);
    }

    #[test]
    fn list_query_refuses_an_out_of_range_limit_and_defaults_when_omitted() {
        // Brain refuses a limit outside its range, so the edge does too:
        // clamping here would hand an HTTP caller a quietly truncated page
        // where the protocol says the request was invalid.
        for bad in [0, MAX_LIST_LIMIT + 1, 9999] {
            let err = ListEntitiesQuery {
                limit: Some(bad),
                ..Default::default()
            }
            .to_request()
            .expect_err("an out-of-range limit must be refused");
            assert!(err.contains("limit"), "limit {bad} gave {err}");
        }
        let at_cap = ListEntitiesQuery {
            limit: Some(MAX_LIST_LIMIT),
            ..Default::default()
        }
        .to_request()
        .expect("the cap itself is in range");
        assert_eq!(at_cap.limit, MAX_LIST_LIMIT);
        assert_eq!(at_cap.cursor, [] as [u8; 0]);

        // Omitted is the caller declining to choose, so the default stands.
        let none = ListEntitiesQuery::default().to_request().unwrap();
        assert_eq!(none.limit, DEFAULT_LIST_LIMIT);
    }

    #[test]
    fn a_list_without_a_type_filter_lists_every_type() {
        let every = ListEntitiesQuery::default().to_request().unwrap();
        assert_eq!(every.entity_type_id, 0);
        let one = ListEntitiesQuery {
            type_id: 7,
            ..Default::default()
        }
        .to_request()
        .unwrap();
        assert_eq!(one.entity_type_id, 7);
    }

    #[test]
    fn list_query_carries_the_cursor_and_rejects_junk() {
        let resumed = ListEntitiesQuery {
            cursor: Some("2a00ff".into()),
            ..Default::default()
        }
        .to_request()
        .unwrap();
        assert_eq!(resumed.cursor, vec![0x2a, 0x00, 0xff]);

        // An empty string is "no cursor", not a cursor of zero bytes: a client
        // that always sends the field would otherwise be rejected on page one.
        let blank = ListEntitiesQuery {
            cursor: Some(String::new()),
            ..Default::default()
        }
        .to_request()
        .unwrap();
        assert_eq!(blank.cursor, [] as [u8; 0]);

        assert!(
            ListEntitiesQuery {
                cursor: Some("zz".into()),
                ..Default::default()
            }
            .to_request()
            .is_err()
        );
    }

    #[test]
    fn list_page_flattens_frames_and_hex_encodes_tail_cursor() {
        let frame = |tag: u8, cursor: Vec<u8>, is_final: bool| EntityListResponseFrame {
            items: vec![EntityListItem {
                entity: EntityView {
                    entity_id: [tag; 16],
                    entity_type_id: 1,
                    kind: Some("person".into()),
                    canonical_name: Some("Ada".into()),
                    normalized_name: Some("ada".into()),
                    aliases: vec![],
                    attributes_blob: vec![],
                    mention_count: 1,
                    created_at_unix_nanos: Some(1),
                    updated_at_unix_nanos: Some(2),
                    merged_into: [0u8; 16],
                    embedding_version: 1,
                    flags: 0,
                },
            }],
            next_cursor: cursor,
            cumulative_count: 1,
            is_final,
        };
        let dto = ListEntitiesResponseDto::from_frames(vec![
            frame(1, vec![0x01], false),
            frame(2, vec![0x2a, 0xff], true),
        ]);
        assert_eq!(dto.count, 2);
        // The tail frame's cursor, not the intermediate one.
        assert_eq!(dto.next_cursor.as_deref(), Some("2aff"));

        let done = ListEntitiesResponseDto::from_frames(vec![frame(3, Vec::new(), true)]);
        assert!(done.next_cursor.is_none());
    }

    #[test]
    fn a_traversal_follows_only_affirmed_relations_unless_every_qualification_is_asked_for() {
        let id = "00000000-0000-0000-0000-000000000001";
        let omitted: TraverseBody = serde_json::from_str("{}").unwrap();
        assert!(!omitted.to_request(id).unwrap().include_qualified);
        let asked: TraverseBody = serde_json::from_str(r#"{"include_qualified":true}"#).unwrap();
        assert!(asked.to_request(id).unwrap().include_qualified);
        assert!(serde_json::from_str::<TraverseBody>(r#"{"include_qualified":"yes"}"#).is_err());
    }

    #[test]
    fn traverse_body_parses_direction_and_refuses_out_of_range_budgets() {
        let id = "00000000-0000-0000-0000-000000000001";
        let req = TraverseBody {
            direction: "both".into(),
            relation_types: vec!["brain:works_at".into()],
            max_depth: Some(MAX_TRAVERSE_DEPTH),
            max_nodes: Some(MAX_TRAVERSE_NODES),
            include_superseded: true,
            ..Default::default()
        }
        .to_request(id)
        .unwrap();
        assert_eq!(req.direction, 2);
        assert_eq!(req.max_depth, MAX_TRAVERSE_DEPTH);
        assert_eq!(req.max_nodes, MAX_TRAVERSE_NODES);
        assert!(req.include_superseded);

        // Brain refuses either budget outside its range; so does the edge.
        for (depth, nodes, field) in [
            (Some(MAX_TRAVERSE_DEPTH + 1), None, "max_depth"),
            (Some(0), None, "max_depth"),
            (None, Some(MAX_TRAVERSE_NODES + 1), "max_nodes"),
            (None, Some(0), "max_nodes"),
        ] {
            let err = TraverseBody {
                direction: "both".into(),
                max_depth: depth,
                max_nodes: nodes,
                ..Default::default()
            }
            .to_request(id)
            .expect_err("an out-of-range budget must be refused");
            assert!(err.contains(field), "{field}: {err}");
        }

        // default direction is outgoing (0)
        let req = TraverseBody::default().to_request(id).unwrap();
        assert_eq!(req.direction, 0);
        assert_eq!(req.max_depth, DEFAULT_TRAVERSE_DEPTH);

        assert!(
            TraverseBody {
                direction: "sideways".into(),
                ..Default::default()
            }
            .to_request(id)
            .is_err()
        );
        assert!(TraverseBody::default().to_request("not-a-uuid").is_err());
    }

    #[test]
    fn traverse_response_folds_frames_and_uuidifies() {
        let step = TraversalStepWire {
            identity: RelationIdentity {
                relation_id: [0x01u8; 16],
                relation_type: "tenant:works_at".into(),
                open_label: None,
                symmetric: false,
                evidence: RelationEvidence {
                    count: 1,
                    sources: vec![RelationSource {
                        memory_id: 4,
                        assertion_id: None,
                    }],
                },
            },
            from: [0x02u8; 16],
            to: [0x03u8; 16],
            direction: StepDirectionWire::Reverse,
            depth: 1,
            polarity: Polarity::Positive,
            modality: Modality::Actual,
            recurrence: Recurrence::Recurring,
        };
        let node = |seed: u8, name: Option<&str>| TraversalNodeWire {
            entity_id: [seed; 16],
            name: name.map(Into::into),
            kind: name.map(|_| "person".into()),
        };
        let frames = vec![
            RelationTraverseResponseFrame {
                paths: vec![TraversalPathWire {
                    steps: vec![step.clone()],
                }],
                nodes: vec![node(0x02, Some("Ward Lead")), node(0x03, None)],
                total_paths: 1,
                truncated: false,
                is_final: false,
            },
            RelationTraverseResponseFrame {
                paths: vec![TraversalPathWire { steps: vec![step] }],
                nodes: Vec::new(),
                total_paths: 1,
                truncated: true,
                is_final: true,
            },
        ];
        let dto = TraverseResponseDto::from_frames(frames);
        assert_eq!(dto.paths.len(), 2);
        assert_eq!(dto.total_paths, 2);
        assert!(dto.truncated);
        assert!(dto.paths[0].steps[0].from.contains('-'));
        let json = serde_json::to_value(&dto).unwrap();
        assert_eq!(json["paths"][0]["steps"][0]["direction"], "reverse");
        assert_eq!(json["paths"][0]["steps"][0]["symmetric"], false);
        assert_eq!(
            json["paths"][0]["steps"][0]["evidence"]["sources"][0]["memory_id"],
            "4"
        );
        assert_eq!(json["nodes"][0]["name"], "Ward Lead");
        assert_eq!(json["nodes"][0]["kind"], "person");
        assert!(json["nodes"][1]["kind"].is_null());
    }

    #[test]
    fn traverse_body_carries_labels_and_one_validity_filter() {
        let id = "00000000-0000-0000-0000-000000000001";
        let req = TraverseBody {
            labels: vec!["moved to".into()],
            as_of_unix_nanos: Some(150),
            ..Default::default()
        }
        .to_request(id)
        .unwrap();
        assert_eq!(req.labels, ["moved to"]);
        assert_eq!(
            req.validity,
            brain_db_sdk::wire::types::ValidityFilterWire::AsOf { at_unix_nanos: 150 }
        );
        let window = TraverseBody {
            valid_to_unix_nanos: Some(9),
            ..Default::default()
        }
        .to_request(id)
        .unwrap();
        assert_eq!(
            window.validity,
            brain_db_sdk::wire::types::ValidityFilterWire::Window {
                from_unix_nanos: None,
                to_unix_nanos: Some(9)
            }
        );
        for bad in [
            TraverseBody {
                as_of_unix_nanos: Some(1),
                valid_from_unix_nanos: Some(0),
                ..Default::default()
            },
            TraverseBody {
                valid_from_unix_nanos: Some(9),
                valid_to_unix_nanos: Some(9),
                ..Default::default()
            },
        ] {
            assert!(bad.to_request(id).is_err());
        }
    }

    #[test]
    fn traverse_and_list_refuse_a_parameter_they_do_not_take() {
        let body = serde_json::json!({"max_depth": 2, "as_of": 5});
        assert!(serde_json::from_value::<TraverseBody>(body).is_err());
        let parse = |q: &str| {
            let uri: axum::http::Uri = format!("/v1/entities?{q}").parse().unwrap();
            axum::extract::Query::<ListEntitiesQuery>::try_from_uri(&uri).map(|q| q.0)
        };
        assert!(parse("limit=5&knd=person").is_err());
        assert_eq!(
            parse("limit=5&kind=person")
                .unwrap()
                .to_request()
                .unwrap()
                .kind,
            "person"
        );
    }

    #[test]
    fn an_open_type_entity_has_a_null_type_id() {
        let view = |entity_type_id| EntityView {
            entity_id: [0x01; 16],
            entity_type_id,
            kind: Some("place".into()),
            canonical_name: Some("Depot 7".into()),
            normalized_name: Some("depot 7".into()),
            aliases: Vec::new(),
            attributes_blob: Vec::new(),
            mention_count: 1,
            created_at_unix_nanos: Some(1),
            updated_at_unix_nanos: Some(1),
            merged_into: [0; 16],
            embedding_version: 0,
            flags: 0,
        };
        let open = serde_json::to_value(EntityDetailDto::from(view(0))).unwrap();
        assert!(open["entity_type_id"].is_null());
        assert_eq!(open["kind"], "place");
        let declared = serde_json::to_value(EntityDetailDto::from(view(7))).unwrap();
        assert_eq!(declared["entity_type_id"], 7);
    }
}

// --- Mutation ---------------------------------------------------------------
//
// The authoring half of the entity graph: revise, rename, merge, unmerge,
// tombstone. Reads and create were already here; these are the ops that let a
// caller curate what the extractor produced rather than only watch it.

/// `PUT /v1/entities/{id}` body — replace an entity's name, aliases and
/// attribute blob.
///
/// PUT, not PATCH, because `ENTITY_UPDATE` is a wholesale replace on the wire
/// and pretending otherwise would be a lie the first omitted field exposed.
/// An omitted `aliases` or `attributes` therefore CLEARS it; `GET
/// /v1/entities/{id}` returns both so a read-modify-write round-trips.
#[derive(Debug, Deserialize)]
pub struct UpdateEntityBody {
    /// The new canonical display name.
    pub canonical_name: String,
    /// The complete alias list. Omitted means none.
    #[serde(default)]
    pub aliases: Vec<String>,
    /// The complete attribute blob, lowercase hex. Omitted means none.
    #[serde(default)]
    pub attributes: Option<String>,
}

impl UpdateEntityBody {
    /// Build the wire request for entity `id`.
    ///
    /// # Errors
    /// The id is not a UUID, the name is blank, or the attribute blob is not
    /// valid hex.
    pub fn to_request(&self, id: &str) -> Result<EntityUpdateRequest, String> {
        let canonical_name = self.canonical_name.trim().to_owned();
        if canonical_name.is_empty() {
            return Err("canonical_name must not be blank".into());
        }
        Ok(EntityUpdateRequest {
            entity_id: parse_uuid(id)?,
            canonical_name,
            aliases: self.aliases.clone(),
            attributes_blob: match self.attributes.as_deref() {
                Some(hex) => hex_decode(hex)?,
                None => Vec::new(),
            },

            act_as: None,
        })
    }
}

/// `POST /v1/entities/{id}/rename` body.
///
/// The replaced canonical spelling becomes an alias.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RenameEntityBody {
    /// The spelling to install as the canonical name.
    pub new_canonical_name: String,
}

impl RenameEntityBody {
    /// Build the wire request for entity `id`.
    ///
    /// # Errors
    /// The id is not a UUID, or the new name is blank.
    pub fn to_request(&self, id: &str) -> Result<EntityRenameRequest, String> {
        let new_canonical_name = self.new_canonical_name.trim().to_owned();
        if new_canonical_name.is_empty() {
            return Err("new_canonical_name must not be blank".into());
        }
        Ok(EntityRenameRequest {
            entity_id: parse_uuid(id)?,
            new_canonical_name,

            act_as: None,
        })
    }
}

/// `POST /v1/entities/{id}/merge` body. The path id is the SURVIVOR — the
/// entity that remains — and `merged` is the one folded into it.
#[derive(Debug, Deserialize)]
pub struct MergeEntityBody {
    /// The entity to fold into the survivor (UUID).
    pub merged: String,
    /// How sure the caller is that these are the same thing, `0.0..=1.0`.
    #[serde(default = "default_merge_confidence")]
    pub confidence: f32,
    /// Why they were merged. Kept in the merge audit record.
    #[serde(default)]
    pub reason: String,
}

const fn default_merge_confidence() -> f32 {
    1.0
}

impl MergeEntityBody {
    /// Build the wire request, with `survivor` from the path.
    ///
    /// # Errors
    /// Either id is not a UUID, they are the same entity, or the confidence
    /// is outside `0.0..=1.0`.
    pub fn to_request(&self, survivor: &str) -> Result<EntityMergeRequest, String> {
        let survivor_id = parse_uuid(survivor)?;
        let merged_id = parse_uuid(&self.merged)?;
        if survivor_id == merged_id {
            return Err("an entity cannot be merged into itself".into());
        }
        if !(0.0..=1.0).contains(&self.confidence) {
            return Err("confidence must be between 0.0 and 1.0".into());
        }
        Ok(EntityMergeRequest {
            survivor: survivor_id,
            merged: merged_id,
            confidence: self.confidence,
            reason: self.reason.clone(),

            act_as: None,
        })
    }
}

/// Build the wire request to unmerge entity `id` back out of its survivor.
///
/// # Errors
/// The id is not a UUID.
pub fn unmerge_request(id: &str) -> Result<EntityUnmergeRequest, String> {
    Ok(EntityUnmergeRequest {
        merged_entity: parse_uuid(id)?,

        act_as: None,
    })
}

/// `DELETE /v1/entities/{id}` query — why it is being tombstoned.
#[derive(Debug, Default, Deserialize)]
pub struct TombstoneEntityQuery {
    /// Kept in the tombstone record. A reason on a destructive op is worth
    /// asking for even when it is optional.
    #[serde(default)]
    pub reason: Option<String>,
}

/// Build the wire request to tombstone entity `id`.
///
/// # Errors
/// The id is not a UUID.
pub fn tombstone_request(
    id: &str,
    query: &TombstoneEntityQuery,
) -> Result<EntityTombstoneRequest, String> {
    Ok(EntityTombstoneRequest {
        entity_id: parse_uuid(id)?,
        reason: query.reason.clone().unwrap_or_default(),

        act_as: None,
    })
}

/// `POST /v1/entities/{id}/merge` response.
#[derive(Debug, Serialize)]
pub struct MergeEntityResponseDto {
    /// The merge audit record's id (UUID) — what an unmerge is traced back to.
    pub audit_id: String,
    /// How long the merge stays reversible, in seconds.
    pub grace_period_seconds: u64,
}

impl From<EntityMergeResponse> for MergeEntityResponseDto {
    fn from(r: EntityMergeResponse) -> Self {
        Self {
            audit_id: uuid_string(&r.audit_id),
            grace_period_seconds: r.grace_period_seconds,
        }
    }
}

/// `POST /v1/entities/{id}/unmerge` response.
#[derive(Debug, Serialize)]
pub struct UnmergeEntityResponseDto {
    /// The entity that came back (UUID).
    pub restored_entity_id: String,
}

impl From<EntityUnmergeResponse> for UnmergeEntityResponseDto {
    fn from(r: EntityUnmergeResponse) -> Self {
        Self {
            restored_entity_id: uuid_string(&r.restored_entity_id),
        }
    }
}

/// `DELETE /v1/entities/{id}` response.
#[derive(Debug, Serialize)]
pub struct TombstoneEntityResponseDto {
    /// When the tombstone took effect (unix nanos).
    pub tombstoned_at_unix_nanos: u64,
}

impl From<EntityTombstoneResponse> for TombstoneEntityResponseDto {
    fn from(r: EntityTombstoneResponse) -> Self {
        Self {
            tombstoned_at_unix_nanos: r.tombstoned_at_unix_nanos,
        }
    }
}

#[cfg(test)]
mod entity_authoring_tests {
    use super::*;

    const ID: &str = "019faf38-50c7-7820-9048-980d79a1aa27";
    const OTHER: &str = "019faf38-50c7-7820-9048-980d79a1aa28";

    #[test]
    fn update_replaces_wholesale_so_an_omitted_field_clears_it() {
        let req = UpdateEntityBody {
            canonical_name: "  Ada  ".into(),
            aliases: Vec::new(),
            attributes: None,
        }
        .to_request(ID)
        .unwrap();
        assert_eq!(req.canonical_name, "Ada", "trimmed");
        // PUT, not PATCH: this is what the verb promises, and why the read
        // exposes `attributes` so a caller can carry them back.
        assert_eq!(req.aliases, Vec::<String>::new());
        assert_eq!(req.attributes_blob, Vec::<u8>::new());
    }

    #[test]
    fn update_round_trips_the_attribute_blob_through_hex() {
        let req = UpdateEntityBody {
            canonical_name: "Ada".into(),
            aliases: vec!["Lovelace".into()],
            attributes: Some("00ff10".into()),
        }
        .to_request(ID)
        .unwrap();
        assert_eq!(req.attributes_blob, vec![0x00, 0xff, 0x10]);
        assert_eq!(req.aliases, vec!["Lovelace".to_string()]);
    }

    #[test]
    fn the_read_exposes_what_the_write_replaces() {
        let view = brain_db_sdk::wire::types::EntityView {
            entity_id: [1u8; 16],
            entity_type_id: 1,
            kind: Some("person".into()),
            canonical_name: Some("Ada".into()),
            normalized_name: Some("ada".into()),
            aliases: vec![],
            attributes_blob: vec![0xde, 0xad],
            mention_count: 0,
            created_at_unix_nanos: Some(0),
            updated_at_unix_nanos: Some(0),
            merged_into: [0u8; 16],
            embedding_version: 0,
            flags: 0,
        };
        let dto = EntityDetailDto::from(view);
        // Without this a PUT would clear attributes the caller never saw.
        assert_eq!(dto.attributes.as_deref(), Some("dead"));
    }

    #[test]
    fn an_entity_carries_its_open_kind_and_null_without_labelled_evidence() {
        let view = |kind: Option<String>| brain_db_sdk::wire::types::EntityView {
            entity_id: [1u8; 16],
            entity_type_id: 0,
            kind,
            canonical_name: Some("Vega".into()),
            normalized_name: Some("vega".into()),
            aliases: vec![],
            attributes_blob: vec![],
            mention_count: 1,
            created_at_unix_nanos: Some(1),
            updated_at_unix_nanos: Some(1),
            merged_into: [0u8; 16],
            embedding_version: 0,
            flags: 0,
        };
        let labelled =
            serde_json::to_value(EntityDetailDto::from(view(Some("organization".into())))).unwrap();
        assert_eq!(labelled["kind"], "organization");
        let unlabelled = serde_json::to_value(EntityDetailDto::from(view(None))).unwrap();
        assert!(unlabelled.as_object().unwrap().contains_key("kind"));
        assert!(unlabelled["kind"].is_null());
    }

    /// An erased name is a present field with no value. Omitting the key
    /// would say the response does not carry the concept, and the CBOR tier
    /// keeps the key too — spelling absence two ways would make every client
    /// handle it twice.
    #[test]
    fn an_erased_name_is_an_explicit_null_and_not_a_missing_key() {
        let view = brain_db_sdk::wire::types::EntityView {
            entity_id: [1u8; 16],
            entity_type_id: 1,
            kind: Some("person".into()),
            canonical_name: None,
            normalized_name: None,
            aliases: vec!["Lovelace".into()],
            attributes_blob: vec![],
            mention_count: 3,
            created_at_unix_nanos: None,
            updated_at_unix_nanos: None,
            merged_into: [0u8; 16],
            embedding_version: 0,
            flags: 0,
        };
        let v = serde_json::to_value(EntityDetailDto::from(view)).unwrap();
        for key in [
            "canonical_name",
            "created_at_unix_nanos",
            "updated_at_unix_nanos",
        ] {
            assert_eq!(v[key], serde_json::Value::Null, "{key} must be null");
            assert!(
                v.as_object().unwrap().contains_key(key),
                "{key} must still be a key in the map"
            );
        }
        // The entity is still real: the id, the type and the aliases survive
        // the erasure of every subject that spelled its name.
        assert_eq!(v["aliases"][0], "Lovelace");
        assert_eq!(v["mention_count"], 3);
    }

    #[test]
    fn an_empty_blob_is_absent_rather_than_an_empty_string() {
        let view = brain_db_sdk::wire::types::EntityView {
            entity_id: [1u8; 16],
            entity_type_id: 1,
            kind: Some("person".into()),
            canonical_name: Some("Ada".into()),
            normalized_name: Some("ada".into()),
            aliases: vec![],
            attributes_blob: vec![],
            mention_count: 0,
            created_at_unix_nanos: Some(0),
            updated_at_unix_nanos: Some(0),
            merged_into: [0u8; 16],
            embedding_version: 0,
            flags: 0,
        };
        assert!(EntityDetailDto::from(view).attributes.is_none());
    }

    #[test]
    fn merge_refuses_an_entity_merged_into_itself() {
        let err = MergeEntityBody {
            merged: ID.into(),
            confidence: 1.0,
            reason: String::new(),
        }
        .to_request(ID)
        .unwrap_err();
        assert!(err.contains("itself"));
    }

    #[test]
    fn merge_validates_confidence_before_the_wire_sees_it() {
        for bad in [-0.1, 1.1] {
            assert!(
                MergeEntityBody {
                    merged: OTHER.into(),
                    confidence: bad,
                    reason: String::new(),
                }
                .to_request(ID)
                .is_err(),
                "confidence {bad} should be rejected"
            );
        }
        let ok = MergeEntityBody {
            merged: OTHER.into(),
            confidence: 0.75,
            reason: "same person".into(),
        }
        .to_request(ID)
        .unwrap();
        assert_eq!(ok.survivor[15], 0x27, "the PATH id is the survivor");
        assert_eq!(ok.merged[15], 0x28);
        assert_eq!(ok.reason, "same person");
    }

    #[test]
    fn blank_names_and_bad_ids_are_rejected() {
        assert!(
            UpdateEntityBody {
                canonical_name: "   ".into(),
                aliases: vec![],
                attributes: None,
            }
            .to_request(ID)
            .is_err()
        );
        assert!(
            RenameEntityBody {
                new_canonical_name: String::new(),
            }
            .to_request(ID)
            .is_err()
        );
        assert!(unmerge_request("not-a-uuid").is_err());
        assert!(tombstone_request("nope", &TombstoneEntityQuery::default()).is_err());
    }

    #[test]
    fn a_tombstone_reason_is_optional_but_carried() {
        let bare = tombstone_request(ID, &TombstoneEntityQuery::default()).unwrap();
        assert_eq!(bare.reason, "");
        let given = tombstone_request(
            ID,
            &TombstoneEntityQuery {
                reason: Some("duplicate".into()),
            },
        )
        .unwrap();
        assert_eq!(given.reason, "duplicate");
    }
}

// ---------------------------------------------------------------------------
// Entity types
// ---------------------------------------------------------------------------

/// Default page size for `GET /v1/entity-types` when the client omits `limit`.
const DEFAULT_TYPE_LIST_LIMIT: u32 = 50;

/// `GET /v1/entity-types` query parameters: one cursor page of the types the
/// caller's scope resolves, ascending by qualified name.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ListEntityTypesQuery {
    /// Page size in `1..=1000`; omitted → 50.
    limit: Option<String>,
    /// The hex `meta.next_cursor` of the previous page; omitted → first page.
    cursor: Option<String>,
}

impl ListEntityTypesQuery {
    /// The native request, unscoped.
    ///
    /// # Errors
    /// `400 request.invalid` naming `limit` outside `1..=1000` or not an
    /// unsigned integer, and naming `cursor` when it is not the hex token a
    /// previous page returned.
    pub fn into_request(self) -> Result<EntityTypeListRequest, ApiError> {
        let (limit, cursor) = super::page_query(
            self.limit.as_deref(),
            self.cursor.as_deref(),
            DEFAULT_TYPE_LIST_LIMIT,
            ENTITY_TYPE_LIST_MAX_LIMIT,
        )?;
        Ok(EntityTypeListRequest {
            limit,
            cursor,
            act_as: None,
        })
    }
}

/// One entity type in `GET /v1/entity-types`.
#[derive(Debug, Serialize)]
pub struct EntityTypeDto {
    /// The type's registry id: `entity_type_id` in the `POST /v1/entities`
    /// body, `type_id` in the `GET /v1/entities` query.
    pub entity_type_id: u32,
    /// `"<namespace>:<Name>"` — `brain:Person` for a built-in, the caller's
    /// own namespace for a type they declared or the extractor coined.
    pub type_qname: String,
    /// False when the extractor coined the type from a write rather than a
    /// schema document declaring it. Both are usable; only a declared type
    /// survives a schema replace.
    pub declared: bool,
    /// When the type was registered — declared by an upload, or coined by
    /// the write that first needed it.
    pub created_at_unix_nanos: u64,
}

/// A page's continuation, as every cursor list reports it.
#[derive(Debug, Serialize)]
pub struct ListEntityTypesMetaDto {
    /// Hex continuation token; absent on the last page. A page may hold
    /// fewer than `limit` types, even none, and still carry one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
}

/// `GET /v1/entity-types` response: one cursor page.
///
/// The types a caller may use, with the ids the rest of the API takes. Every
/// other entity route identifies a type by number, and nothing else reports
/// it: a schema document names its types without ids, and a coined type is
/// in no document at all.
#[derive(Debug, Serialize)]
pub struct ListEntityTypesResponseDto {
    /// Types ascending by `type_qname`. Where a space's own overlay, the
    /// tenant's base and the built-ins share a name, the narrowest scope's
    /// type is the one listed.
    pub data: Vec<EntityTypeDto>,
    /// The page's continuation.
    pub meta: ListEntityTypesMetaDto,
}

impl From<EntityTypeListResponseFrame> for ListEntityTypesResponseDto {
    fn from(f: EntityTypeListResponseFrame) -> Self {
        Self {
            meta: ListEntityTypesMetaDto {
                next_cursor: super::next_cursor(&f.next_cursor),
            },
            data: f
                .items
                .into_iter()
                .map(|i| EntityTypeDto {
                    entity_type_id: i.entity_type_id,
                    type_qname: i.type_qname,
                    declared: i.declared,
                    created_at_unix_nanos: i.created_at_unix_nanos,
                })
                .collect(),
        }
    }
}

#[cfg(test)]
mod entity_type_list_tests {
    use super::*;
    use brain_db_sdk::wire::types::EntityTypeListItem;

    fn list(raw: &str) -> Result<EntityTypeListRequest, String> {
        let pairs: serde_json::Map<String, serde_json::Value> = raw
            .split('&')
            .filter(|pair| !pair.is_empty())
            .map(|pair| {
                let (name, value) = pair.split_once('=').unwrap_or((pair, ""));
                (name.to_owned(), serde_json::Value::from(value))
            })
            .collect();
        let query: ListEntityTypesQuery =
            serde_json::from_value(pairs.into()).map_err(|error| error.to_string())?;
        query
            .into_request()
            .map_err(|error| error.message().to_owned())
    }

    #[test]
    fn entity_types_default_to_fifty_from_the_first_page() {
        let request = list("").expect("defaults");
        assert_eq!(request.limit, 50);
        assert_eq!(request.cursor, Vec::<u8>::new());
        assert!(request.act_as.is_none());
    }

    #[test]
    fn entity_types_limit_and_cursor_are_validated() {
        assert_eq!(list("limit=1").expect("lower bound").limit, 1);
        assert_eq!(
            list("limit=1000").expect("upper bound").limit,
            ENTITY_TYPE_LIST_MAX_LIMIT
        );
        for raw in ["limit=0", "limit=1001"] {
            assert_eq!(list(raw).expect_err(raw), "limit: must be in 1..=1000");
        }
        assert_eq!(
            list("limit=many").expect_err("text"),
            "limit: must be an unsigned integer"
        );
        assert_eq!(
            list("cursor=61636d653a446576696365").expect("hex").cursor,
            b"acme:Device".to_vec()
        );
        for raw in ["cursor=", "cursor=zz", "cursor=abc"] {
            assert_eq!(
                list(raw).expect_err(raw),
                "cursor: must be a hex continuation token"
            );
        }
        let unknown = list("total=1").expect_err("unknown parameter");
        assert!(unknown.contains("unknown field"), "{unknown}");
    }

    #[test]
    fn entity_types_page_omits_the_cursor_on_the_last_page() {
        let page = |next_cursor| {
            serde_json::to_value(ListEntityTypesResponseDto::from(
                EntityTypeListResponseFrame {
                    items: vec![EntityTypeListItem {
                        entity_type_id: 7,
                        type_qname: "acme:Device".into(),
                        declared: true,
                        created_at_unix_nanos: 9,
                    }],
                    next_cursor,
                },
            ))
            .unwrap()
        };
        let row = serde_json::json!({
            "entity_type_id": 7,
            "type_qname": "acme:Device",
            "declared": true,
            "created_at_unix_nanos": 9
        });
        assert_eq!(
            page(Vec::new()),
            serde_json::json!({"data": [row], "meta": {}})
        );
        assert_eq!(
            page(b"acme:Device".to_vec()),
            serde_json::json!({"data": [row], "meta": {"next_cursor": "61636d653a446576696365"}})
        );
    }
}
