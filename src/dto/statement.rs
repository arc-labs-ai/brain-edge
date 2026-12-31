//! Statement-graph request/response DTOs — the public JSON contract for the
//! `/v1/statements` verbs (fetch by id, list by filters).
//!
//! Deliberately identical to the Arc cloud gateway's contract. Ids are
//! canonical UUID strings. A statement's object is a tagged union
//! (`kind: entity | value | memory | statement`); a scalar value is itself a
//! tagged union (`type: text | integer | float | bool | unix_nanos | blob`).

// The DTOs below mirror the HTTP contract one-for-one: the JSON field names are
// the API, and `tools/http_manifest.py` emits every one of them — with its type
// and serde attributes — into `contract/http-routes.json`, which the three SDK
// clients are checked against. A doc comment on each of ~312 fields would
// restate the field name; the ones that carry meaning beyond their name have
// one written below.
#![allow(missing_docs)]

use crate::dto::DecimalU64;
use brain_db_sdk::wire::types::{
    ClaimStateWire, EvidenceRefWire, Polarity, StatementCreateRequest, StatementCreateResponse,
    StatementGetRequest, StatementHistoryRequest, StatementHistoryResponseFrame, StatementKindWire,
    StatementListRequest, StatementListResponseFrame, StatementObjectWire, StatementRetractRequest,
    StatementRetractResponse, StatementSupersedeRequest, StatementSupersedeResponse,
    StatementTombstoneRequest, StatementTombstoneResponse, StatementValueWire, StatementView,
};
use serde::{Deserialize, Serialize};

use super::assertion_time::CitedAssertionTimeDto;
use super::bounds::CountBound;
use crate::wire_text::{Hex, MemoryIdText, UuidText};

/// Default page size for `GET /v1/statements` when the client omits `limit`.
const DEFAULT_LIST_LIMIT: u32 = 100;
/// Hard ceiling on the page size (mirrors Brain's `1..=1000`).
const MAX_LIST_LIMIT: u32 = 1000;

/// Whether a statement read follows supersession by default (the dashboard
/// wants the current head unless told otherwise).
const fn default_follow_supersession() -> bool {
    true
}

/// The snake_case label for a wire statement kind.
fn statement_kind_str(kind: StatementKindWire) -> String {
    match kind {
        StatementKindWire::Fact => "fact".to_owned(),
        StatementKindWire::Preference => "preference".to_owned(),
        StatementKindWire::Event => "event".to_owned(),
        StatementKindWire::Attribute => "attribute".to_owned(),
        StatementKindWire::Relation => "relation".to_owned(),
        StatementKindWire::Directive => "directive".to_owned(),
        StatementKindWire::Custom(_) => "custom".to_owned(),
    }
}

/// The snake_case label for a claim's stored state.
///
/// `unspecified` is what a server that carried no state decodes to, and a
/// state this build cannot name reads the same way. **It is not
/// `current`**: a response that says nothing about a claim's currency must
/// not be read as asserting the claim is believed.
fn claim_state_str(state: ClaimStateWire) -> &'static str {
    match state {
        ClaimStateWire::Current => "current",
        ClaimStateWire::Superseded => "superseded",
        ClaimStateWire::Contested => "contested",
        ClaimStateWire::Stale => "stale",
        ClaimStateWire::Unsupported => "unsupported",
        ClaimStateWire::Retracted => "retracted",
        ClaimStateWire::Voided => "voided",
        ClaimStateWire::Unspecified => "unspecified",
    }
}

/// The 1-based LIST filter byte for a kind name (`0` = "no filter"). Mirrors the
/// storage byte + 1 (`fact = 1`, `preference = 2`, …).
fn kind_list_filter_byte(raw: &str) -> Result<u8, String> {
    Ok(match raw {
        "fact" => 1,
        "preference" => 2,
        "event" => 3,
        "attribute" => 4,
        "relation" => 5,
        "directive" => 6,
        other => {
            return Err(format!(
                "kind must be one of: fact, preference, event, attribute, relation, directive (got `{other}`)"
            ));
        }
    })
}

/// A scalar object value in the public JSON contract.
///
/// `Deserialize` as well, so a write sends back exactly what a read returned.
#[derive(Debug, Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum StatementValueDto {
    /// Free text.
    Text { value: String },
    /// Signed integer.
    Integer { value: i64 },
    /// Floating-point number.
    Float { value: f64 },
    /// Boolean.
    Bool { value: bool },
    /// A unix-nanos timestamp value.
    UnixNanos { value: u64 },
    /// Opaque bytes, as a lowercase hex string.
    Blob { value: String },
    /// A stated time in its single ISO 8601 / EDTF form: a time of day
    /// (`"T09:30"`), a date (`"2026-12-21"`, `"XXXX-03-03"`), a date and time
    /// or a period (`"T10:05/T10:19"`). A repeating time is its canonical
    /// RFC 5545 recurrence rule (`"FREQ=MONTHLY;BYDAY=1MO"`), never one of its
    /// occurrences.
    Time { value: String },
}

impl From<StatementValueWire> for StatementValueDto {
    fn from(v: StatementValueWire) -> Self {
        match v {
            StatementValueWire::Text(s) => Self::Text { value: s },
            StatementValueWire::Integer(i) => Self::Integer { value: i },
            StatementValueWire::Float(f) => Self::Float { value: f },
            StatementValueWire::Bool(b) => Self::Bool { value: b },
            StatementValueWire::UnixNanos(n) => Self::UnixNanos { value: n },
            StatementValueWire::Blob(b) => Self::Blob {
                value: Hex::encode(&b),
            },
            StatementValueWire::Time(t) => Self::Time { value: t },
        }
    }
}

/// A statement object in the public JSON contract.
///
/// Entity and statement ids are UUID strings; a MEMORY id is a 128-bit
/// decimal string, the form every other memory id in this contract takes
/// (`dto/mod.rs`: "128-bit ids are decimal strings; 16-byte ids are
/// hyphenated UUID strings").
///
/// `Deserialize` as well as `Serialize` since `POST /v1/statements` takes the
/// same shape it returns — one representation of an object, not two that can
/// drift.
#[derive(Debug, Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum StatementObjectDto {
    /// Points at an entity.
    Entity { id: String },
    /// A literal scalar value.
    Value { value: StatementValueDto },
    /// Points at a memory. A 128-bit decimal id.
    Memory { id: String },
    /// Points at another statement.
    Statement { id: String },
}

impl From<StatementObjectWire> for StatementObjectDto {
    fn from(o: StatementObjectWire) -> Self {
        match o {
            StatementObjectWire::EntityRef(id) => Self::Entity {
                id: UuidText::render(&id),
            },
            StatementObjectWire::Value(v) => Self::Value {
                value: StatementValueDto::from(v),
            },
            // `MemoryIdText::render`, NOT `UuidText::render`. A memory id is 128-bit and
            // decimal everywhere else in this contract — `MemoryIdText::parse` is
            // what every route that takes one uses — so rendering it here as a
            // UUID produced an id that looked fine and could not be fed back
            // into `GET /v1/memories/{id}/inspect`, `/v1/links`, or
            // `/v1/recall`'s memory refs. It was unusable rather than merely
            // inconsistent.
            StatementObjectWire::MemoryRef(id) => Self::Memory {
                id: MemoryIdText::render(&id),
            },
            StatementObjectWire::StatementRef(id) => Self::Statement {
                id: UuidText::render(&id),
            },
        }
    }
}

/// A read-side statement view in the public JSON contract (dashboard subset).
#[derive(Debug, Serialize)]
pub struct StatementDetailDto {
    /// The statement id (UUID).
    pub statement_id: String,
    /// Its kind (`fact`, `preference`, `event`, …).
    pub kind: String,
    /// The subject entity (UUID).
    pub subject: String,
    /// The subject entity's canonical name, read with the statement; `null`
    /// when the subject is not an entity or no readable mention names it.
    pub subject_name: Option<String>,
    /// The subject entity's open kind (`person`, `organization`, `place`,
    /// `thing` or a detection label); `null` when it has none.
    pub subject_kind: Option<String>,
    /// The predicate.
    pub predicate: String,
    /// The object.
    pub object: StatementObjectDto,
    /// The object entity's canonical name, read with the statement; `null`
    /// when the object is not an entity or no readable mention names it.
    pub object_name: Option<String>,
    /// The object entity's open kind; `null` when the object is not an
    /// entity or the entity has none.
    pub object_kind: Option<String>,
    /// `positive` when the claim affirms its object; `negative` when it
    /// denies it: a value the subject does not hold (a replaced or ruled-out
    /// value), never to be read as the value the subject has.
    pub polarity: Polarity,
    /// Evidence memory IDs as decimal strings.
    pub evidence: Vec<String>,
    /// Confidence in `[0,1]`.
    pub confidence: f32,
    /// The claim's stored state: `current`, `superseded`, `contested`,
    /// `stale`, `unsupported`, `retracted`, `voided`, or `unspecified`.
    ///
    /// `contested` is the one that asks something of a caller: the cell's
    /// value is disputed, no claim in it is current, and every contesting
    /// claim carries it. Closing a contest means naming one of them as the
    /// survivor — never a choice the engine makes for you.
    ///
    /// Distinct from `tombstoned`, which is whether the row is deleted, and
    /// from `superseded_by`, which is one claim's link to its replacement.
    /// Read `unspecified` as "this server said nothing", never as `current`.
    pub state: &'static str,
    /// When the content happened (unix nanos); `null` when the claim states
    /// no instant.
    pub event_at_unix_nanos: Option<u64>,
    /// When an event happened as its source states it (`"T10:05"`,
    /// `"T10:05/T10:19"`, `"2026-12-21"`), whether or not it names an
    /// instant; `null` for a claim that is no event or states no time.
    pub event_time: Option<String>,
    /// Bi-temporal validity start (unix nanos); `null` when no start is
    /// stated.
    pub valid_from_unix_nanos: Option<u64>,
    /// Bi-temporal validity end (unix nanos); `null` when no end is stated.
    pub valid_to_unix_nanos: Option<u64>,
    /// The time each supporting assertion states and where its memory cites
    /// it; empty when no assertion projected the claim.
    pub assertion_times: Vec<CitedAssertionTimeDto>,
    /// Whether the statement is tombstoned.
    pub tombstoned: bool,

    // --- supersession + provenance ---------------------------------------
    //
    // A statement's history was invisible here: the read returned the head of
    // a chain with nothing to say it WAS a head, what it replaced, or what
    // replaced it. That was already thin — `follow_supersession` defaults to
    // true, so a caller asking for one id could silently be handed another —
    // and `POST /v1/statements/{id}/supersede` makes it untenable: a client
    // may now build a chain it cannot then read.
    /// Version within the supersession chain, 1-based.
    pub version: u32,
    /// The statement that replaced this one (UUID), or `null` if it is
    /// current.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub superseded_by: Option<String>,
    /// The statement this one replaced (UUID), or `null` if it is the first.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub supersedes: Option<String>,
    /// The first statement in the chain (UUID) — the stable identity of the
    /// claim across every revision of it.
    pub chain_root: String,
    /// Which extractor produced it (`0` = written directly).
    pub extractor_id: u32,
    /// When it was extracted (unix nanos).
    pub extracted_at_unix_nanos: u64,
    /// Schema version it was written against.
    pub schema_version: u32,
    /// When it was tombstoned (unix nanos; `0` = not tombstoned).
    pub tombstoned_at_unix_nanos: u64,
    /// Why it was tombstoned; `none` while it is live.
    pub tombstone_reason: TombstoneReasonDto,
}

/// Why Brain tombstoned a statement or relation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TombstoneReasonDto {
    /// Not tombstoned.
    None,
    /// The memory it was extracted from was forgotten.
    SourceMemoryForgotten,
    /// A caller retired it.
    UserRequest,
    /// A schema change invalidated it.
    SchemaInvalidation,
    /// Its extractor withdrew it.
    ExtractorRetraction,
    /// A caller retracted it; it is physically reclaimed after the grace period.
    Retract,
    /// It outlived its predicate's retention; it is physically reclaimed after
    /// the grace period.
    RetentionExpired,
    /// A reason this edge does not recognise.
    Unknown,
}

impl From<u8> for TombstoneReasonDto {
    fn from(raw: u8) -> Self {
        match raw {
            0 => Self::None,
            1 => Self::SourceMemoryForgotten,
            2 => Self::UserRequest,
            3 => Self::SchemaInvalidation,
            4 => Self::ExtractorRetraction,
            5 => Self::Retract,
            6 => Self::RetentionExpired,
            _ => Self::Unknown,
        }
    }
}

/// The audit reason a caller gives for retiring a statement or relation.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RetireReasonDto {
    /// The memory it was extracted from was forgotten.
    SourceMemoryForgotten,
    /// The caller is retiring it by hand.
    #[default]
    UserRequest,
    /// A schema change invalidated it.
    SchemaInvalidation,
    /// Its extractor withdrew it.
    ExtractorRetraction,
}

impl From<RetireReasonDto> for u8 {
    fn from(reason: RetireReasonDto) -> Self {
        match reason {
            RetireReasonDto::SourceMemoryForgotten => 1,
            RetireReasonDto::UserRequest => 2,
            RetireReasonDto::SchemaInvalidation => 3,
            RetireReasonDto::ExtractorRetraction => 4,
        }
    }
}

impl From<StatementView> for StatementDetailDto {
    fn from(v: StatementView) -> Self {
        let EvidenceRefWire::Inline(evidence) = v.evidence;
        Self {
            statement_id: UuidText::render(&v.statement_id),
            kind: statement_kind_str(v.kind),
            subject: UuidText::render(&v.subject),
            subject_name: v.subject_caption.name,
            subject_kind: v.subject_caption.kind,
            predicate: v.predicate,
            object: StatementObjectDto::from(v.object),
            object_name: v.object_caption.name,
            object_kind: v.object_caption.kind,
            polarity: v.polarity,
            evidence: evidence.iter().map(MemoryIdText::render).collect(),
            confidence: v.confidence,
            state: claim_state_str(v.state),
            event_at_unix_nanos: v.event_at_unix_nanos,
            event_time: v.event_time,
            valid_from_unix_nanos: v.valid_from_unix_nanos,
            valid_to_unix_nanos: v.valid_to_unix_nanos,
            assertion_times: v
                .assertion_times
                .into_iter()
                .map(CitedAssertionTimeDto::from)
                .collect(),
            tombstoned: v.tombstoned,
            version: v.version,
            superseded_by: optional_uuid(&v.superseded_by),
            supersedes: optional_uuid(&v.supersedes),
            chain_root: UuidText::render(&v.chain_root),
            extractor_id: v.extractor_id,
            extracted_at_unix_nanos: v.extracted_at_unix_nanos,
            schema_version: v.schema_version,
            tombstoned_at_unix_nanos: v.tombstoned_at_unix_nanos,
            tombstone_reason: TombstoneReasonDto::from(v.tombstone_reason),
        }
    }
}

/// An all-zero 16-byte id means "unset" on the wire, not "the nil UUID".
/// Rendering it as `00000000-...` would present absence as a real id.
fn optional_uuid(b: &[u8; 16]) -> Option<String> {
    (b != &[0u8; 16]).then(|| UuidText::render(b))
}

/// `GET /v1/statements/{id}` query parameters.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GetStatementQuery {
    /// Follow supersession to the current chain head (default `true`).
    #[serde(default = "default_follow_supersession")]
    pub follow_supersession: bool,
}

/// Build a wire `STATEMENT_GET` request from the path id and query.
pub fn get_request_from(
    id: &str,
    query: &GetStatementQuery,
) -> Result<StatementGetRequest, String> {
    Ok(StatementGetRequest {
        statement_id: UuidText::parse(id)?.bytes(),
        follow_supersession: query.follow_supersession,
        act_as: None,
    })
}

/// `GET /v1/statements` query parameters. All optional.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ListStatementsQuery {
    /// Subject entity id (UUID) filter; omitted → any subject.
    #[serde(default)]
    pub subject: Option<String>,
    /// Predicate filter; omitted → any predicate.
    #[serde(default)]
    pub predicate: String,
    /// Kind filter (`fact`, `preference`, …); omitted → any kind.
    #[serde(default)]
    pub kind: Option<String>,
    /// Minimum confidence (`0.0` = no floor).
    #[serde(default)]
    pub min_confidence: f32,
    /// Only current (non-superseded) statements (default `true`).
    #[serde(default = "default_follow_supersession")]
    pub only_current: bool,
    /// Include tombstoned statements (default `false`).
    #[serde(default)]
    pub include_tombstoned: bool,
    /// Page size; omitted → 100, clamped to `1..=1000`.
    pub limit: Option<u32>,
    /// Opaque keyset cursor (hex) from a previous page's `next_cursor`. The
    /// cursor is bound to the filters above, so they must be repeated
    /// unchanged on every page.
    #[serde(default)]
    pub cursor: Option<String>,
}

impl ListStatementsQuery {
    /// Build the wire request. `None` filters map to the wire's "no filter"
    /// sentinels (`[0;16]` subject, `0` kind byte).
    pub fn to_request(&self) -> Result<StatementListRequest, String> {
        let subject = match &self.subject {
            Some(s) if !s.trim().is_empty() => UuidText::parse(s)?.bytes(),
            _ => [0u8; 16],
        };
        let kind = match &self.kind {
            Some(k) if !k.trim().is_empty() => kind_list_filter_byte(k)?,
            _ => 0,
        };
        let limit =
            CountBound::new("limit", DEFAULT_LIST_LIMIT, MAX_LIST_LIMIT).resolve(self.limit)?;
        Ok(StatementListRequest {
            subject,
            predicate: self.predicate.clone(),
            kind,
            min_confidence: self.min_confidence,
            time_range_start_unix_nanos: 0,
            time_range_end_unix_nanos: 0,
            only_current: self.only_current,
            include_tombstoned: self.include_tombstoned,
            limit,
            cursor: match self.cursor.as_deref() {
                Some(c) if !c.is_empty() => Hex::decode(c)?,
                _ => Vec::new(),
            },
            act_as: None,
        })
    }
}

/// Split the streamed `STATEMENT_LIST` frames into the flattened views and the
/// page's resume cursor.
///
/// Split rather than folded straight into the DTO because the handler resolves
/// entity display names from the views before it can build one. The cursor is
/// the LAST frame's: earlier frames carry intermediate positions, and resuming
/// from one of those would replay rows this page already returned.
pub fn split_list_frames(
    frames: Vec<StatementListResponseFrame>,
) -> (Vec<StatementView>, Option<String>) {
    let next_cursor = frames
        .last()
        .filter(|f| !f.next_cursor.is_empty())
        .map(|f| Hex::encode(&f.next_cursor));
    (
        frames.into_iter().flat_map(|f| f.items).collect(),
        next_cursor,
    )
}

/// `GET /v1/statements` response: a page of statements plus its count.
#[derive(Debug, Serialize)]
pub struct ListStatementsResponseDto {
    /// The statements in this page.
    pub statements: Vec<StatementDetailDto>,
    /// Number of statements returned.
    pub count: usize,
    /// Cursor for the next page, omitted when the enumeration is exhausted.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
}

impl ListStatementsResponseDto {
    /// Assemble from the flattened `STATEMENT_LIST` views.
    pub fn from_views(views: Vec<StatementView>, next_cursor: Option<String>) -> Self {
        let statements: Vec<StatementDetailDto> =
            views.into_iter().map(StatementDetailDto::from).collect();
        let count = statements.len();
        Self {
            statements,
            count,
            next_cursor,
        }
    }
}

#[cfg(test)]
mod statement_tests {
    use super::*;

    #[test]
    fn a_repeating_time_value_is_its_rule_on_read_and_write() {
        let rule = "FREQ=WEEKLY;BYDAY=MO;BYHOUR=9;BYMINUTE=30";
        let json = serde_json::to_value(StatementValueDto::from(StatementValueWire::Time(
            rule.into(),
        )))
        .unwrap();
        assert_eq!(json, serde_json::json!({"type": "time", "value": rule}));
        let back: StatementValueDto = serde_json::from_value(json).unwrap();
        assert_eq!(
            StatementValueWire::try_from(back).unwrap(),
            StatementValueWire::Time(rule.into())
        );
    }

    #[test]
    fn list_query_maps_filters_and_sentinels() {
        let none = ListStatementsQuery {
            subject: None,
            predicate: String::new(),
            kind: None,
            min_confidence: 0.0,
            only_current: true,
            include_tombstoned: false,
            limit: None,
            cursor: None,
        };
        let req = none.to_request().unwrap();
        assert_eq!(req.subject, [0u8; 16]);
        assert_eq!(req.kind, 0);
        assert_eq!(req.limit, DEFAULT_LIST_LIMIT);
        assert!(req.only_current);

        let with = ListStatementsQuery {
            subject: Some("00000000-0000-0000-0000-000000000007".into()),
            predicate: "brain:likes".into(),
            kind: Some("preference".into()),
            min_confidence: 0.5,
            only_current: false,
            include_tombstoned: true,
            limit: Some(MAX_LIST_LIMIT),
            cursor: Some("2a00ff".into()),
        };
        let req = with.to_request().unwrap();
        assert_eq!(req.subject[15], 7);
        assert_eq!(req.kind, 2); // preference = storage 1 + 1
        assert_eq!(req.limit, MAX_LIST_LIMIT);
        assert!(!req.only_current);
        assert!(req.include_tombstoned);
        assert_eq!(req.cursor, vec![0x2a, 0x00, 0xff]); // hex-decoded

        // An out-of-range limit is refused, matching Brain's own 1..=1000.
        for bad in [0, MAX_LIST_LIMIT + 1] {
            let err = ListStatementsQuery {
                subject: None,
                predicate: String::new(),
                kind: None,
                min_confidence: 0.0,
                only_current: true,
                include_tombstoned: false,
                limit: Some(bad),
                cursor: None,
            }
            .to_request()
            .expect_err("an out-of-range limit must be refused");
            assert!(err.contains("limit"), "limit {bad} gave {err}");
        }

        // A malformed cursor is rejected rather than silently restarting the
        // enumeration from the top.
        assert!(
            ListStatementsQuery {
                subject: None,
                predicate: String::new(),
                kind: None,
                min_confidence: 0.0,
                only_current: true,
                include_tombstoned: false,
                limit: None,
                cursor: Some("zz".into()),
            }
            .to_request()
            .is_err()
        );
    }

    #[test]
    fn list_query_rejects_bad_kind_and_subject() {
        assert!(
            ListStatementsQuery {
                subject: None,
                predicate: String::new(),
                kind: Some("nonsense".into()),
                min_confidence: 0.0,
                only_current: true,
                include_tombstoned: false,
                limit: None,
                cursor: None,
            }
            .to_request()
            .is_err()
        );
        assert!(
            ListStatementsQuery {
                subject: Some("nope".into()),
                predicate: String::new(),
                kind: None,
                min_confidence: 0.0,
                only_current: true,
                include_tombstoned: false,
                limit: None,
                cursor: None,
            }
            .to_request()
            .is_err()
        );
    }

    #[test]
    fn get_request_defaults_follow_supersession() {
        let q = GetStatementQuery {
            follow_supersession: true,
        };
        let req = get_request_from("00000000-0000-0000-0000-000000000001", &q).unwrap();
        assert!(req.follow_supersession);
        assert_eq!(req.statement_id[15], 1);
        assert!(get_request_from("bad", &q).is_err());
    }

    #[test]
    fn object_value_serializes_tagged() {
        let entity = StatementObjectDto::from(StatementObjectWire::EntityRef([0x01u8; 16]));
        let json = serde_json::to_value(&entity).unwrap();
        assert_eq!(json["kind"], "entity");
        assert!(json["id"].as_str().unwrap().contains('-'));

        let value =
            StatementObjectDto::from(StatementObjectWire::Value(StatementValueWire::Integer(42)));
        let json = serde_json::to_value(&value).unwrap();
        assert_eq!(json["kind"], "value");
        assert_eq!(json["value"]["type"], "integer");
        assert_eq!(json["value"]["value"], 42);
    }
}

impl TryFrom<StatementValueDto> for StatementValueWire {
    type Error = String;

    /// A blob value that is not hex is refused.
    fn try_from(v: StatementValueDto) -> Result<Self, String> {
        Ok(match v {
            StatementValueDto::Text { value } => Self::Text(value),
            StatementValueDto::Integer { value } => Self::Integer(value),
            StatementValueDto::Float { value } => Self::Float(value),
            StatementValueDto::Bool { value } => Self::Bool(value),
            StatementValueDto::UnixNanos { value } => Self::UnixNanos(value),
            StatementValueDto::Blob { value } => {
                Self::Blob(Hex::decode(&value).map_err(|_| "a blob value must be hex".to_owned())?)
            }
            StatementValueDto::Time { value } => Self::Time(value),
        })
    }
}

impl StatementObjectDto {
    /// The wire form of this object.
    ///
    /// # Errors
    /// An id that is not a UUID (entity, statement) or not a 128-bit decimal
    /// (memory).
    pub fn to_wire(self) -> Result<StatementObjectWire, String> {
        Ok(match self {
            Self::Entity { id } => StatementObjectWire::EntityRef(UuidText::parse(&id)?.bytes()),
            Self::Value { value } => StatementObjectWire::Value(value.try_into()?),
            // Decimal in, matching what the read hands out.
            Self::Memory { id } => {
                StatementObjectWire::MemoryRef(MemoryIdText::parse(&id)?.be_bytes())
            }
            Self::Statement { id } => {
                StatementObjectWire::StatementRef(UuidText::parse(&id)?.bytes())
            }
        })
    }
}

// --- Authoring --------------------------------------------------------------
//
// Writing a claim directly, revising it, and retiring it. Reads were already
// here; without these a caller could only ever see what the extractor decided,
// never correct it.

/// `POST /v1/statements` body — assert a claim.
///
/// The temporal fields are the ones worth reading twice. `event_at` is when
/// the thing HAPPENED; `valid_from`/`valid_to` are when the claim is held to
/// be true. A meeting that happened on Monday and is believed from Tuesday
/// has different values for the two, and collapsing them is how bi-temporal
/// data stops being bi-temporal.
#[derive(Debug, Deserialize)]
pub struct CreateStatementBody {
    /// `fact` | `preference` | `event` | `attribute` | `relation` | `directive`.
    pub kind: String,
    /// The subject entity (UUID).
    pub subject: String,
    /// The predicate.
    pub predicate: String,
    /// The object — the same tagged shape a read returns.
    pub object: StatementObjectDto,
    /// Confidence in `[0,1]`. Defaults to certain.
    #[serde(default = "default_confidence")]
    pub confidence: f32,
    /// When the content happened (unix nanos). `0` = unset.
    #[serde(default)]
    pub event_at_unix_nanos: u64,
    /// Bi-temporal validity start (unix nanos). `0` = now, server-side.
    #[serde(default)]
    pub valid_from_unix_nanos: u64,
    /// Bi-temporal validity end (unix nanos). `0` = still valid.
    #[serde(default)]
    pub valid_to_unix_nanos: u64,
    /// Which extractor to attribute it to. `0` = written directly, which is
    /// what a statement asserted over HTTP is.
    #[serde(default)]
    pub extractor_id: u32,
    /// Schema version to write against. `0` = current.
    #[serde(default)]
    pub schema_version: u32,
    /// Session to attribute it to as a canonical decimal string.
    /// `"0"` = the default session.
    #[serde(default)]
    pub session_id: DecimalU64,
    /// Memory ids this claim rests on (128-bit decimal strings).
    #[serde(default)]
    pub evidence: Vec<String>,
}

const fn default_confidence() -> f32 {
    1.0
}

/// The 1-based storage byte for a statement kind.
fn kind_byte(raw: &str) -> Result<StatementKindWire, String> {
    Ok(match raw {
        "fact" => StatementKindWire::Fact,
        "preference" => StatementKindWire::Preference,
        "event" => StatementKindWire::Event,
        "attribute" => StatementKindWire::Attribute,
        "relation" => StatementKindWire::Relation,
        "directive" => StatementKindWire::Directive,
        other => return Err(format!("`{other}` is not a statement kind")),
    })
}

impl CreateStatementBody {
    /// Build the wire request.
    ///
    /// # Errors
    /// An unknown kind, an id that will not parse, a confidence outside
    /// `[0,1]`, a blank predicate, or a validity window that ends before it
    /// starts.
    pub fn to_request(self) -> Result<StatementCreateRequest, String> {
        let predicate = self.predicate.trim().to_owned();
        if predicate.is_empty() {
            return Err("predicate must not be blank".into());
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
            .map(|id| MemoryIdText::parse(id).map(MemoryIdText::be_bytes))
            .collect::<Result<Vec<_>, _>>()?;

        Ok(StatementCreateRequest {
            kind: kind_byte(&self.kind)?,
            subject: UuidText::parse(&self.subject)?.bytes(),
            predicate,
            object: self.object.to_wire()?,
            confidence: self.confidence,
            evidence: EvidenceRefWire::Inline(evidence),
            extractor_id: self.extractor_id,
            valid_from_unix_nanos: self.valid_from_unix_nanos,
            valid_to_unix_nanos: self.valid_to_unix_nanos,
            event_at_unix_nanos: self.event_at_unix_nanos,
            schema_version: self.schema_version,
            session_id: self.session_id.get(),

            act_as: None,
        })
    }
}

/// `POST /v1/statements/{id}/supersede` body — replace a claim with a revised
/// one, keeping both and the link between them.
///
/// The replacement is a whole statement rather than a patch, because a
/// revision that changed only the confidence and one that changed the object
/// are the same operation to the chain, and expressing one as a diff would
/// invite the other to be too.
#[derive(Debug, Deserialize)]
pub struct SupersedeStatementBody {
    /// The replacement claim.
    #[serde(flatten)]
    pub statement: CreateStatementBody,
}

impl SupersedeStatementBody {
    /// Build the wire request replacing `old_id`.
    ///
    /// # Errors
    /// The old id is not a UUID, or the replacement claim is invalid.
    pub fn to_request(self, old_id: &str) -> Result<StatementSupersedeRequest, String> {
        Ok(StatementSupersedeRequest {
            old_statement_id: UuidText::parse(old_id)?.bytes(),
            new_statement: self.statement.to_request()?,

            act_as: None,
        })
    }
}

/// `DELETE /v1/statements/{id}` and `POST /v1/statements/{id}/retract` query.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StatementRetireQuery {
    /// Why the row was retired; `user_request` when omitted.
    #[serde(default)]
    pub reason: RetireReasonDto,
    /// A human note kept alongside it.
    #[serde(default)]
    pub message: Option<String>,
}

impl StatementRetireQuery {
    /// Build the wire tombstone request for `id`.
    ///
    /// # Errors
    /// The id is not a UUID.
    pub fn to_tombstone(&self, id: &str) -> Result<StatementTombstoneRequest, String> {
        Ok(StatementTombstoneRequest {
            statement_id: UuidText::parse(id)?.bytes(),
            reason: self.reason.into(),
            reason_message: self.message.clone().unwrap_or_default(),

            act_as: None,
        })
    }

    /// Build the wire retract request for `id`.
    ///
    /// # Errors
    /// The id is not a UUID.
    pub fn to_retract(&self, id: &str) -> Result<StatementRetractRequest, String> {
        Ok(StatementRetractRequest {
            statement_id: UuidText::parse(id)?.bytes(),
            reason: self.reason.into(),
            reason_message: self.message.clone().unwrap_or_default(),

            act_as: None,
        })
    }
}

/// `POST /v1/statements` response.
#[derive(Debug, Serialize)]
pub struct CreateStatementResponseDto {
    /// The new statement's id (UUID).
    pub statement_id: String,
    /// A statement this one automatically superseded (UUID), when Brain
    /// recognised it as a revision of an existing claim — or `null`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub auto_superseded: Option<String>,
    /// The chain this claim belongs to (UUID) — its stable identity across
    /// revisions.
    pub chain_root: String,
}

impl From<StatementCreateResponse> for CreateStatementResponseDto {
    fn from(r: StatementCreateResponse) -> Self {
        Self {
            statement_id: UuidText::render(&r.statement_id),
            auto_superseded: optional_uuid(&r.auto_superseded),
            chain_root: UuidText::render(&r.chain_root),
        }
    }
}

/// `POST /v1/statements/{id}/supersede` response.
#[derive(Debug, Serialize)]
pub struct SupersedeStatementResponseDto {
    /// The replacement's id (UUID).
    pub new_statement_id: String,
    /// The chain both versions belong to (UUID).
    pub chain_root: String,
    /// The replacement's version within that chain.
    pub version: u32,
}

impl From<StatementSupersedeResponse> for SupersedeStatementResponseDto {
    fn from(r: StatementSupersedeResponse) -> Self {
        Self {
            new_statement_id: UuidText::render(&r.new_statement_id),
            chain_root: UuidText::render(&r.chain_root),
            version: r.version,
        }
    }
}

/// `DELETE /v1/statements/{id}` response.
#[derive(Debug, Serialize)]
pub struct TombstoneStatementResponseDto {
    /// When the tombstone took effect (unix nanos).
    pub tombstoned_at_unix_nanos: u64,
}

impl From<StatementTombstoneResponse> for TombstoneStatementResponseDto {
    fn from(r: StatementTombstoneResponse) -> Self {
        Self {
            tombstoned_at_unix_nanos: r.tombstoned_at_unix_nanos,
        }
    }
}

/// `POST /v1/statements/{id}/retract` response.
///
/// A retraction is stronger than a tombstone: the claim is not merely retired,
/// it is withdrawn, and `will_zero_at_unix_nanos` is when the content itself
/// is scheduled to be zeroed.
#[derive(Debug, Serialize)]
pub struct RetractStatementResponseDto {
    /// When the retraction took effect (unix nanos).
    pub retracted_at_unix_nanos: u64,
    /// When the content is scheduled to be zeroed (unix nanos).
    pub will_zero_at_unix_nanos: u64,
}

impl From<StatementRetractResponse> for RetractStatementResponseDto {
    fn from(r: StatementRetractResponse) -> Self {
        Self {
            retracted_at_unix_nanos: r.retracted_at_unix_nanos,
            will_zero_at_unix_nanos: r.will_zero_at_unix_nanos,
        }
    }
}

/// `GET /v1/statements/{id}/history` query.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StatementHistoryQuery {
    /// Include tombstoned versions. Off by default: the usual question is
    /// "how did this claim change", not "what was retired".
    #[serde(default)]
    pub include_tombstoned: bool,
    /// Page size.
    #[serde(default)]
    pub limit: Option<u32>,
    /// Opaque keyset cursor from the previous page, lowercase hex.
    #[serde(default)]
    pub cursor: Option<String>,
}

impl StatementHistoryQuery {
    /// Build the wire request for the chain anchored at `id`.
    ///
    /// # Errors
    /// The id is not a UUID, or the cursor is not hex.
    pub fn to_request(&self, id: &str) -> Result<StatementHistoryRequest, String> {
        Ok(StatementHistoryRequest {
            anchor_id: UuidText::parse(id)?.bytes(),
            include_tombstoned: self.include_tombstoned,
            limit: CountBound::new("limit", DEFAULT_LIST_LIMIT, MAX_LIST_LIMIT)
                .resolve(self.limit)?,
            cursor: match self.cursor.as_deref() {
                Some(c) => Hex::decode(c)?,
                None => Vec::new(),
            },
            act_as: None,
        })
    }
}

/// `GET /v1/statements/{id}/history` response — every version of one claim.
#[derive(Debug, Serialize)]
pub struct StatementHistoryResponseDto {
    /// The versions, oldest first.
    pub items: Vec<StatementDetailDto>,
    /// The chain's stable identity (UUID).
    pub chain_root: String,
    /// How many versions exist in total, across every page.
    pub total_versions: u32,
    /// Cursor for the next page, or `null` on the last one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
}

impl StatementHistoryResponseDto {
    /// Fold the streamed frames into one page.
    #[must_use]
    pub fn from_frames(frames: Vec<StatementHistoryResponseFrame>) -> Self {
        let chain_root = frames
            .first()
            .map(|f| UuidText::render(&f.chain_root))
            .unwrap_or_default();
        let total_versions = frames.first().map_or(0, |f| f.total_versions);
        // The cursor that matters is the LAST frame's: earlier frames carry
        // intermediate positions, and resuming from one of those would replay
        // rows this page already returned.
        let next_cursor = frames
            .last()
            .filter(|f| !f.next_cursor.is_empty())
            .map(|f| Hex::encode(&f.next_cursor));
        Self {
            items: frames
                .into_iter()
                .flat_map(|f| f.items)
                .map(StatementDetailDto::from)
                .collect(),
            chain_root,
            total_versions,
            next_cursor,
        }
    }
}

#[cfg(test)]
mod statement_authoring_tests {
    use super::*;

    #[test]
    fn create_maps_a_canonical_decimal_session_id() {
        let body_json = |id: &str| {
            format!(
                r#"{{"kind":"fact","subject":"{SUBJ}","predicate":"works_at","object":{{"kind":"memory","id":"5"}},"session_id":{id}}}"#
            )
        };
        let body: CreateStatementBody =
            serde_json::from_str(&body_json(r#""9007199254740993""#)).unwrap();
        let req = body.to_request().unwrap();
        assert_eq!(req.session_id, 9_007_199_254_740_993);
        assert!(req.act_as.is_none());
    }

    #[test]
    fn create_refuses_invalid_session_ids() {
        for id in ["7", r#""07""#] {
            let json = format!(
                r#"{{"kind":"fact","subject":"{SUBJ}","predicate":"works_at","object":{{"kind":"memory","id":"5"}},"session_id":{id}}}"#
            );
            assert!(
                serde_json::from_str::<CreateStatementBody>(&json).is_err(),
                "{json}"
            );
        }
    }

    const SUBJ: &str = "019faf38-50c7-7820-9048-980d79a1aa27";
    const SID: &str = "019faf38-50f1-7202-a06f-fc1813453d61";

    fn body() -> CreateStatementBody {
        CreateStatementBody {
            kind: "fact".into(),
            subject: SUBJ.into(),
            predicate: "works_at".into(),
            object: StatementObjectDto::Value {
                value: StatementValueDto::Text {
                    value: "Arc".into(),
                },
            },
            confidence: 1.0,
            event_at_unix_nanos: 0,
            valid_from_unix_nanos: 0,
            valid_to_unix_nanos: 0,
            extractor_id: 0,
            schema_version: 0,
            session_id: DecimalU64::default(),
            evidence: Vec::new(),
        }
    }

    #[test]
    fn a_memory_object_round_trips_as_a_decimal_id() {
        // THE bug this fixed: the read rendered a memory object's id as a
        // UUID, which no route that takes a memory id could parse. Read and
        // write now agree, so a read feeds straight back into a write.
        let wire = StatementObjectWire::MemoryRef(5u128.to_be_bytes());
        let dto = StatementObjectDto::from(wire);
        let StatementObjectDto::Memory { ref id } = dto else {
            panic!("expected a memory object");
        };
        assert_eq!(id, "5", "decimal, as every other memory id in the contract");
        let back = dto.to_wire().unwrap();
        assert_eq!(back, StatementObjectWire::MemoryRef(5u128.to_be_bytes()));
    }

    #[test]
    fn entity_and_statement_objects_stay_uuids() {
        for wire in [
            StatementObjectWire::EntityRef([2u8; 16]),
            StatementObjectWire::StatementRef([3u8; 16]),
        ] {
            let dto = StatementObjectDto::from(wire.clone());
            let json = serde_json::to_value(&dto).unwrap();
            assert!(json["id"].as_str().unwrap().contains('-'));
            assert_eq!(dto.to_wire().unwrap(), wire);
        }
    }

    #[test]
    fn every_scalar_value_type_round_trips() {
        for v in [
            StatementValueWire::Text("t".into()),
            StatementValueWire::Integer(-3),
            StatementValueWire::Float(1.5),
            StatementValueWire::Bool(true),
            StatementValueWire::UnixNanos(9),
            StatementValueWire::Blob(vec![1, 2]),
        ] {
            let dto = StatementValueDto::from(v.clone());
            assert_eq!(StatementValueWire::try_from(dto).unwrap(), v);
        }
    }

    #[test]
    fn a_blob_value_is_hex_both_ways() {
        let dto = StatementValueDto::from(StatementValueWire::Blob(vec![0x01, 0xab]));
        assert_eq!(
            serde_json::to_value(&dto).unwrap(),
            serde_json::json!({"type": "blob", "value": "01ab"})
        );
        assert!(
            StatementValueWire::try_from(StatementValueDto::Blob { value: "zz".into() }).is_err()
        );
    }

    #[test]
    fn create_maps_kind_evidence_and_defaults() {
        let req = CreateStatementBody {
            kind: "preference".into(),
            evidence: vec!["7".into(), "9".into()],
            ..body()
        }
        .to_request()
        .unwrap();
        assert_eq!(req.kind, StatementKindWire::Preference);
        // One variant on the wire, so this binding is total.
        let EvidenceRefWire::Inline(ids) = req.evidence;
        assert_eq!(ids.len(), 2);
        assert_eq!(u128::from_be_bytes(ids[0]), 7);
        assert!(req.act_as.is_none());
    }

    #[test]
    fn create_rejects_what_the_wire_would_accept_silently() {
        assert!(
            CreateStatementBody {
                predicate: "  ".into(),
                ..body()
            }
            .to_request()
            .is_err(),
            "blank predicate"
        );
        assert!(
            CreateStatementBody {
                kind: "vibes".into(),
                ..body()
            }
            .to_request()
            .is_err(),
            "unknown kind"
        );
        assert!(
            CreateStatementBody {
                confidence: 2.0,
                ..body()
            }
            .to_request()
            .is_err(),
            "confidence above 1.0"
        );
        assert!(
            CreateStatementBody {
                valid_from_unix_nanos: 100,
                valid_to_unix_nanos: 50,
                ..body()
            }
            .to_request()
            .is_err(),
            "a window that ends before it starts"
        );
    }

    #[test]
    fn a_zero_valid_to_means_still_valid_not_a_backwards_window() {
        let req = CreateStatementBody {
            valid_from_unix_nanos: 100,
            valid_to_unix_nanos: 0,
            ..body()
        }
        .to_request()
        .unwrap();
        assert_eq!(req.valid_to_unix_nanos, 0);
    }

    #[test]
    fn supersede_nests_a_whole_replacement_under_the_old_id() {
        let req = SupersedeStatementBody { statement: body() }
            .to_request(SID)
            .unwrap();
        assert_eq!(req.old_statement_id[15], 0x61);
        assert_eq!(req.new_statement.predicate, "works_at");
    }

    #[test]
    fn retire_carries_the_reason_to_both_verbs() {
        let q = StatementRetireQuery {
            reason: RetireReasonDto::SchemaInvalidation,
            message: Some("wrong".into()),
        };
        let t = q.to_tombstone(SID).unwrap();
        let r = q.to_retract(SID).unwrap();
        assert_eq!((t.reason, t.reason_message.as_str()), (3, "wrong"));
        assert_eq!((r.reason, r.reason_message.as_str()), (3, "wrong"));
    }

    #[test]
    fn an_unset_chain_link_is_absent_not_the_nil_uuid() {
        // All-zero means "unset" on the wire; rendering it would present
        // absence as a real id a caller could then go and fetch.
        assert!(optional_uuid(&[0u8; 16]).is_none());
        assert!(optional_uuid(&[1u8; 16]).is_some());
    }

    #[test]
    fn history_folds_frames_and_takes_the_last_cursor() {
        let frame = |cursor: Vec<u8>, n: usize| StatementHistoryResponseFrame {
            items: (0..n)
                .map(|_| StatementView {
                    statement_id: [1u8; 16],
                    kind: StatementKindWire::Fact,
                    subject: [2u8; 16],
                    subject_pending_audit_id: [0u8; 16],
                    predicate: "p".into(),
                    object: StatementObjectWire::Value(StatementValueWire::Bool(true)),
                    subject_caption: brain_db_sdk::wire::types::EntityCaptionWire::default(),
                    object_caption: brain_db_sdk::wire::types::EntityCaptionWire::default(),
                    polarity: Polarity::Positive,
                    confidence: 1.0,
                    evidence: EvidenceRefWire::Inline(vec![]),
                    extractor_id: 0,
                    extracted_at_unix_nanos: 0,
                    schema_version: 0,
                    valid_from_unix_nanos: None,
                    valid_to_unix_nanos: None,
                    event_at_unix_nanos: None,
                    assertion_times: Vec::new(),
                    event_time: None,
                    version: 1,
                    superseded_by: [0u8; 16],
                    supersedes: [0u8; 16],
                    chain_root: [9u8; 16],
                    tombstoned: false,
                    tombstoned_at_unix_nanos: 0,
                    tombstone_reason: 0,
                    flags: 0,
                    is_stateful: false,
                    state: ClaimStateWire::Current,
                })
                .collect(),
            chain_root: [9u8; 16],
            total_versions: 3,
            next_cursor: cursor,
            is_final: false,
        };
        let page = StatementHistoryResponseDto::from_frames(vec![
            frame(vec![0x01], 2),
            frame(vec![0x02], 1),
        ]);
        assert_eq!(page.items.len(), 3, "frames are flattened");
        assert_eq!(page.total_versions, 3);
        // An earlier frame's cursor would replay rows this page returned.
        assert_eq!(page.next_cursor.as_deref(), Some("02"));
    }

    #[test]
    fn a_final_page_has_no_cursor() {
        let page = StatementHistoryResponseDto::from_frames(vec![]);
        assert!(page.next_cursor.is_none());
        assert!(page.items.is_empty());
    }

    fn statement_view(evidence: Vec<[u8; 16]>) -> StatementView {
        StatementView {
            statement_id: [1u8; 16],
            kind: StatementKindWire::Fact,
            subject: [2u8; 16],
            subject_pending_audit_id: [0u8; 16],
            predicate: "p".into(),
            object: StatementObjectWire::Value(StatementValueWire::Bool(true)),
            subject_caption: brain_db_sdk::wire::types::EntityCaptionWire::default(),
            object_caption: brain_db_sdk::wire::types::EntityCaptionWire::default(),
            polarity: Polarity::Positive,
            confidence: 1.0,
            evidence: EvidenceRefWire::Inline(evidence),
            extractor_id: 0,
            extracted_at_unix_nanos: 0,
            schema_version: 0,
            valid_from_unix_nanos: None,
            valid_to_unix_nanos: None,
            event_at_unix_nanos: None,
            assertion_times: Vec::new(),
            event_time: None,
            version: 1,
            superseded_by: [0u8; 16],
            supersedes: [0u8; 16],
            chain_root: [9u8; 16],
            tombstoned: false,
            tombstoned_at_unix_nanos: 0,
            tombstone_reason: 0,
            flags: 0,
            is_stateful: false,
            state: ClaimStateWire::Current,
        }
    }

    #[test]
    fn statement_detail_carries_evidence() {
        let empty = StatementDetailDto::from(statement_view(vec![]));
        assert_eq!(
            serde_json::to_value(empty).unwrap()["evidence"],
            serde_json::json!([])
        );

        let populated =
            StatementDetailDto::from(statement_view(vec![42u128.to_be_bytes(), [255; 16]]));
        assert_eq!(
            serde_json::to_value(populated).unwrap()["evidence"],
            serde_json::json!(["42", "340282366920938463463374607431768211455"])
        );
    }

    #[test]
    fn list_frames_split_into_views_and_the_tail_cursor() {
        let view = statement_view(vec![]);
        let frame = |cursor: Vec<u8>, is_final: bool| StatementListResponseFrame {
            items: vec![view.clone()],
            next_cursor: cursor,
            cumulative_count: 1,
            is_final,
        };
        let (views, next) =
            split_list_frames(vec![frame(vec![0x01], false), frame(vec![0x02], true)]);
        assert_eq!(views.len(), 2);
        // An earlier frame's cursor would replay rows this page returned.
        assert_eq!(next.as_deref(), Some("02"));

        let (_, exhausted) = split_list_frames(vec![frame(Vec::new(), true)]);
        assert!(exhausted.is_none());
    }
}
