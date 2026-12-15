//! Memory verbs: encode / recall / forget.

// The DTOs below mirror the HTTP contract one-for-one: the JSON field names are
// the API, and `tools/http_manifest.py` emits every one of them — with its type
// and serde attributes — into `contract/http-routes.json`, which the three SDK
// clients are checked against. A doc comment on each of ~312 fields would
// restate the field name; the ones that carry meaning beyond their name have
// one written below.
#![allow(missing_docs)]

use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use brain_db_sdk::wire::types::{
    AnchorOffsetView, AnchorRelation, AssertionFallbackView, AssertionFillerView,
    AssertionInspectRow, AssertionInspectView, AssertionKind, AssertionLinkView,
    AssertionPredicateView, AssertionTimeAnchorView, AssertionTimeBound, AssertionTimeView,
    AssertionValueView, Attachment, AttributionAgent, AttributionBasis, AttributionView, Audience,
    Citation, CivilDateTime, CreatedAt, LinkKind, Modality, Polarity, PromotedAssertion,
    PromotedTime, QuantityOfView, QuantityRefView, QuantitySpans, QuantityUnit, QuantityValue,
    QuantityView, QuestionView, Recurrence, SegmentSource, Source, SourceContext, Span,
    StructuralSlot, TimePoint, TimePrecision, Zone,
};
use brain_db_sdk::wire::types::{
    AnswerShapeWire, ClaimStateWire, ClaimView, EdgeDirectionWire, EdgeView, EmptyReasonWire,
    EncodeGraphEdge, EncodeGraphNode, EncodeResponse, EncodeStageArtifact, EncodeStageGraph,
    EncodeStageKeywordField, EncodeStageRecord, EncodeTrace, EncodeTraceArtifacts,
    EncodeTraceStage, EncodeTraceStageStatus, EncodeVectorDirectRequest, ForgetResponse,
    MatchedStatement, MaterializeProceduralRequest, MaterializeProceduralResponse, MemoryEdgeWire,
    MemoryInspectResponse, MemoryKindWire, MemoryListDirWire, MemoryListItem, MemoryListRequest,
    MemoryListSortWire, MemoryListTimeAxisWire, MemoryResult, RankedItemKindWire,
    RecallCandidateKind, RecallResponseFrame as RecallResponseFrameWire, RecallScopeWire,
    RecallTrace, RecallTraceAssembly, RecallTraceCoverage, RecallTraceDiagnostics,
    RecallTraceDropReason, RecallTraceDroppedId, RecallTraceFilterChain,
    RecallTraceProjectorDropCause, RecallTraceReadStrategy, RecallTraceResolutionOutcome,
    RecallTraceRetrieverStatus, ResolvedCell, RetrieverNameWire, ShapeDispositionWire, StageKind,
    TraceModality, WaitMode, WantWire, WireMemoryId,
};
use brain_db_sdk::wire::types::{
    EnrichedEntity as WireEnrichedEntity, EnrichedRelation as WireEnrichedRelation,
    EnrichedStatement as WireEnrichedStatement, GraphEnrichment as WireGraphEnrichment,
};
use brain_db_sdk::wire::types::{InspectCollectionKey, InspectCursor, MemoryInspectRequest};
use serde::{Deserialize, Deserializer, Serialize, Serializer, de};

use crate::error::ApiError;
use crate::port::space_names::SpaceNames;

use super::receipt::{AssertionIdDto, DerivationReceiptDto, InspectPageDto, InspectReceiptDto};
use super::{hex_decode, hex_encode, parse_memory_id, uuid_string};

// ---- names ----------------------------------------------------------------
//
// Every enumerated value on these routes is a lowercase snake_case name. A
// response value this build does not recognise is `unknown`; a request accepts
// exactly the names listed, and `unknown` is never a request value.

/// A memory's kind.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MemoryKindDto {
    Episodic,
    Semantic,
    Consolidated,
    Unknown,
}

impl From<MemoryKindWire> for MemoryKindDto {
    fn from(kind: MemoryKindWire) -> Self {
        match kind {
            MemoryKindWire::Episodic => Self::Episodic,
            MemoryKindWire::Semantic => Self::Semantic,
            MemoryKindWire::Consolidated => Self::Consolidated,
        }
    }
}

impl MemoryKindDto {
    /// The kind behind a stored kind byte.
    #[must_use]
    pub fn from_byte(byte: u8) -> Self {
        match byte {
            0 => Self::Episodic,
            1 => Self::Semantic,
            2 => Self::Consolidated,
            _ => Self::Unknown,
        }
    }
}

impl TryFrom<MemoryKindDto> for MemoryKindWire {
    type Error = String;

    fn try_from(kind: MemoryKindDto) -> Result<Self, Self::Error> {
        match kind {
            MemoryKindDto::Episodic => Ok(Self::Episodic),
            MemoryKindDto::Semantic => Ok(Self::Semantic),
            MemoryKindDto::Consolidated => Ok(Self::Consolidated),
            MemoryKindDto::Unknown => Err("`unknown` is not a memory kind".into()),
        }
    }
}

/// A memory's lifecycle state.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum MemoryStateDto {
    Active,
    Tombstoned,
    Unknown,
}

impl MemoryStateDto {
    /// The state behind a stored state byte.
    #[must_use]
    pub fn from_byte(byte: u8) -> Self {
        match byte {
            0 => Self::Active,
            1 => Self::Tombstoned,
            _ => Self::Unknown,
        }
    }
}

/// How long `POST /v1/memories` waits: `ack` returns once the memory is
/// durable, `derived` also waits for its derivation stages and returns their
/// trace.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WaitModeDto {
    #[default]
    Ack,
    Derived,
}

impl From<WaitModeDto> for WaitMode {
    fn from(wait: WaitModeDto) -> Self {
        match wait {
            WaitModeDto::Ack => Self::Ack,
            WaitModeDto::Derived => Self::Derived,
        }
    }
}

/// A derivation stage still to run after the write was acknowledged.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum StageKindDto {
    AutoEdge,
    TemporalEdge,
    Extractor,
}

impl From<StageKind> for StageKindDto {
    fn from(stage: StageKind) -> Self {
        match stage {
            StageKind::AutoEdge => Self::AutoEdge,
            StageKind::TemporalEdge => Self::TemporalEdge,
            StageKind::Extractor => Self::Extractor,
        }
    }
}

/// The requested read scope for recall.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RecallScopeDto {
    /// Read the caller's exact space.
    Space,
    /// Refused by Brain with InvalidArgument.
    Namespace,
}

impl From<RecallScopeDto> for RecallScopeWire {
    fn from(scope: RecallScopeDto) -> Self {
        match scope {
            RecallScopeDto::Space => Self::Space,
            RecallScopeDto::Namespace => Self::Namespace,
        }
    }
}

/// The answer shape a recall asks for.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WantDto {
    Singular,
    Set,
    Scalar,
    Passages,
}

impl From<WantDto> for WantWire {
    fn from(want: WantDto) -> Self {
        match want {
            WantDto::Singular => Self::Singular,
            WantDto::Set => Self::Set,
            WantDto::Scalar => Self::Scalar,
            WantDto::Passages => Self::Passages,
        }
    }
}

/// A retriever lane.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RetrieverNameDto {
    Semantic,
    Lexical,
    Graph,
    Statement,
}

impl From<RetrieverNameWire> for RetrieverNameDto {
    fn from(lane: RetrieverNameWire) -> Self {
        match lane {
            RetrieverNameWire::Semantic => Self::Semantic,
            RetrieverNameWire::Lexical => Self::Lexical,
            RetrieverNameWire::Graph => Self::Graph,
            RetrieverNameWire::Statement => Self::Statement,
        }
    }
}

/// A claim's stored state.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ClaimStateDto {
    Current,
    Superseded,
    Contested,
    Stale,
    Unsupported,
    Retracted,
    Voided,
    Unspecified,
}

impl From<ClaimStateWire> for ClaimStateDto {
    fn from(state: ClaimStateWire) -> Self {
        match state {
            ClaimStateWire::Current => Self::Current,
            ClaimStateWire::Superseded => Self::Superseded,
            ClaimStateWire::Contested => Self::Contested,
            ClaimStateWire::Stale => Self::Stale,
            ClaimStateWire::Unsupported => Self::Unsupported,
            ClaimStateWire::Retracted => Self::Retracted,
            ClaimStateWire::Voided => Self::Voided,
            ClaimStateWire::Unspecified => Self::Unspecified,
        }
    }
}

/// A claim's trust tier, lowest first. Moving a claim's currency requires the
/// highest tier present in its cell.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TrustTierDto {
    Reported,
    Observed,
    Asserted,
    Curated,
    Unknown,
}

impl TrustTierDto {
    /// The tier behind a stored tier byte.
    #[must_use]
    pub fn from_byte(byte: u8) -> Self {
        match byte {
            0 => Self::Reported,
            1 => Self::Observed,
            2 => Self::Asserted,
            3 => Self::Curated,
            _ => Self::Unknown,
        }
    }
}

/// Whether a declared `want` shaped the answer.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ShapeDispositionDto {
    NotDeclared,
    Honoured,
    Displaced,
}

impl From<ShapeDispositionWire> for ShapeDispositionDto {
    fn from(d: ShapeDispositionWire) -> Self {
        match d {
            ShapeDispositionWire::NotDeclared => Self::NotDeclared,
            ShapeDispositionWire::Honoured => Self::Honoured,
            ShapeDispositionWire::Displaced => Self::Displaced,
        }
    }
}

/// Why an `empty` answer is empty.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum EmptyReasonDto {
    NoCell,
    NoCurrentClaim,
    NotInForce,
}

impl From<EmptyReasonWire> for EmptyReasonDto {
    fn from(r: EmptyReasonWire) -> Self {
        match r {
            EmptyReasonWire::NoCell => Self::NoCell,
            EmptyReasonWire::NoCurrentClaim => Self::NoCurrentClaim,
            EmptyReasonWire::NotInForce => Self::NotInForce,
        }
    }
}

/// The order `GET /v1/memories` walks.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MemoryListSortDto {
    Created,
    Salience,
    Occurred,
    LastAccessed,
}

impl From<MemoryListSortDto> for MemoryListSortWire {
    fn from(sort: MemoryListSortDto) -> Self {
        match sort {
            MemoryListSortDto::Created => Self::Created,
            MemoryListSortDto::Salience => Self::Salience,
            MemoryListSortDto::Occurred => Self::Occurred,
            MemoryListSortDto::LastAccessed => Self::LastAccessed,
        }
    }
}

/// The time axis `from_unix_nanos` / `to_unix_nanos` bound.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MemoryListTimeAxisDto {
    Created,
    Occurred,
}

impl From<MemoryListTimeAxisDto> for MemoryListTimeAxisWire {
    fn from(axis: MemoryListTimeAxisDto) -> Self {
        match axis {
            MemoryListTimeAxisDto::Created => Self::Created,
            MemoryListTimeAxisDto::Occurred => Self::Occurred,
        }
    }
}

/// Provenance supplied separately from the memory text.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SourceContextDto {
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_created_at"
    )]
    pub created_at: Option<CreatedAtDto>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub creator: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub submitter: Option<String>,
    #[serde(
        default,
        skip_serializing_if = "Vec::is_empty",
        deserialize_with = "deserialize_source_rows::<_, _, 4096>"
    )]
    pub audience: Vec<Audience>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<Source>,
    #[serde(
        default,
        skip_serializing_if = "Vec::is_empty",
        deserialize_with = "deserialize_source_rows::<_, _, 16>"
    )]
    pub attachments: Vec<Attachment>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_lang"
    )]
    pub lang: Option<Box<str>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub region: Option<Box<str>>,
    #[serde(default, deserialize_with = "deserialize_source_rows::<_, _, 4096>")]
    pub segments: Vec<SegmentSourceDto>,
}

impl From<SourceContextDto> for SourceContext {
    fn from(source: SourceContextDto) -> Self {
        Self {
            created_at: source.created_at.map(Into::into),
            creator: source.creator,
            submitter: source.submitter,
            audience: source.audience,
            source: source.source,
            attachments: source.attachments,
            lang: source.lang,
            region: source.region,
            segments: source.segments.into_iter().map(Into::into).collect(),
        }
    }
}

impl From<SourceContext> for SourceContextDto {
    fn from(source: SourceContext) -> Self {
        Self {
            created_at: source.created_at.map(Into::into),
            creator: source.creator,
            submitter: source.submitter,
            audience: source.audience,
            source: source.source,
            attachments: source.attachments,
            lang: source.lang,
            region: source.region,
            segments: source.segments.into_iter().map(Into::into).collect(),
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SegmentSourceDto {
    span: Span,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_created_at"
    )]
    created_at: Option<CreatedAtDto>,
    #[serde(skip_serializing_if = "Option::is_none")]
    creator: Option<String>,
}

impl From<SegmentSourceDto> for SegmentSource {
    fn from(segment: SegmentSourceDto) -> Self {
        Self {
            span: segment.span,
            created_at: segment.created_at.map(Into::into),
            creator: segment.creator,
        }
    }
}

impl From<SegmentSource> for SegmentSourceDto {
    fn from(segment: SegmentSource) -> Self {
        Self {
            span: segment.span,
            created_at: segment.created_at.map(Into::into),
            creator: segment.creator,
        }
    }
}

/// The source's clock reading and supplied precision.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreatedAtDto {
    #[serde(with = "TimePointDto")]
    value: TimePoint,
    #[serde(with = "TimePrecisionDto")]
    precision: TimePrecision,
    #[serde(skip_serializing_if = "Option::is_none")]
    zone: Option<Zone>,
}

impl From<CreatedAtDto> for CreatedAt {
    fn from(time: CreatedAtDto) -> Self {
        Self {
            value: time.value,
            precision: time.precision,
            zone: time.zone,
        }
    }
}

impl From<CreatedAt> for CreatedAtDto {
    fn from(time: CreatedAt) -> Self {
        Self {
            value: time.value,
            precision: time.precision,
            zone: time.zone,
        }
    }
}

#[derive(Serialize, Deserialize)]
#[serde(remote = "TimePoint", rename_all = "snake_case")]
enum TimePointDto {
    Instant(
        #[serde(
            serialize_with = "serialize_nanos",
            deserialize_with = "deserialize_nanos"
        )]
        i128,
    ),
    Civil(#[serde(deserialize_with = "deserialize_civil")] CivilDateTime),
}

fn deserialize_created_at<'de, D: Deserializer<'de>>(
    decoder: D,
) -> Result<Option<CreatedAtDto>, D::Error> {
    let time = Option::<CreatedAtDto>::deserialize(decoder)?;
    if let Some(CreatedAtDto {
        value,
        zone,
        precision,
    }) = &time
    {
        if !precision.is_creation_precision() {
            return Err(de::Error::custom(
                "created_at requires a definite precision",
            ));
        }
        match (value, zone) {
            (TimePoint::Instant(_), Some(Zone::Floating)) => {
                return Err(de::Error::custom("an instant cannot have a floating zone"));
            }
            (_, Some(Zone::Iana(name))) if !is_zone_name(name) => {
                return Err(de::Error::custom("invalid IANA zone identifier"));
            }
            _ => {}
        }
    }
    Ok(time)
}

fn is_zone_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 255
        && name.split('/').all(|part| {
            let mut bytes = part.bytes();
            !matches!(part, "." | "..")
                && bytes
                    .next()
                    .is_some_and(|byte| byte.is_ascii_alphabetic() || matches!(byte, b'.' | b'_'))
                && bytes.all(|byte| {
                    byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-' | b'+')
                })
        })
}

fn deserialize_source_rows<'de, D: Deserializer<'de>, T: Deserialize<'de>, const LIMIT: usize>(
    decoder: D,
) -> Result<Vec<T>, D::Error> {
    struct Rows<T, const LIMIT: usize>(std::marker::PhantomData<T>);

    impl<'de, T: Deserialize<'de>, const LIMIT: usize> de::Visitor<'de> for Rows<T, LIMIT> {
        type Value = Vec<T>;

        fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            write!(formatter, "a list of at most {LIMIT} source entries")
        }

        fn visit_seq<A: de::SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
            let mut rows = Vec::with_capacity(seq.size_hint().unwrap_or_default().min(LIMIT));
            while rows.len() < LIMIT {
                match seq.next_element()? {
                    Some(row) => rows.push(row),
                    None => return Ok(rows),
                }
            }
            if seq.next_element::<de::IgnoredAny>()?.is_some() {
                return Err(de::Error::invalid_length(LIMIT + 1, &self));
            }
            Ok(rows)
        }
    }

    decoder.deserialize_seq(Rows::<T, LIMIT>(std::marker::PhantomData))
}

#[derive(Serialize, Deserialize)]
#[serde(remote = "TimePrecision", rename_all = "snake_case")]
enum TimePrecisionDto {
    Year,
    Season,
    Month,
    Week,
    Day,
    PartOfDay,
    Hour,
    Minute,
    Second,
    Nanos,
    Unknown,
    UnknownWithinRange,
}

#[derive(Deserialize)]
#[serde(remote = "CivilDateTime", deny_unknown_fields)]
struct CivilDateTimeDto {
    year: i32,
    month: u8,
    day: u8,
    hour: u8,
    minute: u8,
    second: u8,
    nanosecond: u32,
}

fn deserialize_civil<'de, D: Deserializer<'de>>(decoder: D) -> Result<CivilDateTime, D::Error> {
    let dt = CivilDateTimeDto::deserialize(decoder)?;
    let days = match dt.month {
        2 if dt.year % 4 == 0 && (dt.year % 100 != 0 || dt.year % 400 == 0) => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        _ => 0,
    };
    if !(1..=days).contains(&dt.day)
        || dt.hour >= 24
        || dt.minute >= 60
        || dt.second >= 60
        || dt.nanosecond >= 1_000_000_000
    {
        return Err(de::Error::custom("invalid civil date or clock reading"));
    }
    Ok(dt)
}

fn serialize_nanos<S: Serializer>(nanos: &i128, serializer: S) -> Result<S::Ok, S::Error> {
    serializer.collect_str(nanos)
}

fn deserialize_nanos<'de, D: Deserializer<'de>>(decoder: D) -> Result<i128, D::Error> {
    let value = String::deserialize(decoder)?;
    let digits = value.strip_prefix('-').unwrap_or(&value);
    if digits.is_empty() || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(de::Error::custom("expected signed decimal nanoseconds"));
    }
    value.parse().map_err(de::Error::custom)
}

fn deserialize_lang<'de, D: Deserializer<'de>>(decoder: D) -> Result<Option<Box<str>>, D::Error> {
    let lang = Option::<Box<str>>::deserialize(decoder)?;
    if lang.as_deref().is_some_and(|tag| !is_language_tag(tag)) {
        return Err(de::Error::custom(
            "lang must be a well-formed BCP-47 tag of at most 256 bytes",
        ));
    }
    Ok(lang)
}

fn is_language_tag(tag: &str) -> bool {
    fn alpha(part: &str, min: usize, max: usize) -> bool {
        (min..=max).contains(&part.len()) && part.bytes().all(|byte| byte.is_ascii_alphabetic())
    }

    fn alnum(part: &str, min: usize, max: usize) -> bool {
        (min..=max).contains(&part.len()) && part.bytes().all(|byte| byte.is_ascii_alphanumeric())
    }

    fn private_use<'a>(mut parts: impl Iterator<Item = &'a str>) -> bool {
        parts.next().is_some_and(|part| alnum(part, 1, 8)) && parts.all(|part| alnum(part, 1, 8))
    }

    // BCP-47 grandfathered tags whose subtags do not follow the regular grammar.
    const IRREGULAR: &[&str] = &[
        "en-GB-oed",
        "i-ami",
        "i-bnn",
        "i-default",
        "i-enochian",
        "i-hak",
        "i-klingon",
        "i-lux",
        "i-mingo",
        "i-navajo",
        "i-pwn",
        "i-tao",
        "i-tay",
        "i-tsu",
        "sgn-BE-FR",
        "sgn-BE-NL",
        "sgn-CH-DE",
    ];
    if tag.len() > 256 {
        return false;
    }
    if IRREGULAR.iter().any(|part| tag.eq_ignore_ascii_case(part)) {
        return true;
    }
    let mut parts = tag.split('-').peekable();
    let language = parts.next().unwrap_or_default();
    if language.eq_ignore_ascii_case("x") {
        return private_use(parts);
    }
    if !alpha(language, 2, 8) {
        return false;
    }
    if language.len() <= 3 {
        for _ in 0..3 {
            if parts.next_if(|part| alpha(part, 3, 3)).is_none() {
                break;
            }
        }
    }
    parts.next_if(|part| alpha(part, 4, 4));
    parts.next_if(|part| {
        alpha(part, 2, 2) || (part.len() == 3 && part.bytes().all(|byte| byte.is_ascii_digit()))
    });

    let mut variants: Vec<&str> = Vec::new();
    while let Some(variant) = parts.next_if(|part| {
        alnum(part, 5, 8) || (alnum(part, 4, 4) && part.as_bytes()[0].is_ascii_digit())
    }) {
        if variants
            .iter()
            .any(|prev| variant.eq_ignore_ascii_case(prev))
        {
            return false;
        }
        variants.push(variant);
    }

    let mut extensions = 0_u64;
    while let Some(singleton) = parts.next() {
        if singleton.eq_ignore_ascii_case("x") {
            return private_use(parts);
        }
        if !alnum(singleton, 1, 1) {
            return false;
        }
        let byte = singleton.as_bytes()[0].to_ascii_lowercase();
        let index = if byte.is_ascii_digit() {
            byte - b'0'
        } else {
            byte - b'a' + 10
        };
        let bit = 1 << index;
        if extensions & bit != 0 || parts.next_if(|part| alnum(part, 2, 8)).is_none() {
            return false;
        }
        extensions |= bit;
        while parts.next_if(|part| alnum(part, 2, 8)).is_some() {}
    }
    true
}

#[derive(Debug)]
struct RemainingWriteFields;

fn reject_retired_source_fields<'de, D: Deserializer<'de>>(
    decoder: D,
) -> Result<RemainingWriteFields, D::Error> {
    struct WriteFields;

    impl<'de> de::Visitor<'de> for WriteFields {
        type Value = RemainingWriteFields;

        fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            formatter.write_str("memory write fields")
        }

        fn visit_map<M: de::MapAccess<'de>>(self, mut map: M) -> Result<Self::Value, M::Error> {
            if let Some(field) = map.next_key::<String>()? {
                match field.as_str() {
                    "ingested_at" | "created_at_unix_nanos" => {
                        return Err(de::Error::custom(format!(
                            "unsupported memory write field `{field}`; Brain assigns ingested_at"
                        )));
                    }
                    "said_at"
                    | "speaker"
                    | "listener"
                    | "document"
                    | "locale"
                    | "occurred_at"
                    | "occurred_at_unix_nanos"
                    | "occurredAtUnixNanos" => {
                        return Err(de::Error::custom(format!(
                            "unsupported memory write field `{field}`; send source_context"
                        )));
                    }
                    _ => {
                        return Err(de::Error::custom(format!(
                            "unknown memory write field `{field}`"
                        )));
                    }
                }
            }
            Ok(RemainingWriteFields)
        }
    }

    decoder.deserialize_map(WriteFields)
}

/// `POST /v1/memories` body.
#[derive(Debug, Deserialize)]
pub struct EncodeBody {
    /// The text to remember.
    pub text: String,
    /// Optional session id.
    #[serde(default)]
    pub session: Option<u64>,
    pub source_context: Option<SourceContextDto>,
    /// Wait for async derivation and return its trace.
    #[serde(default)]
    pub wait: WaitModeDto,
    #[serde(default)]
    pub allow_duplicates: bool,
    #[serde(flatten, deserialize_with = "reject_retired_source_fields")]
    _other: RemainingWriteFields,
}

/// `POST /v1/memories` response.
#[derive(Debug, Serialize)]
pub struct EncodeResponseDto {
    pub memory_id: String,
    pub was_deduplicated: bool,
    pub salience: f32,
    pub kind: MemoryKindDto,
    pub ingested_at: String,
    pub auto_edges_added: u32,
    pub lsn: u64,
    /// The space the memory was written to, as the deployment names it.
    pub space_id: String,
    pub session_id: u64,
    pub edges_out_count: u32,
    pub embedding_model_fp: String,
    pub pending_stages: Vec<StageKindDto>,
    pub has_active_schema: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trace: Option<EncodeTraceDto>,
}

impl EncodeResponseDto {
    /// Brain's acknowledgement, written to the space the deployment names
    /// `space_id`.
    #[must_use]
    pub fn new(r: EncodeResponse, space_id: String) -> Self {
        Self {
            lsn: r.lsn,
            space_id,
            session_id: r.session_id,
            edges_out_count: r.edges_out_count,
            embedding_model_fp: hex_encode(&r.embedding_model_fp),
            pending_stages: r.pending_stages.into_iter().map(Into::into).collect(),
            has_active_schema: r.has_active_schema,
            trace: r.trace.map(EncodeTraceDto::from),
            memory_id: r.memory_id.to_string(),
            was_deduplicated: r.was_deduplicated,
            salience: r.salience,
            kind: r.kind.into(),
            ingested_at: r.ingested_at.to_string(),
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
    /// Recall reads the caller's exact space when `scope` is omitted or `space`.
    /// Brain refuses `namespace` with InvalidArgument ("recall requires exactly one space").
    /// See `brain-db/crates/brain-server/src/network/dispatch.rs:1062`.
    #[serde(default)]
    pub scope: Option<RecallScopeDto>,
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
    /// Enable one-hop graph scoring. Defaults to true.
    #[serde(default)]
    pub include_graph: Option<bool>,
    #[serde(default)]
    pub include_edges: bool,
    #[serde(default)]
    pub include_text: Option<bool>,
    #[serde(default)]
    pub want: Option<WantDto>,
    #[serde(default)]
    pub resolved_cell: Option<RecallCellDto>,
    /// The previous page's `claims_next_cursor` (lowercase hex), to read the
    /// next page of a cell's claims.
    #[serde(default)]
    pub claims_cursor: Option<String>,
    #[serde(default)]
    pub confidence_threshold: Option<f32>,
    #[serde(default)]
    pub session_filter: Option<Vec<u64>>,
    #[serde(default)]
    pub age_bound_unix_nanos: Option<u64>,
    #[serde(default)]
    pub as_of_record_time_unix_nanos: Option<u64>,
    #[serde(default)]
    pub kind_filter: Option<Vec<MemoryKindDto>>,
    #[serde(default)]
    pub salience_floor: Option<f32>,
}

impl RecallBody {
    /// The claims cursor as Brain takes it; empty when the body names none.
    ///
    /// # Errors
    /// A cursor that is not lowercase hex.
    pub fn claims_cursor(&self) -> Result<Vec<u8>, String> {
        match self.claims_cursor.as_deref() {
            None | Some("") => Ok(Vec::new()),
            Some(hex) => hex_decode(hex),
        }
    }

    /// The kind filter as Brain takes it.
    ///
    /// # Errors
    /// `unknown` in the list.
    pub fn kind_filter(&self) -> Result<Option<Vec<MemoryKindWire>>, String> {
        self.kind_filter
            .as_ref()
            .map(|kinds| kinds.iter().map(|k| MemoryKindWire::try_from(*k)).collect())
            .transpose()
    }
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
    pub creator: Option<String>,
    pub memory_id: String,
    pub text: String,
    /// Cosine similarity between the query and this memory from the semantic
    /// retriever lane only, or `0` when the hit came from other lanes.
    /// Hit order is independent of this score.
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
    pub kind: MemoryKindDto,
    pub ingested_at: String,
    /// What this memory is connected to, when the request set
    /// `include_graph`. Omitted entirely otherwise, so a caller that did not
    /// ask sees exactly the response it always saw.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub graph: Option<RecallGraphDto>,
    /// The deployment's name for the memory's space, or `null` if the edge
    /// cannot determine the name.
    pub space_id: Option<String>,
    pub session_id: u64,
    pub last_accessed_at_unix_nanos: u64,
    pub edges: Option<Vec<RecallEdgeDto>>,
    pub contributing_retrievers: Vec<RetrieverNameDto>,
    /// Extracted statements that helped surface this hit. Empty when none matched.
    pub matched_statements: Vec<MatchedStatementDto>,
    /// Source turns in session order, with the recalled memory marked.
    pub exchange: Vec<ExchangeMemberDto>,
    pub salience_initial: f32,
    pub access_count: u32,
    pub lsn: u64,
    pub flags: u32,
    pub consolidated_at_unix_nanos: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub created_at: Option<CreatedAtDto>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub assertion: Option<PromotedAssertionDto>,
    pub edges_out_count: u32,
    pub edges_in_count: u32,
}

/// One source turn in a recalled exchange.
#[derive(Debug, Serialize)]
pub struct ExchangeMemberDto {
    pub memory_id: String,
    pub text: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub created_at: Option<CreatedAtDto>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub assertion: Option<PromotedAssertionDto>,
    pub ingested_at: String,
    pub creator: Option<String>,
    pub matched: bool,
}

/// An extracted statement that helped retrieve a memory.
#[derive(Debug, Serialize)]
pub struct MatchedStatementDto {
    /// The rendered subject, predicate and object.
    pub text: String,
    /// The subject spelling cited by the recalled memory.
    pub subject: String,
    /// The statement's event time, or `null` when it has none.
    pub event_at_unix_nanos: Option<u64>,
}

impl From<MatchedStatement> for MatchedStatementDto {
    fn from(statement: MatchedStatement) -> Self {
        Self {
            text: statement.text,
            subject: statement.subject,
            event_at_unix_nanos: statement.event_at_unix_nanos,
        }
    }
}

impl MemoryHit {
    /// One recalled memory, its space named by `spaces`.
    #[must_use]
    pub fn new(m: MemoryResult, spaces: &SpaceNames, include_text: bool) -> Self {
        Self {
            creator: m.speaker,
            space_id: spaces.name(&m.space_id),
            session_id: m.session_id,
            last_accessed_at_unix_nanos: m.last_accessed_at_unix_nanos,
            edges: m
                .edges
                .map(|edges| edges.into_iter().map(RecallEdgeDto::from).collect()),
            contributing_retrievers: m
                .contributing_retrievers
                .into_iter()
                .map(Into::into)
                .collect(),
            matched_statements: m
                .matched_statements
                .into_iter()
                .map(MatchedStatementDto::from)
                .collect(),
            exchange: m
                .exchange
                .into_iter()
                .map(|member| ExchangeMemberDto {
                    memory_id: member.memory_id.to_string(),
                    text: include_text.then_some(member.text),
                    created_at: member.created_at.map(Into::into),
                    assertion: member
                        .promoted_assertion
                        .map(|assertion| PromotedAssertionDto::new(assertion, include_text)),
                    ingested_at: member.ingested_at.to_string(),
                    creator: member.speaker,
                    matched: member.matched,
                })
                .collect(),
            salience_initial: m.salience_initial,
            access_count: m.access_count,
            lsn: m.lsn,
            flags: m.flags,
            consolidated_at_unix_nanos: m.consolidated_at_unix_nanos,
            created_at: m.created_at.map(Into::into),
            assertion: m
                .promoted_assertion
                .map(|assertion| PromotedAssertionDto::new(assertion, include_text)),
            edges_out_count: m.edges_out_count,
            edges_in_count: m.edges_in_count,
            memory_id: m.memory_id.to_string(),
            text: m.text,
            similarity_score: m.similarity_score,
            fused_score: m.fused_score,
            rerank_score: m.rerank_score,
            confidence: m.confidence,
            salience: m.salience,
            kind: m.kind.into(),
            ingested_at: m.ingested_at.to_string(),
            graph: m.graph.map(RecallGraphDto::from),
        }
    }
}

/// An outgoing memory edge on a recall hit.
#[derive(Debug, Serialize)]
pub struct RecallEdgeDto {
    pub target: String,
    /// Snake-case kind name — the same vocabulary `POST /v1/links` accepts.
    pub kind: &'static str,
    pub weight: f32,
}

impl From<EdgeView> for RecallEdgeDto {
    fn from(edge: EdgeView) -> Self {
        Self {
            target: edge.target.to_string(),
            kind: super::graph::edge_kind_str(edge.kind),
            weight: edge.weight,
        }
    }
}

/// The subject and predicate of a shaped recall answer.
#[derive(Debug, Deserialize, Serialize)]
pub struct RecallCellDto {
    pub subject: String,
    pub predicate: String,
}

impl TryFrom<RecallCellDto> for ResolvedCell {
    type Error = String;

    fn try_from(cell: RecallCellDto) -> Result<Self, Self::Error> {
        Ok(Self {
            subject: super::parse_uuid(&cell.subject)?,
            predicate: cell.predicate,
        })
    }
}

impl From<ResolvedCell> for RecallCellDto {
    fn from(cell: ResolvedCell) -> Self {
        Self {
            subject: uuid_string(&cell.subject),
            predicate: cell.predicate,
        }
    }
}

/// A claim from a shaped recall answer, with HTTP identifiers.
#[derive(Debug, Serialize)]
pub struct RecallClaimDto {
    pub statement_id: String,
    pub object_label: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub object_entity_id: Option<String>,
    pub state: ClaimStateDto,
    pub tier: TrustTierDto,
    pub confidence: f32,
    pub valid_from_unix_nanos: u64,
    pub valid_to_unix_nanos: u64,
    pub evidence: Vec<String>,
}

impl From<ClaimView> for RecallClaimDto {
    fn from(claim: ClaimView) -> Self {
        Self {
            statement_id: uuid_string(&claim.statement_id),
            object_label: claim.object_label,
            object_entity_id: claim.object_entity_id.as_ref().map(uuid_string),
            state: claim.state.into(),
            tier: TrustTierDto::from_byte(claim.tier),
            confidence: claim.confidence,
            valid_from_unix_nanos: claim.valid_from_unix_nanos,
            valid_to_unix_nanos: claim.valid_to_unix_nanos,
            evidence: claim
                .evidence
                .into_iter()
                .map(|id| id.to_string())
                .collect(),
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
    /// The entity id, a UUID as `/v1/entities/{id}` takes it.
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
            id: uuid_string(&e.id),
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
            id: uuid_string(&s.id),
            subject_name: s.subject_name,
            predicate: s.predicate,
            object_label: s.object_label,
            object_entity_id: s.object_entity_id.as_ref().map(uuid_string),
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
    pub polarity: Polarity,
    pub modality: Modality,
    pub recurrence: Recurrence,
}

impl From<WireEnrichedRelation> for RecallRelationDto {
    fn from(r: WireEnrichedRelation) -> Self {
        let (modality, recurrence) = r.modality.qualification();
        Self {
            from_name: r.from_name,
            predicate: r.predicate,
            to_name: r.to_name,
            polarity: r.polarity.into(),
            modality,
            recurrence,
        }
    }
}

/// `POST /v1/recall` response.
#[derive(Debug, Serialize)]
pub struct RecallResponseDto {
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
    pub shape_disposition: ShapeDispositionDto,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub empty_reason: Option<EmptyReasonDto>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub emptied_by_state: Option<ClaimStateDto>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cell: Option<RecallCellDto>,
    pub claims: Vec<RecallClaimDto>,
    /// Lowercase hex cursor for the next page of `claims`, sent back as
    /// `claims_cursor`. Absent when there is no further page.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub claims_next_cursor: Option<String>,
    pub is_final: bool,
    pub cumulative_count: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub estimated_remaining: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trace: Option<Box<RecallTraceDto>>,
}

impl RecallResponseDto {
    /// Flatten the streamed results and carry the final frame's metadata,
    /// naming each space by `spaces`.
    #[must_use]
    pub fn from_frames(
        mut frames: Vec<RecallResponseFrameWire>,
        spaces: &SpaceNames,
        include_text: bool,
    ) -> Self {
        let trace = frames
            .iter_mut()
            .rev()
            .find_map(|frame| frame.trace.take())
            .map(|trace| Box::new(RecallTraceDto::new(*trace, spaces)));
        let final_frame = frames.pop();
        let mut response = Self {
            shape: answer_shape_str(AnswerShapeWire::Passages),
            shape_disposition: ShapeDispositionWire::default().into(),
            empty_reason: None,
            emptied_by_state: None,
            cell: None,
            claims: Vec::new(),
            claims_next_cursor: None,
            evidence_complete: false,
            memories: Vec::new(),
            is_final: false,
            cumulative_count: 0,
            estimated_remaining: None,
            trace,
        };
        for frame in frames {
            response.memories.extend(
                frame
                    .memories
                    .into_iter()
                    .map(|m| MemoryHit::new(m, spaces, include_text)),
            );
            response
                .claims
                .extend(frame.claims.into_iter().map(RecallClaimDto::from));
        }
        if let Some(frame) = final_frame {
            response.shape = answer_shape_str(frame.shape);
            response.shape_disposition = frame.shape_disposition.into();
            response.empty_reason = frame.empty_reason.map(Into::into);
            response.emptied_by_state = frame.emptied_by_state.map(Into::into);
            response.cell = frame.cell.map(RecallCellDto::from);
            response.evidence_complete = frame.evidence_complete;
            response.memories.extend(
                frame
                    .memories
                    .into_iter()
                    .map(|m| MemoryHit::new(m, spaces, include_text)),
            );
            response
                .claims
                .extend(frame.claims.into_iter().map(RecallClaimDto::from));
            response.claims_next_cursor = (!frame.claims_next_cursor.is_empty())
                .then(|| hex_encode(&frame.claims_next_cursor));
            response.is_final = frame.is_final;
            response.cumulative_count = frame.cumulative_count;
            response.estimated_remaining = frame.estimated_remaining;
        }
        response
    }
}

/// The JSON spelling of an answer shape.
fn answer_shape_str(shape: AnswerShapeWire) -> &'static str {
    match shape {
        AnswerShapeWire::Singular => "singular",
        AnswerShapeWire::Set => "set",
        AnswerShapeWire::Contested => "contested",
        AnswerShapeWire::Scalar => "scalar",
        AnswerShapeWire::Empty => "empty",
        AnswerShapeWire::Passages => "passages",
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

/// `GET /v1/memories` query parameters — a non-ranked, paginated enumeration
/// of the caller's memories. Brain validates the supported filter combinations.
#[derive(Debug, Default, Deserialize)]
pub struct MemoryListQuery {
    /// Page size (default 50).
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
    #[serde(default)]
    pub sort: Option<MemoryListSortDto>,
    #[serde(default)]
    pub kinds: Option<String>,
    #[serde(default)]
    pub time_axis: Option<MemoryListTimeAxisDto>,
    #[serde(default)]
    pub from_unix_nanos: u64,
    #[serde(default)]
    pub to_unix_nanos: u64,
    #[serde(default)]
    pub salience_min: Option<f32>,
    #[serde(default)]
    pub salience_max: Option<f32>,
    #[serde(default)]
    pub text_contains: String,
}

impl MemoryListQuery {
    /// Build the wire request. Fails on a malformed cursor or `dir`.
    pub fn to_request(&self) -> Result<MemoryListRequest, String> {
        let limit = self.limit.unwrap_or(LIST_DEFAULT_LIMIT);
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
            sort: self.sort.map_or(MemoryListSortWire::Created, Into::into),
            dir,
            limit,
            cursor,
            kinds: super::csv(self.kinds.as_ref(), super::memory_kind)?.unwrap_or_default(),
            include_tombstoned: self.include_tombstoned.unwrap_or(false),
            time_axis: self
                .time_axis
                .map_or(MemoryListTimeAxisWire::Created, Into::into),
            from_unix_nanos: self.from_unix_nanos,
            to_unix_nanos: self.to_unix_nanos,
            salience_min: self.salience_min.unwrap_or(0.0),
            salience_max: self.salience_max.unwrap_or(1.0),
            text_contains: self.text_contains.clone(),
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
    pub kind: MemoryKindDto,
    pub state: MemoryStateDto,
    pub ingested_at: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub created_at: Option<CreatedAtDto>,
    pub last_accessed_at_unix_nanos: u64,
    pub salience: f32,
    pub access_count: u32,
    pub statement_count: u32,
    pub entity_count: u32,
    pub relation_count: u32,
    /// The space the memory lives in, as the deployment names it.
    pub space_id: String,
    pub session_id: u64,
    pub source_request_id: String,
}

impl MemoryListItemDto {
    /// One listed memory of the request's own space, named `space_id`.
    #[must_use]
    pub fn new(m: MemoryListItem, space_id: String) -> Self {
        Self {
            space_id,
            session_id: m.session_id,
            source_request_id: hex_encode(&m.source_request_id),
            memory_id: m.memory_id.to_string(),
            text: m.text,
            kind: MemoryKindDto::from_byte(m.kind),
            state: MemoryStateDto::from_byte(m.state),
            ingested_at: m.ingested_at.to_string(),
            created_at: m.created_at.map(Into::into),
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
    pub cumulative_count: u32,
    pub is_final: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
}

impl MemoryListPageDto {
    /// Assemble from the streamed frames: flatten items, carry the tail
    /// frame's cursor (hex, or omitted when empty). The listing is of the
    /// request's own space, which the deployment names `space_id`.
    #[must_use]
    pub fn from_frames(
        frames: Vec<brain_db_sdk::wire::types::MemoryListResponseFrame>,
        space_id: &str,
    ) -> Self {
        let next = frames
            .last()
            .map(|f| f.next_cursor.clone())
            .filter(|c| !c.is_empty())
            .map(|c| hex_encode(&c));
        let cumulative_count = frames.last().map_or(0, |frame| frame.cumulative_count);
        let is_final = frames.last().is_some_and(|frame| frame.is_final);
        let items = frames
            .into_iter()
            .flat_map(|f| f.items)
            .map(|item| MemoryListItemDto::new(item, space_id.to_owned()))
            .collect();
        Self {
            items,
            next_cursor: next,
            cumulative_count,
            is_final,
        }
    }
}

// ---- memory inspect (GET /v1/memories/{id}/inspect) ----------------------

/// Selects the traced view and resumes pages by collection.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MemoryInspectQuery {
    #[serde(default)]
    pub trace: bool,
    pub limit: Option<u32>,
    pub assertions: Option<String>,
    pub detect_findings: Option<String>,
    pub compose_used: Option<String>,
    pub compose_unused: Option<String>,
    pub compose_outcomes: Option<String>,
    pub admit_outcomes: Option<String>,
    pub admit_downgrades: Option<String>,
    pub admit_diagnostics: Option<String>,
}

impl MemoryInspectQuery {
    pub fn into_request(self, memory_id: WireMemoryId) -> Result<MemoryInspectRequest, ApiError> {
        let cursors = [
            (
                "assertions",
                InspectCollectionKey::Assertions,
                self.assertions,
            ),
            (
                "detect_findings",
                InspectCollectionKey::DetectFindings,
                self.detect_findings,
            ),
            (
                "compose_used",
                InspectCollectionKey::ComposeUsed,
                self.compose_used,
            ),
            (
                "compose_unused",
                InspectCollectionKey::ComposeUnused,
                self.compose_unused,
            ),
            (
                "compose_outcomes",
                InspectCollectionKey::ComposeOutcomes,
                self.compose_outcomes,
            ),
            (
                "admit_outcomes",
                InspectCollectionKey::AdmitOutcomes,
                self.admit_outcomes,
            ),
            (
                "admit_downgrades",
                InspectCollectionKey::AdmitDowngrades,
                self.admit_downgrades,
            ),
            (
                "admit_diagnostics",
                InspectCollectionKey::AdmitDiagnostics,
                self.admit_diagnostics,
            ),
        ];
        if !self.trace
            && (self.limit.is_some() || cursors.iter().any(|(_, _, cursor)| cursor.is_some()))
        {
            return Err(ApiError::bad_request("inspect paging requires trace=true"));
        }
        if self.limit == Some(0) {
            return Err(ApiError::bad_request("inspect limit must be positive"));
        }
        let cursors = cursors
            .into_iter()
            .filter_map(|(field, key, token)| token.map(|token| (field, key, token)))
            .map(|(field, key, token)| {
                let invalid = || ApiError::invalid_inspect_cursor(field);
                let mut bytes = [0; 54];
                let len = URL_SAFE_NO_PAD
                    .decode_slice(token, &mut bytes)
                    .map_err(|_| invalid())?;
                let cursor = bytes[..len].try_into().map_err(|_| invalid())?;
                Ok((key, InspectCursor::new(cursor)))
            })
            .collect::<Result<_, ApiError>>()?;
        let cursors: brain_db_sdk::wire::types::InspectCursors = cursors;
        Ok(MemoryInspectRequest {
            memory_id,
            act_as: None,
            trace: self.trace,
            limit: self.limit,
            cursors: (!cursors.is_empty()).then_some(cursors),
        })
    }
}

/// `GET /v1/memories/{id}/inspect` response — one memory's durable
/// write-artifact bundle in a friendly, per-stage shape: what each write
/// stage produced (embedding vector, stored record, analyzed keyword terms,
/// extracted knowledge graph) plus the memory text. A stage that did not run
/// leaves its field empty.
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
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_context: Option<SourceContextDto>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub assertion_inspect: Option<AssertionInspectDto>,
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
        Self {
            memory_id: r.memory_id.to_string(),
            text: r.text,
            artifact: StageArtifactDto::from(r.artifact),
            source_context: r.source_context.map(Into::into),
            assertion_inspect: r.assertion_inspect.map(Into::into),
            edge_total_count: r.edge_total_count,
            edges: r.edges.into_iter().map(MemoryEdgeDto::from).collect(),
            edges_truncated,
        }
    }
}

/// The assertion that promoted a recalled memory or exchange member.
#[derive(Debug, Serialize)]
pub struct PromotedAssertionDto {
    pub id: AssertionIdDto,
    pub time: Option<PromotedTimeDto>,
}

impl PromotedAssertionDto {
    #[must_use]
    pub fn new(assertion: PromotedAssertion, include_text: bool) -> Self {
        Self {
            id: assertion.assertion_id.into(),
            time: assertion
                .time
                .map(|time| PromotedTimeDto::new(time, include_text)),
        }
    }
}

#[derive(Debug, Serialize)]
pub struct PromotedTimeDto {
    #[serde(with = "AssertionTimeBoundDto")]
    start: AssertionTimeBound,
    #[serde(with = "AssertionTimeBoundDto")]
    end: AssertionTimeBound,
    #[serde(with = "TimePrecisionDto")]
    precision: TimePrecision,
    approximate: bool,
    span: Option<Span>,
    anchor: Option<AssertionTimeAnchorDto>,
    #[serde(skip_serializing_if = "Option::is_none")]
    text: Option<String>,
}

impl PromotedTimeDto {
    fn new(time: PromotedTime, include_text: bool) -> Self {
        Self {
            start: time.start,
            end: time.end,
            precision: time.precision,
            approximate: time.approximate,
            span: time.span,
            anchor: time.anchor.map(Into::into),
            text: time.text.filter(|_| include_text),
        }
    }
}

#[derive(Serialize)]
#[serde(remote = "AssertionTimeBound", rename_all = "snake_case")]
enum AssertionTimeBoundDto {
    Known(#[serde(with = "TimePointDto")] TimePoint),
    Uncertain(#[serde(with = "TimePointDto")] TimePoint),
    Open,
    Unknown,
    Unresolved,
}

/// The current assertion and receipt pages of a memory's published derivation.
#[derive(Debug, Serialize)]
pub struct AssertionInspectDto {
    pub assertions: InspectPageDto<AssertionInspectRowDto>,
    pub receipt: Option<InspectReceiptDto>,
}

impl From<AssertionInspectView> for AssertionInspectDto {
    fn from(view: AssertionInspectView) -> Self {
        Self {
            assertions: InspectPageDto::from_page(view.assertions, |row| (&row).into()),
            receipt: view.receipt.map(Into::into),
        }
    }
}

#[derive(Debug, Serialize)]
pub struct AssertionInspectRowDto {
    pub assertion_id: AssertionIdDto,
    pub schema_generation_id: String,
    pub text: Box<str>,
    pub span: Span,
    pub kind: AssertionKind,
    pub predicate: Option<AssertionPredicateView>,
    pub roles: Vec<AssertionFillerDto>,
    pub circumstances: Vec<AssertionFillerDto>,
    pub polarity: Polarity,
    pub modality: Modality,
    pub recurrence: Recurrence,
    pub attribution: Vec<AttributionDto>,
    pub links: Vec<AssertionLinkDto>,
    pub nested: bool,
    pub fallback: AssertionFallbackDto,
    pub time: Option<AssertionTimeDto>,
}

impl From<&AssertionInspectRow> for AssertionInspectRowDto {
    fn from(row: &AssertionInspectRow) -> Self {
        Self {
            assertion_id: row.assertion_id.into(),
            schema_generation_id: hex_encode(&row.schema_generation_id),
            text: row.text.clone(),
            span: row.span,
            kind: row.kind,
            predicate: row.predicate.clone(),
            roles: row.roles().iter().cloned().map(Into::into).collect(),
            circumstances: row
                .circumstances()
                .iter()
                .cloned()
                .map(Into::into)
                .collect(),
            polarity: row.polarity,
            modality: row.modality,
            recurrence: row.recurrence,
            attribution: row.attribution().iter().cloned().map(Into::into).collect(),
            links: row.links().iter().copied().map(Into::into).collect(),
            nested: row.nested,
            fallback: row.fallback.clone().into(),
            time: row.time().cloned().map(Into::into),
        }
    }
}

#[derive(Debug, Serialize)]
pub struct AssertionFillerDto {
    slot: StructuralSlot,
    value: AssertionValueDto,
    citation: Citation,
    #[serde(skip_serializing_if = "Option::is_none")]
    schema_role: Option<Box<str>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    label: Option<Box<str>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    question: Option<QuestionView>,
    #[serde(skip_serializing_if = "Option::is_none")]
    purpose: Option<bool>,
}

impl From<AssertionFillerView> for AssertionFillerDto {
    fn from(filler: AssertionFillerView) -> Self {
        Self {
            slot: filler.slot,
            value: filler.value.into(),
            citation: filler.citation,
            schema_role: filler.schema_role,
            label: filler.label,
            question: filler.question,
            purpose: filler.purpose,
        }
    }
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "snake_case")]
enum AssertionValueDto {
    Entity { id: String, text: Option<Box<str>> },
    Literal(Box<str>),
    Quantity(Box<QuantityDto>),
    Time(Box<AssertionTimeDto>),
    Assertion(AssertionIdDto),
}

impl From<AssertionValueView> for AssertionValueDto {
    fn from(value: AssertionValueView) -> Self {
        match value {
            AssertionValueView::Entity { id, text } => Self::Entity {
                id: uuid_string(&id),
                text,
            },
            AssertionValueView::Literal(text) => Self::Literal(text),
            AssertionValueView::Quantity(quantity) => Self::Quantity(Box::new((*quantity).into())),
            AssertionValueView::Time(time) => Self::Time(Box::new((*time).into())),
            AssertionValueView::Assertion(id) => Self::Assertion(id.into()),
        }
    }
}

#[derive(Debug, Serialize)]
struct QuantityDto {
    value: QuantityValue,
    unit: QuantityUnit,
    property: Box<str>,
    of: Option<QuantityOfDto>,
    approximate: bool,
    subset_of: Option<QuantityReferenceDto>,
    inferred: bool,
    derived: bool,
    spans: QuantitySpans,
}

impl From<QuantityView> for QuantityDto {
    fn from(quantity: QuantityView) -> Self {
        Self {
            value: quantity.value,
            unit: quantity.unit,
            property: quantity.property,
            of: quantity.of.map(Into::into),
            approximate: quantity.approximate,
            subset_of: quantity.subset_of.map(Into::into),
            inferred: quantity.inferred,
            derived: quantity.derived,
            spans: quantity.spans,
        }
    }
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "snake_case")]
enum QuantityOfDto {
    Entity(String),
    Role(Box<str>),
}

impl From<QuantityOfView> for QuantityOfDto {
    fn from(of: QuantityOfView) -> Self {
        match of {
            QuantityOfView::Entity(id) => Self::Entity(uuid_string(&id)),
            QuantityOfView::Role(role) => Self::Role(role),
        }
    }
}

#[derive(Debug, Serialize)]
struct QuantityReferenceDto {
    assertion: AssertionIdDto,
    ordinal: u16,
}

impl From<QuantityRefView> for QuantityReferenceDto {
    fn from(reference: QuantityRefView) -> Self {
        Self {
            assertion: reference.assertion.into(),
            ordinal: reference.ordinal,
        }
    }
}

#[derive(Debug, Serialize)]
pub struct AssertionTimeDto {
    text: Option<Box<str>>,
    span: Option<Span>,
    value: Option<Box<str>>,
    #[serde(with = "TimePrecisionDto")]
    precision: TimePrecision,
    zone: Zone,
    approximate: bool,
    anchor: Option<AssertionTimeAnchorDto>,
    #[serde(skip_serializing_if = "Option::is_none")]
    explanation: Option<AssertionTimeExplanationDto>,
}

impl From<AssertionTimeView> for AssertionTimeDto {
    fn from(time: AssertionTimeView) -> Self {
        Self {
            text: time.text,
            span: time.span,
            value: time.value,
            precision: time.precision,
            zone: time.zone,
            approximate: time.approximate,
            anchor: time.anchor.map(Into::into),
            explanation: time
                .explanation
                .map(|explanation| AssertionTimeExplanationDto {
                    precision: explanation.precision,
                    anchor: explanation.anchor,
                }),
        }
    }
}

#[derive(Debug, Serialize)]
struct AssertionTimeExplanationDto {
    precision: Box<str>,
    anchor: Option<Box<str>>,
}

#[derive(Debug, Serialize)]
struct AssertionTimeAnchorDto {
    target: AssertionIdDto,
    relation: AnchorRelation,
    offset: Option<AnchorOffsetView>,
}

impl From<AssertionTimeAnchorView> for AssertionTimeAnchorDto {
    fn from(anchor: AssertionTimeAnchorView) -> Self {
        Self {
            target: anchor.target.into(),
            relation: anchor.relation,
            offset: anchor.offset,
        }
    }
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AssertionFallbackDto {
    Declared,
    Open,
    Unstructured { created_at: Option<CreatedAtDto> },
}

impl From<AssertionFallbackView> for AssertionFallbackDto {
    fn from(fallback: AssertionFallbackView) -> Self {
        match fallback {
            AssertionFallbackView::Declared => Self::Declared,
            AssertionFallbackView::Open => Self::Open,
            AssertionFallbackView::Unstructured { created_at } => Self::Unstructured {
                created_at: created_at.map(Into::into),
            },
        }
    }
}

#[derive(Debug, Serialize)]
pub struct AttributionDto {
    agent: AttributionAgentDto,
    basis: AttributionBasis,
    span: Option<Span>,
}

impl From<AttributionView> for AttributionDto {
    fn from(attribution: AttributionView) -> Self {
        Self {
            agent: attribution.agent.into(),
            basis: attribution.basis,
            span: attribution.span,
        }
    }
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "snake_case")]
enum AttributionAgentDto {
    Creator,
    Audience,
    Source,
    SegmentCreator,
    Entity(String),
    Literal(Box<str>),
}

impl From<AttributionAgent> for AttributionAgentDto {
    fn from(agent: AttributionAgent) -> Self {
        match agent {
            AttributionAgent::Creator => Self::Creator,
            AttributionAgent::Audience => Self::Audience,
            AttributionAgent::Source => Self::Source,
            AttributionAgent::SegmentCreator => Self::SegmentCreator,
            AttributionAgent::Entity(id) => Self::Entity(uuid_string(&id)),
            AttributionAgent::Literal(text) => Self::Literal(text),
        }
    }
}

#[derive(Debug, Serialize)]
pub struct AssertionLinkDto {
    kind: LinkKind,
    target: AssertionIdDto,
}

impl From<AssertionLinkView> for AssertionLinkDto {
    fn from(link: AssertionLinkView) -> Self {
        Self {
            kind: link.kind,
            target: link.target.into(),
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
    /// Analyzed keyword terms per text-index field.
    pub keyword_fields: Vec<StageKeywordFieldDto>,
    /// The knowledge graph the extractor produced.
    pub graph: Option<StageGraphDto>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub receipt: Option<DerivationReceiptDto>,
}

impl From<EncodeStageArtifact> for StageArtifactDto {
    fn from(a: EncodeStageArtifact) -> Self {
        Self {
            vector: a.vector,
            record: a.record.map(StageRecordDto::from),
            keyword_fields: a
                .keyword_fields
                .into_iter()
                .map(StageKeywordFieldDto::from)
                .collect(),
            graph: a.graph.map(StageGraphDto::from),
            receipt: a.receipt.map(Into::into),
        }
    }
}

/// The stored metadata row a `persist` stage wrote.
#[derive(Debug, Serialize)]
pub struct StageRecordDto {
    pub memory_id: String,
    pub kind: MemoryKindDto,
    pub salience: f32,
    pub ingested_at: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub created_at: Option<CreatedAtDto>,
    pub vector_dim: u32,
    pub text_len: u32,
    pub lsn: u64,
}

impl From<EncodeStageRecord> for StageRecordDto {
    fn from(r: EncodeStageRecord) -> Self {
        Self {
            memory_id: r.memory_id.to_string(),
            kind: MemoryKindDto::from_byte(r.kind),
            salience: r.salience,
            ingested_at: r.ingested_at.to_string(),
            created_at: r.created_at.map(Into::into),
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
    /// The node id, a UUID.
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
            id: uuid_string(&n.id),
            name: n.name,
            kind: n.kind,
            type_qname: n.type_qname,
        }
    }
}

#[derive(Debug, Serialize)]
pub struct StageGraphEdgeDto {
    /// The source node id, a UUID.
    pub source: String,
    /// The target node id, a UUID.
    pub target: String,
    pub predicate: String,
    pub kind: String,
    pub confidence: f32,
    /// When the EVENT this edge records happened, in unix nanos —
    /// denormalised from the backing statement. Omitted for an undated
    /// statement and for every non-statement edge kind.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub event_at_unix_nanos: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub polarity: Option<Polarity>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub modality: Option<Modality>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub recurrence: Option<Recurrence>,
}

impl From<EncodeGraphEdge> for StageGraphEdgeDto {
    fn from(e: EncodeGraphEdge) -> Self {
        let (modality, recurrence) = e.modality.map(TraceModality::qualification).unzip();
        Self {
            source: uuid_string(&e.source),
            target: uuid_string(&e.target),
            predicate: e.predicate,
            kind: e.kind,
            confidence: e.confidence,
            event_at_unix_nanos: e.event_at_unix_nanos,
            polarity: e.polarity.map(Polarity::from),
            modality,
            recurrence,
        }
    }
}

// ---- traces ---------------------------------------------------------------

/// A traced step's outcome.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TraceStatusDto {
    Ok,
    Skipped,
    Failed,
    Timeout,
}

impl From<EncodeTraceStageStatus> for TraceStatusDto {
    fn from(status: EncodeTraceStageStatus) -> Self {
        match status {
            EncodeTraceStageStatus::Ok => Self::Ok,
            EncodeTraceStageStatus::Skipped => Self::Skipped,
            EncodeTraceStageStatus::Failed => Self::Failed,
            EncodeTraceStageStatus::Timeout => Self::Timeout,
        }
    }
}

/// `trace` on `POST /v1/memories` with `wait: "derived"`: what each write
/// stage did and what it produced.
#[derive(Debug, Serialize)]
pub struct EncodeTraceDto {
    pub stages: Vec<EncodeTraceStageDto>,
    pub artifacts: EncodeTraceArtifactsDto,
    pub total_latency_us: u64,
}

impl From<EncodeTrace> for EncodeTraceDto {
    fn from(t: EncodeTrace) -> Self {
        Self {
            stages: t
                .stages
                .into_iter()
                .map(EncodeTraceStageDto::from)
                .collect(),
            artifacts: t.artifacts.into(),
            total_latency_us: t.total_latency_us,
        }
    }
}

/// One write stage.
#[derive(Debug, Serialize)]
pub struct EncodeTraceStageDto {
    pub name: String,
    pub status: TraceStatusDto,
    pub latency_us: u64,
    pub detail: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub artifact: Option<StageArtifactDto>,
}

impl From<EncodeTraceStage> for EncodeTraceStageDto {
    fn from(s: EncodeTraceStage) -> Self {
        Self {
            name: s.name,
            status: s.status.into(),
            latency_us: s.latency_us,
            detail: s.detail,
            artifact: s.artifact.map(StageArtifactDto::from),
        }
    }
}

/// What the write produced, grouped by kind.
#[derive(Debug, Serialize)]
pub struct EncodeTraceArtifactsDto {
    pub entities: Vec<EncodeTraceEntityDto>,
    pub statements: Vec<EncodeTraceStatementDto>,
    pub relations: Vec<EncodeTraceRelationDto>,
    pub indexes: Vec<EncodeTraceIndexDto>,
    pub dedup: EncodeTraceDedupDto,
}

impl From<EncodeTraceArtifacts> for EncodeTraceArtifactsDto {
    fn from(a: EncodeTraceArtifacts) -> Self {
        Self {
            entities: a
                .entities
                .into_iter()
                .map(|e| EncodeTraceEntityDto {
                    id: uuid_string(&e.id),
                    name: e.name,
                    type_qname: e.type_qname,
                })
                .collect(),
            statements: a
                .statements
                .into_iter()
                .map(|s| EncodeTraceStatementDto {
                    id: uuid_string(&s.id),
                    subject_name: s.subject_name,
                    predicate: s.predicate,
                    object_name: s.object_name,
                    confidence: s.confidence,
                    event_at_unix_nanos: s.event_at_unix_nanos,
                })
                .collect(),
            relations: a
                .relations
                .into_iter()
                .map(|r| {
                    let (modality, recurrence) = r.modality.qualification();
                    EncodeTraceRelationDto {
                        source_name: r.source_name,
                        predicate: r.predicate,
                        target_name: r.target_name,
                        polarity: r.polarity.into(),
                        modality,
                        recurrence,
                    }
                })
                .collect(),
            indexes: a
                .indexes
                .into_iter()
                .map(|i| EncodeTraceIndexDto {
                    name: i.name,
                    status: i.status.into(),
                })
                .collect(),
            dedup: EncodeTraceDedupDto {
                was_deduplicated: a.dedup.was_deduplicated,
                matched_memory_id: a.dedup.matched_memory_id.map(|id| id.to_string()),
            },
        }
    }
}

/// An entity the write resolved or created. `id` is a UUID, as on
/// `artifact.graph` of `/v1/memories/{id}/inspect`.
#[derive(Debug, Serialize)]
pub struct EncodeTraceEntityDto {
    pub id: String,
    pub name: Option<String>,
    pub type_qname: String,
}

/// A claim the write extracted. `id` is a UUID.
#[derive(Debug, Serialize)]
pub struct EncodeTraceStatementDto {
    pub id: String,
    pub subject_name: Option<String>,
    pub predicate: String,
    pub object_name: Option<String>,
    pub confidence: f32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub event_at_unix_nanos: Option<u64>,
}

/// A typed relation the write extracted.
#[derive(Debug, Serialize)]
pub struct EncodeTraceRelationDto {
    pub source_name: Option<String>,
    pub predicate: String,
    pub target_name: Option<String>,
    pub polarity: Polarity,
    pub modality: Modality,
    pub recurrence: Recurrence,
}

/// One index the write updated.
#[derive(Debug, Serialize)]
pub struct EncodeTraceIndexDto {
    pub name: String,
    pub status: TraceStatusDto,
}

/// Whether the write matched an existing memory; `matched_memory_id` is the
/// decimal id of the memory it matched.
#[derive(Debug, Serialize)]
pub struct EncodeTraceDedupDto {
    pub was_deduplicated: bool,
    pub matched_memory_id: Option<String>,
}

/// Which id space a traced item's `id` belongs to.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TraceItemKindDto {
    Memory,
    Statement,
    Entity,
    Relation,
}

impl From<RankedItemKindWire> for TraceItemKindDto {
    fn from(kind: RankedItemKindWire) -> Self {
        match kind {
            RankedItemKindWire::Memory => Self::Memory,
            RankedItemKindWire::Statement => Self::Statement,
            RankedItemKindWire::Entity => Self::Entity,
            RankedItemKindWire::Relation => Self::Relation,
        }
    }
}

impl From<RecallCandidateKind> for TraceItemKindDto {
    fn from(kind: RecallCandidateKind) -> Self {
        match kind {
            RecallCandidateKind::Memory => Self::Memory,
            RecallCandidateKind::Statement => Self::Statement,
            RecallCandidateKind::Entity => Self::Entity,
            RecallCandidateKind::Relation => Self::Relation,
        }
    }
}

impl TraceItemKindDto {
    /// An item id in this kind's spelling: a memory id (and an id of a kind
    /// this build does not know) is a decimal string, a statement, entity or
    /// relation id a UUID.
    fn render(self, id: u128) -> String {
        match self {
            Self::Memory => id.to_string(),
            Self::Statement | Self::Entity | Self::Relation => uuid_string(&id.to_be_bytes()),
        }
    }
}

/// One traced item and the id space it belongs to.
#[derive(Debug, Serialize)]
pub struct TraceItemDto {
    pub kind: TraceItemKindDto,
    pub id: String,
}

impl From<RecallTraceDroppedId> for TraceItemDto {
    fn from(item: RecallTraceDroppedId) -> Self {
        let kind = TraceItemKindDto::from(item.kind);
        Self {
            kind,
            id: kind.render(item.id),
        }
    }
}

fn memory_ids(ids: Vec<WireMemoryId>) -> Vec<String> {
    ids.into_iter().map(|id| id.to_string()).collect()
}

fn trace_items(items: Vec<RecallTraceDroppedId>) -> Vec<TraceItemDto> {
    items.into_iter().map(TraceItemDto::from).collect()
}

#[derive(Debug, Serialize)]
pub struct RecallTraceDiagnosticsDto {
    pub lexical_terms: Vec<String>,
    pub scorer_promotions: Vec<RecallTraceScorerPromotionDto>,
    pub scores: Vec<RecallTraceScoreDto>,
    pub graph_seed_ids: Vec<String>,
    pub graph_peer_ids: Vec<String>,
    pub graph_truncations: u64,
}

#[derive(Debug, Serialize)]
pub struct RecallTraceScorerPromotionDto {
    pub scorer: String,
    pub memory_ids: Vec<String>,
}

#[derive(Debug, Serialize)]
pub struct RecallTraceScoreDto {
    pub memory_id: String,
    pub before_weight: f64,
    pub after_weight: Option<f64>,
    pub rank_before_diversity: Option<u32>,
    pub rank_after_diversity: Option<u32>,
}

impl From<RecallTraceDiagnostics> for RecallTraceDiagnosticsDto {
    fn from(value: RecallTraceDiagnostics) -> Self {
        Self {
            lexical_terms: value.lexical_terms,
            scorer_promotions: value
                .scorer_promotions
                .into_iter()
                .map(|promotion| RecallTraceScorerPromotionDto {
                    scorer: promotion.scorer,
                    memory_ids: memory_ids(promotion.memory_ids),
                })
                .collect(),
            scores: value
                .scores
                .into_iter()
                .map(|score| RecallTraceScoreDto {
                    memory_id: score.memory_id.to_string(),
                    before_weight: score.before_weight,
                    after_weight: score.after_weight,
                    rank_before_diversity: score.rank_before_diversity,
                    rank_after_diversity: score.rank_after_diversity,
                })
                .collect(),
            graph_seed_ids: memory_ids(value.graph_seed_ids),
            graph_peer_ids: memory_ids(value.graph_peer_ids),
            graph_truncations: value.graph_truncations,
        }
    }
}

/// `trace` on `POST /v1/recall` with `include_trace`: Brain's read pipeline,
/// lane by lane. Memory ids are decimal strings; other item ids are UUIDs
/// tagged with their `kind`.
#[derive(Debug, Serialize)]
pub struct RecallTraceDto {
    pub occurrence: RecallTraceOccurrenceDto,
    pub diagnostics: RecallTraceDiagnosticsDto,
    pub retrievers: Vec<RecallTraceRetrieverDto>,
    pub space_reads: Vec<RecallTraceSpaceReadDto>,
    pub filter_chain: RecallTraceFilterChainDto,
    pub rerank: Option<RecallTraceRerankDto>,
    pub total_latency_ms: f64,
    pub fusion: Option<RecallTraceFusionDto>,
    pub assembly: RecallTraceAssemblyDto,
    pub resolution: RecallTraceResolutionDto,
    pub embed: RecallTraceEmbedDto,
}

#[derive(Debug, Serialize)]
pub struct RecallTraceOccurrenceDto {
    pub seeds: usize,
    pub admissions: usize,
    pub visited: usize,
    pub cap: Option<RecallTraceOccurrenceCapDto>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RecallTraceOccurrenceCapDto {
    RecordSeeds,
    Peers,
    Visited,
    Candidates,
    Hydration,
    Deadline,
}

impl From<brain_db_sdk::wire::types::RecallTraceOccurrenceCap> for RecallTraceOccurrenceCapDto {
    fn from(cap: brain_db_sdk::wire::types::RecallTraceOccurrenceCap) -> Self {
        use brain_db_sdk::wire::types::RecallTraceOccurrenceCap;

        match cap {
            RecallTraceOccurrenceCap::RecordSeeds => Self::RecordSeeds,
            RecallTraceOccurrenceCap::Peers => Self::Peers,
            RecallTraceOccurrenceCap::Visited => Self::Visited,
            RecallTraceOccurrenceCap::Candidates => Self::Candidates,
            RecallTraceOccurrenceCap::Hydration => Self::Hydration,
            RecallTraceOccurrenceCap::Deadline => Self::Deadline,
        }
    }
}

impl RecallTraceDto {
    /// The trace, each space read named by `spaces`.
    #[must_use]
    pub fn new(t: RecallTrace, spaces: &SpaceNames) -> Self {
        Self {
            occurrence: RecallTraceOccurrenceDto {
                seeds: t.occurrence.seeds,
                admissions: t.occurrence.admissions,
                visited: t.occurrence.visited,
                cap: t.occurrence.cap.map(Into::into),
            },
            diagnostics: t.diagnostics.into(),
            retrievers: t
                .retrievers
                .into_iter()
                .map(|r| RecallTraceRetrieverDto {
                    name: r.name.into(),
                    status: retriever_status(r.status),
                    status_detail: r.status_detail,
                    latency_ms: r.latency_ms,
                    candidate_count: r.candidate_count,
                    candidates: r
                        .candidates
                        .into_iter()
                        .map(|c| {
                            let kind = TraceItemKindDto::from(c.kind);
                            RecallTraceCandidateDto {
                                kind,
                                id: kind.render(c.item_id),
                                text: c.text,
                                score: c.score,
                            }
                        })
                        .collect(),
                })
                .collect(),
            space_reads: t
                .space_reads
                .into_iter()
                .map(|read| RecallTraceSpaceReadDto {
                    space_id: spaces.name(&read.space),
                    tip: read.tip.map(|tip| RecallTraceSpaceTipDto {
                        frames: tip.frames,
                        rows: tip.rows,
                    }),
                    coverage: coverage(read.coverage),
                    strategy: read_strategy(read.strategy),
                    frames_opened: read.frames_opened,
                    rows_scored: read.rows_scored,
                    rows_dropped_dead: read.rows_dropped_dead,
                    hits: read.hits,
                    latency_micros: read.latency_micros,
                })
                .collect(),
            filter_chain: t.filter_chain.into(),
            rerank: t.rerank.map(|r| RecallTraceRerankDto {
                applied: r.applied,
                candidates: r.candidates,
                latency_ms: r.latency_ms,
                before_order: memory_ids(r.before_order),
                after_order: memory_ids(r.after_order),
            }),
            total_latency_ms: t.total_latency_ms,
            fusion: t.fusion.map(|f| RecallTraceFusionDto {
                items: f
                    .items
                    .into_iter()
                    .map(|item| RecallTraceFusionItemDto {
                        memory_id: item.memory_id.to_string(),
                        rrf_score: item.rrf_score,
                        lane_scores: item
                            .lane_scores
                            .into_iter()
                            .map(|(lane, score)| LaneScoreDto {
                                retriever: lane.into(),
                                score,
                            })
                            .collect(),
                    })
                    .collect(),
            }),
            assembly: t.assembly.into(),
            resolution: RecallTraceResolutionDto {
                outcome: resolution_outcome(t.resolution.outcome),
                gaps: t
                    .resolution
                    .gaps
                    .into_iter()
                    .map(|g| RecallTraceGapDto {
                        item: g.item.into(),
                        reason: g.reason.map(drop_reason),
                    })
                    .collect(),
            },
            embed: RecallTraceEmbedDto {
                cue_latency_ms: t.embed.cue_latency_ms,
                query_latency_ms: t.embed.query_latency_ms,
                query_reused_cue: t.embed.query_reused_cue,
                query_hedge_fired: t.embed.query_hedge_fired,
                query_hedge_won: t.embed.query_hedge_won,
            },
        }
    }
}

impl From<RecallTraceFilterChain> for RecallTraceFilterChainDto {
    fn from(f: RecallTraceFilterChain) -> Self {
        Self {
            before: f.before,
            after_type: f.after_type,
            after_temporal: f.after_temporal,
            after_confidence: f.after_confidence,
            after_tombstone: f.after_tombstone,
            after_supersession: f.after_supersession,
            after_as_of: f.after_as_of,
            after_limit: f.after_limit,
            dropped_by_type: memory_ids(f.dropped_by_type),
            dropped_by_temporal: memory_ids(f.dropped_by_temporal),
            dropped_by_confidence: memory_ids(f.dropped_by_confidence),
            dropped_by_tombstone: memory_ids(f.dropped_by_tombstone),
            dropped_by_supersession: trace_items(f.dropped_by_supersession),
            dropped_by_as_of: trace_items(f.dropped_by_as_of),
            dropped_by_limit: trace_items(f.dropped_by_limit),
        }
    }
}

impl From<RecallTraceAssembly> for RecallTraceAssemblyDto {
    fn from(a: RecallTraceAssembly) -> Self {
        Self {
            graph_only: memory_ids(a.graph_only),
            statement_sourced: a
                .statement_sourced
                .into_iter()
                .map(|s| RecallTraceStatementSourceDto {
                    memory_id: s.memory_id.to_string(),
                    statement_id: uuid_string(&s.statement_id),
                    fused_rank: s.fused_rank,
                    fused_score: s.fused_score,
                })
                .collect(),
            projector_dropped: a
                .projector_dropped
                .into_iter()
                .map(|d| RecallTraceProjectorDropDto {
                    item: d.item.into(),
                    cause: projector_drop_cause(d.cause),
                })
                .collect(),
            order_into_resolution: memory_ids(a.order_into_resolution),
        }
    }
}

/// One retriever lane's run.
#[derive(Debug, Serialize)]
pub struct RecallTraceRetrieverDto {
    pub name: RetrieverNameDto,
    pub status: RetrieverStatusDto,
    pub status_detail: String,
    pub latency_ms: f64,
    pub candidate_count: u32,
    pub candidates: Vec<RecallTraceCandidateDto>,
}

/// A lane's outcome.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RetrieverStatusDto {
    Success,
    Skipped,
    Timeout,
    Failure,
}

fn retriever_status(status: RecallTraceRetrieverStatus) -> RetrieverStatusDto {
    match status {
        RecallTraceRetrieverStatus::Success => RetrieverStatusDto::Success,
        RecallTraceRetrieverStatus::Skipped => RetrieverStatusDto::Skipped,
        RecallTraceRetrieverStatus::Timeout => RetrieverStatusDto::Timeout,
        RecallTraceRetrieverStatus::Failure => RetrieverStatusDto::Failure,
    }
}

/// One candidate a lane surfaced, in the lane's rank order.
#[derive(Debug, Serialize)]
pub struct RecallTraceCandidateDto {
    pub kind: TraceItemKindDto,
    pub id: String,
    pub text: String,
    pub score: f32,
}

/// One space the recall read. `space_id` names it as the deployment does;
/// `null` for a space whose name the edge cannot learn.
#[derive(Debug, Serialize)]
pub struct RecallTraceSpaceReadDto {
    pub space_id: Option<String>,
    pub tip: Option<RecallTraceSpaceTipDto>,
    pub coverage: CoverageDto,
    pub strategy: ReadStrategyDto,
    pub frames_opened: Option<u64>,
    pub rows_scored: Option<u64>,
    pub rows_dropped_dead: Option<u64>,
    pub hits: u64,
    pub latency_micros: u64,
}

/// The size of a space's unindexed tail when it was read.
#[derive(Debug, Serialize)]
pub struct RecallTraceSpaceTipDto {
    pub frames: u64,
    pub rows: u64,
}

/// How far the space's index covered its rows.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CoverageDto {
    Empty,
    Covered,
    Behind,
    Diverged,
    Unavailable,
}

fn coverage(c: RecallTraceCoverage) -> CoverageDto {
    match c {
        RecallTraceCoverage::Empty => CoverageDto::Empty,
        RecallTraceCoverage::Covered => CoverageDto::Covered,
        RecallTraceCoverage::Behind => CoverageDto::Behind,
        RecallTraceCoverage::Diverged => CoverageDto::Diverged,
        RecallTraceCoverage::Unavailable => CoverageDto::Unavailable,
    }
}

/// How the space's vectors were scored.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ReadStrategyDto {
    Rescore,
    CodesThenRescore,
    ResidentHnsw,
    SharedHnsw,
    Mixed,
}

fn read_strategy(s: RecallTraceReadStrategy) -> ReadStrategyDto {
    match s {
        RecallTraceReadStrategy::Rescore => ReadStrategyDto::Rescore,
        RecallTraceReadStrategy::CodesThenRescore => ReadStrategyDto::CodesThenRescore,
        RecallTraceReadStrategy::ResidentHnsw => ReadStrategyDto::ResidentHnsw,
        RecallTraceReadStrategy::SharedHnsw => ReadStrategyDto::SharedHnsw,
        RecallTraceReadStrategy::Mixed => ReadStrategyDto::Mixed,
    }
}

/// How the candidate set narrowed, step by step, and what each step dropped.
#[derive(Debug, Serialize)]
pub struct RecallTraceFilterChainDto {
    pub before: u32,
    pub after_type: u32,
    pub after_temporal: u32,
    pub after_confidence: u32,
    pub after_tombstone: u32,
    pub after_supersession: u32,
    pub after_as_of: u32,
    pub after_limit: u32,
    pub dropped_by_type: Vec<String>,
    pub dropped_by_temporal: Vec<String>,
    pub dropped_by_confidence: Vec<String>,
    pub dropped_by_tombstone: Vec<String>,
    pub dropped_by_supersession: Vec<TraceItemDto>,
    pub dropped_by_as_of: Vec<TraceItemDto>,
    pub dropped_by_limit: Vec<TraceItemDto>,
}

/// What the reranker did to the order.
#[derive(Debug, Serialize)]
pub struct RecallTraceRerankDto {
    pub applied: bool,
    pub candidates: u32,
    pub latency_ms: f64,
    pub before_order: Vec<String>,
    pub after_order: Vec<String>,
}

/// Reciprocal-rank fusion, item by item.
#[derive(Debug, Serialize)]
pub struct RecallTraceFusionDto {
    pub items: Vec<RecallTraceFusionItemDto>,
}

/// One fused memory and each lane's contribution.
#[derive(Debug, Serialize)]
pub struct RecallTraceFusionItemDto {
    pub memory_id: String,
    pub rrf_score: f32,
    pub lane_scores: Vec<LaneScoreDto>,
}

/// One lane's score for a fused memory.
#[derive(Debug, Serialize)]
pub struct LaneScoreDto {
    pub retriever: RetrieverNameDto,
    pub score: f32,
}

/// How the fused set became the answer's memories.
#[derive(Debug, Serialize)]
pub struct RecallTraceAssemblyDto {
    pub graph_only: Vec<String>,
    pub statement_sourced: Vec<RecallTraceStatementSourceDto>,
    pub projector_dropped: Vec<RecallTraceProjectorDropDto>,
    pub order_into_resolution: Vec<String>,
}

/// A memory that entered the answer as a statement's evidence.
#[derive(Debug, Serialize)]
pub struct RecallTraceStatementSourceDto {
    pub memory_id: String,
    pub statement_id: String,
    pub fused_rank: u32,
    pub fused_score: f32,
}

/// An item the projector left out, and why.
#[derive(Debug, Serialize)]
pub struct RecallTraceProjectorDropDto {
    pub item: TraceItemDto,
    pub cause: ProjectorDropCauseDto,
}

/// Why the projector left an item out.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ProjectorDropCauseDto {
    NotMemoryBacked,
    StatementHasNoEvidenceMemory,
    DuplicateMemory,
    MemoryRowMissing,
    MemoryTombstoned,
    OutOfCallerScope,
}

fn projector_drop_cause(c: RecallTraceProjectorDropCause) -> ProjectorDropCauseDto {
    match c {
        RecallTraceProjectorDropCause::NotMemoryBacked => ProjectorDropCauseDto::NotMemoryBacked,
        RecallTraceProjectorDropCause::StatementHasNoEvidenceMemory => {
            ProjectorDropCauseDto::StatementHasNoEvidenceMemory
        }
        RecallTraceProjectorDropCause::DuplicateMemory => ProjectorDropCauseDto::DuplicateMemory,
        RecallTraceProjectorDropCause::MemoryRowMissing => ProjectorDropCauseDto::MemoryRowMissing,
        RecallTraceProjectorDropCause::MemoryTombstoned => ProjectorDropCauseDto::MemoryTombstoned,
        RecallTraceProjectorDropCause::OutOfCallerScope => ProjectorDropCauseDto::OutOfCallerScope,
    }
}

/// How the declared answer shape was resolved, and what it could not show.
#[derive(Debug, Serialize)]
pub struct RecallTraceResolutionDto {
    pub outcome: ResolutionOutcomeDto,
    pub gaps: Vec<RecallTraceGapDto>,
}

/// The resolution's outcome.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ResolutionOutcomeDto {
    NotDeclared,
    Honoured,
    DisplacedContested,
    DisplacedEmptyNoCell,
    DisplacedEmptyNoCurrentClaim,
    DisplacedEmptyNotInForce,
    DisplacedOneCurrentClaim,
    DisplacedMultiValued,
}

fn resolution_outcome(o: RecallTraceResolutionOutcome) -> ResolutionOutcomeDto {
    use RecallTraceResolutionOutcome as W;
    match o {
        W::NotDeclared => ResolutionOutcomeDto::NotDeclared,
        W::Honoured => ResolutionOutcomeDto::Honoured,
        W::DisplacedContested => ResolutionOutcomeDto::DisplacedContested,
        W::DisplacedEmptyNoCell => ResolutionOutcomeDto::DisplacedEmptyNoCell,
        W::DisplacedEmptyNoCurrentClaim => ResolutionOutcomeDto::DisplacedEmptyNoCurrentClaim,
        W::DisplacedEmptyNotInForce => ResolutionOutcomeDto::DisplacedEmptyNotInForce,
        W::DisplacedOneCurrentClaim => ResolutionOutcomeDto::DisplacedOneCurrentClaim,
        W::DisplacedMultiValued => ResolutionOutcomeDto::DisplacedMultiValued,
    }
}

/// Evidence the answer rests on but does not carry, and why.
#[derive(Debug, Serialize)]
pub struct RecallTraceGapDto {
    pub item: TraceItemDto,
    pub reason: Option<DropReasonDto>,
}

/// Why evidence was left out of the answer.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DropReasonDto {
    Filter,
    Exclude,
    Budget,
    Diversity,
    LaneDeclined,
}

fn drop_reason(r: RecallTraceDropReason) -> DropReasonDto {
    match r {
        RecallTraceDropReason::Filter => DropReasonDto::Filter,
        RecallTraceDropReason::Exclude => DropReasonDto::Exclude,
        RecallTraceDropReason::Budget => DropReasonDto::Budget,
        RecallTraceDropReason::Diversity => DropReasonDto::Diversity,
        RecallTraceDropReason::LaneDeclined => DropReasonDto::LaneDeclined,
    }
}

/// Where the query embedding's latency went.
#[derive(Debug, Serialize)]
pub struct RecallTraceEmbedDto {
    pub cue_latency_ms: f64,
    pub query_latency_ms: f64,
    pub query_reused_cue: bool,
    /// The query embed was still open at the deployment's hedge delay and
    /// sent its one duplicate request; `query_latency_ms` covers both.
    pub query_hedge_fired: bool,
    /// The query vector came from the hedge rather than the first request.
    pub query_hedge_won: bool,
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
            event_result: None,
            evidence_complete,
            cumulative_count: u32::try_from(memories.len()).unwrap_or(u32::MAX),
            memories,
            is_final: true,
            estimated_remaining: Some(0),
            trace: None,
        }
    }

    /// The request's own space: storage id `[0xAA; 16]`, public id `own`.
    fn names() -> SpaceNames {
        SpaceNames::own([0xAA; 16], "own".into())
    }

    fn sample_result(tag: u8, text: &str) -> MemoryResult {
        MemoryResult {
            speaker: None,
            memory_id: u128::from(tag),
            text: text.into(),
            similarity_score: 0.9,
            confidence: 0.8,
            salience: 0.5,
            kind: MemoryKindWire::Semantic,
            space_id: [tag; 16],
            session_id: 0,
            ingested_at: 1,
            last_accessed_at_unix_nanos: 1,
            edges: None,
            contributing_retrievers: vec![],
            matched_statements: vec![],
            exchange: vec![brain_db_sdk::wire::types::ExchangeMember {
                memory_id: u128::from(tag),
                text: text.into(),
                created_at: None,
                promoted_assertion: None,
                ingested_at: 1,
                speaker: None,
                matched: true,
            }],
            fused_score: 0.7,
            rerank_score: None,
            salience_initial: 0.5,
            access_count: 0,
            lsn: 1,
            flags: 0,
            consolidated_at_unix_nanos: None,
            created_at: None,
            promoted_assertion: None,
            edges_out_count: 0,
            edges_in_count: 0,
            graph: None,
        }
    }

    #[test]
    fn list_query_refuses_a_bad_dir_and_defaults_the_rest() {
        let over = MemoryListQuery {
            limit: Some(100),
            cursor: None,
            dir: None,
            include_tombstoned: None,
            ..MemoryListQuery::default()
        };
        let req = over.to_request().unwrap();
        assert_eq!(req.limit, 100);
        assert!(matches!(req.dir, MemoryListDirWire::Desc)); // default
        assert_eq!(req.cursor, [] as [u8; 0]);
        assert!(!req.include_tombstoned);

        let asc = MemoryListQuery {
            limit: None,
            cursor: Some("2a00ff".into()),
            dir: Some(" asc ".into()),
            include_tombstoned: Some(true),
            ..MemoryListQuery::default()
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
                ..MemoryListQuery::default()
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
                ..MemoryListQuery::default()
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
            ingested_at: 1_700_000_000,
            edges_out_count: 0,
            embedding_model_fp: [0; 16],
            pending_stages: vec![],
            has_active_schema: true,
            trace: None,
        };
        let dto = EncodeResponseDto::new(resp, "own".into());
        assert_eq!(dto.memory_id, "7"); // 128-bit id -> decimal string
        assert!(dto.was_deduplicated);
        assert_eq!(dto.salience.to_bits(), 0.42f32.to_bits());
        assert_eq!(dto.kind, MemoryKindDto::Consolidated);
        assert_eq!(
            dto.space_id, "own",
            "the public id, never Brain's storage id"
        );
        assert_eq!(dto.ingested_at, "1700000000");
        assert_eq!(dto.auto_edges_added, 3);
    }

    #[test]
    fn every_answer_shape_has_its_own_json_name() {
        let cases = [
            (AnswerShapeWire::Singular, "singular"),
            (AnswerShapeWire::Set, "set"),
            (AnswerShapeWire::Contested, "contested"),
            (AnswerShapeWire::Scalar, "scalar"),
            (AnswerShapeWire::Empty, "empty"),
            (AnswerShapeWire::Passages, "passages"),
        ];
        for (shape, expected) in cases {
            let dto = RecallResponseDto::from_frames(
                vec![recall_frame(shape, true, vec![sample_result(0xAA, "hit")])],
                &names(),
                true,
            );
            assert_eq!(dto.shape, expected);
            assert_eq!(dto.memories.len(), 1);
            assert_eq!(dto.memories[0].memory_id, "170"); // 0xAA decimal
            assert_eq!(dto.memories[0].text, "hit");
            assert_eq!(dto.memories[0].kind, MemoryKindDto::Semantic);
            assert_eq!(dto.memories[0].space_id.as_deref(), Some("own"));
        }
    }

    /// The answer header is decided before retrieval runs, so every frame
    /// carries it identically and the final one speaks for the recall. An
    /// incomplete verdict must survive the fold: it is the engine saying
    /// *this is the answer and I could not show you all of it*.
    #[test]
    fn the_evidence_verdict_survives_the_fold_across_frames() {
        let dto = RecallResponseDto::from_frames(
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
            &names(),
            true,
        );
        assert!(!dto.evidence_complete);
        assert_eq!(dto.memories.len(), 2, "frames are flattened");
    }

    /// A recall that streamed nothing answered nothing. That is `passages`
    /// with no memories — never `empty`, which would claim a cell was read
    /// and found to hold no claim in force.
    #[test]
    fn a_recall_that_streamed_no_frame_is_passages_and_not_empty() {
        let dto = RecallResponseDto::from_frames(Vec::new(), &names(), true);
        assert_eq!(dto.shape, "passages");
        assert!(!dto.evidence_complete);
        assert!(dto.memories.is_empty());
    }

    /// Every enumerated value is a snake_case name and the claims cursor is
    /// hex; no field of a recall answer is a number standing for a name.
    #[test]
    fn a_recall_answer_carries_names_and_a_hex_cursor() {
        use brain_db_sdk::wire::types::{
            ClaimView, EdgeKindWire, EdgeView, EmptyReasonWire, ShapeDispositionWire,
        };
        let mut frame = recall_frame(
            AnswerShapeWire::Empty,
            true,
            vec![MemoryResult {
                speaker: None,
                contributing_retrievers: vec![
                    RetrieverNameWire::Semantic,
                    RetrieverNameWire::Lexical,
                ],
                edges: Some(vec![EdgeView {
                    target: 5,
                    kind: EdgeKindWire::FollowedBy,
                    weight: 0.5,
                }]),
                ..sample_result(0xAA, "hit")
            }],
        );
        frame.shape_disposition = ShapeDispositionWire::Displaced;
        frame.empty_reason = Some(EmptyReasonWire::NotInForce);
        frame.emptied_by_state = Some(ClaimStateWire::Retracted);
        frame.claims_next_cursor = vec![0x0a, 0xff];
        frame.claims = vec![ClaimView {
            statement_id: [1; 16],
            object_label: "x".into(),
            object_entity_id: None,
            state: ClaimStateWire::Unspecified,
            tier: 3,
            confidence: 0.5,
            valid_from_unix_nanos: 0,
            valid_to_unix_nanos: 0,
            evidence: vec![7],
        }];
        let json =
            serde_json::to_value(RecallResponseDto::from_frames(vec![frame], &names(), true))
                .expect("serialize");
        assert_eq!(json["shape_disposition"], "displaced");
        assert_eq!(json["empty_reason"], "not_in_force");
        assert_eq!(json["emptied_by_state"], "retracted");
        assert_eq!(json["claims_next_cursor"], "0aff");
        assert_eq!(json["claims"][0]["state"], "unknown");
        assert_eq!(json["claims"][0]["tier"], "curated");
        let hit = &json["memories"][0];
        assert_eq!(hit["kind"], "semantic");
        assert_eq!(hit["space_id"], "own");
        assert_eq!(
            hit["contributing_retrievers"],
            serde_json::json!(["semantic", "lexical"])
        );
        assert_eq!(hit["edges"][0]["kind"], "followed_by");
    }

    /// An exhausted claims list carries no cursor key at all.
    #[test]
    fn an_exhausted_claims_list_has_no_cursor() {
        let json = serde_json::to_value(RecallResponseDto::from_frames(
            vec![recall_frame(AnswerShapeWire::Passages, true, Vec::new())],
            &names(),
            true,
        ))
        .expect("serialize");
        assert!(json.get("claims_next_cursor").is_none(), "{json}");
    }

    /// A namespace-scoped hit from another space is named by the space name
    /// that derives its storage id; one no listed name derives is `null`.
    #[test]
    fn a_foreign_hit_is_named_from_the_listing_or_null() {
        let own = brain_db_sdk::derive_space_id("acme", "own");
        let other = brain_db_sdk::derive_space_id("acme", "notes");
        let spaces = SpaceNames::own(own, "own".into()).with_listed("acme", ["own", "", "notes"]);
        assert_eq!(spaces.name(&own).as_deref(), Some("own"));
        assert_eq!(spaces.name(&other).as_deref(), Some("notes"));
        assert_eq!(spaces.name(&[9; 16]), None);
        let hit = MemoryHit::new(
            MemoryResult {
                speaker: None,
                space_id: [9; 16],
                ..sample_result(1, "elsewhere")
            },
            &spaces,
            true,
        );
        let json = serde_json::to_value(&hit).expect("serialize");
        assert!(json["space_id"].is_null(), "{json}");
    }

    #[test]
    fn only_a_frame_naming_another_space_needs_the_listing() {
        let own = [0xAA; 16];
        let mine = recall_frame(
            AnswerShapeWire::Passages,
            true,
            vec![sample_result(0xAA, "a")],
        );
        assert!(!crate::port::space_names::foreign_spaces(
            std::slice::from_ref(&mine),
            &own
        ));
        let theirs = recall_frame(
            AnswerShapeWire::Passages,
            true,
            vec![sample_result(0xBB, "b")],
        );
        assert!(crate::port::space_names::foreign_spaces(
            &[mine, theirs],
            &own
        ));
    }

    /// Request enums are names; a number or an unknown name is refused.
    #[test]
    fn request_enums_are_names_only() {
        let body: RecallBody = serde_json::from_str(
            r#"{"query":"q","want":"singular","kind_filter":["episodic","consolidated"],"claims_cursor":"0aff"}"#,
        )
        .expect("names parse");
        assert_eq!(body.want, Some(WantDto::Singular));
        assert_eq!(
            body.kind_filter().unwrap(),
            Some(vec![MemoryKindWire::Episodic, MemoryKindWire::Consolidated])
        );
        assert_eq!(body.claims_cursor().unwrap(), vec![0x0a, 0xff]);
        assert!(serde_json::from_str::<RecallBody>(r#"{"query":"q","want":0}"#).is_err());
        let scoped: RecallBody =
            serde_json::from_str(r#"{"query":"q","scope":"namespace"}"#).unwrap();
        assert_eq!(scoped.scope, Some(RecallScopeDto::Namespace));
        assert!(
            serde_json::from_str::<RecallBody>(r#"{"query":"q","scope":"Namespace"}"#).is_err()
        );
        assert!(serde_json::from_str::<RecallBody>(r#"{"query":"q","kind_filter":[1]}"#).is_err());
        let unknown: RecallBody =
            serde_json::from_str(r#"{"query":"q","kind_filter":["unknown"]}"#).unwrap();
        assert!(unknown.kind_filter().is_err());
        let bad_cursor: RecallBody =
            serde_json::from_str(r#"{"query":"q","claims_cursor":"zz"}"#).unwrap();
        assert!(bad_cursor.claims_cursor().is_err());

        let encode: EncodeBody = serde_json::from_str(r#"{"text":"x","wait":"derived"}"#).unwrap();
        assert_eq!(encode.wait, WaitModeDto::Derived);
        assert!(serde_json::from_str::<EncodeBody>(r#"{"text":"x","wait":1}"#).is_err());

        let list: MemoryListQuery =
            serde_json::from_str(r#"{"sort":"last_accessed","time_axis":"occurred"}"#).unwrap();
        let req = list.to_request().unwrap();
        assert_eq!(req.sort, MemoryListSortWire::LastAccessed);
        assert_eq!(req.time_axis, MemoryListTimeAxisWire::Occurred);
    }

    #[test]
    fn pending_stages_are_names() {
        let resp = EncodeResponse {
            memory_id: 1,
            was_deduplicated: false,
            salience: 0.5,
            auto_edges_added: 0,
            lsn: 1,
            space_id: [0xAB; 16],
            session_id: 0,
            kind: MemoryKindWire::Episodic,
            ingested_at: 1,
            edges_out_count: 0,
            embedding_model_fp: [0; 16],
            pending_stages: vec![
                StageKind::AutoEdge,
                StageKind::TemporalEdge,
                StageKind::Extractor,
            ],
            has_active_schema: false,
            trace: None,
        };
        let json = serde_json::to_value(EncodeResponseDto::new(resp, "own".into())).unwrap();
        assert_eq!(
            json["pending_stages"],
            serde_json::json!(["auto_edge", "temporal_edge", "extractor"])
        );
        assert_eq!(json["kind"], "episodic");
        assert_eq!(json["space_id"], "own");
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
            ingested_at: 10,
            created_at: None,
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
        let dto = MemoryListPageDto::from_frames(frames, "own");
        assert_eq!(dto.items.len(), 2);
        assert_eq!(dto.items[0].statement_count, 1);
        assert_eq!(dto.items[1].relation_count, 3);
        assert_eq!(dto.next_cursor.as_deref(), Some("2aff"));
        let row = serde_json::to_value(&dto.items[0]).expect("serialize");
        assert_eq!(row["kind"], "semantic");
        assert_eq!(row["state"], "active");
        assert_eq!(row["space_id"], "own");

        // An empty tail cursor means "exhausted" -> omitted.
        let done = MemoryListPageDto::from_frames(
            vec![MemoryListResponseFrame {
                items: vec![sample_list_item(3)],
                next_cursor: Vec::new(),
                cumulative_count: 1,
                is_final: true,
            }],
            "own",
        );
        assert!(done.next_cursor.is_none());
    }

    /// A caller that does not set `include_graph` sees no `graph` key at all,
    /// not `null` — `skip_serializing_if` keeps the response unchanged for
    /// them.
    #[test]
    fn a_hit_without_enrichment_gains_no_key() {
        let hit = MemoryHit::new(sample_result(7, "t"), &names(), true);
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
        let reranked = MemoryHit::new(
            MemoryResult {
                speaker: None,
                similarity_score: 0.0,
                fused_score: 0.0635,
                rerank_score: Some(4.25),
                ..sample_result(1, "lexical only")
            },
            &names(),
            true,
        );
        let json = wire_json(&reranked);
        assert_eq!(json["similarity_score"].as_f64(), Some(0.0));
        assert_eq!(json["fused_score"].as_f64(), Some(0.0635));
        assert_eq!(json["rerank_score"].as_f64(), Some(4.25));

        let unreranked = MemoryHit::new(
            MemoryResult {
                speaker: None,
                rerank_score: None,
                ..sample_result(2, "not reranked")
            },
            &names(),
            true,
        );
        let json = wire_json(&unreranked);
        assert_eq!(json["fused_score"].as_f64(), Some(0.7));
        assert!(
            json.get("rerank_score")
                .is_some_and(serde_json::Value::is_null),
            "an unreranked hit carries rerank_score: null, not an absent key: {json}"
        );
    }

    /// Entity and statement ids are UUIDs, the form the entity and statement
    /// routes take them in.
    #[test]
    fn enrichment_maps_across_and_renders_its_ids_as_uuids() {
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
                polarity: brain_db_sdk::wire::types::TracePolarity::Affirmed,
                modality: TraceModality::Habitual,
            }],
        };
        let dto = RecallGraphDto::from(g);
        assert_eq!(dto.relations[0].modality, Modality::Actual);
        assert_eq!(dto.relations[0].recurrence, Recurrence::Recurring);

        assert_eq!(dto.entities[0].id, "11111111-1111-1111-1111-111111111111");
        assert_eq!(dto.entities[0].type_qname, "brain:Person");
        assert_eq!(dto.statements[0].id, "22222222-2222-2222-2222-222222222222");
        // Entity-ness comes from the id, not the label: a literal whose text
        // equals an entity's name breaks a label-based guess.
        assert_eq!(
            dto.statements[0].object_entity_id.as_deref(),
            Some("33333333-3333-3333-3333-333333333333")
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
    fn inspect_maps_stages_and_renders_graph_ids_as_uuids() {
        let resp = MemoryInspectResponse {
            memory_id: 0,
            text: "hello".into(),
            artifact: EncodeStageArtifact {
                vector: vec![0.1, 0.2],
                record: Some(EncodeStageRecord {
                    memory_id: 0,
                    kind: 1,
                    salience: 0.5,
                    ingested_at: 1,
                    created_at: None,
                    vector_dim: 384,
                    text_len: 5,
                    lsn: 7,
                }),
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
                        polarity: None,
                        modality: None,
                    }],
                }),
                receipt: None,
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
            source_context: None,
            assertion_inspect: None,
            diagnostics: None,
        };
        let dto = MemoryInspectDto::from(resp);
        assert_eq!(dto.text, "hello");
        assert_eq!(dto.artifact.vector, vec![0.1, 0.2]);
        assert_eq!(dto.artifact.record.as_ref().unwrap().vector_dim, 384);
        let graph = dto.artifact.graph.unwrap();
        assert_eq!(graph.nodes[0].id, "11111111-1111-1111-1111-111111111111");
        assert_eq!(
            graph.edges[0].source,
            "11111111-1111-1111-1111-111111111111"
        );
        assert_eq!(
            graph.edges[0].target,
            "22222222-2222-2222-2222-222222222222"
        );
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
    fn inspect_preserves_the_engine_edge_total_and_truncation() {
        let edge = || MemoryEdgeWire {
            kind: EdgeKindWire::Caused,
            direction: EdgeDirectionWire::Outgoing,
            peer: 5,
            weight: 0.5,
            created_at_unix_nanos: 1,
            annotation: None,
        };
        let bundle = EncodeStageArtifact::default;

        let cut = MemoryInspectDto::from(MemoryInspectResponse {
            memory_id: 1,
            text: String::new(),
            artifact: bundle(),
            edges: vec![edge()],
            edge_total_count: Some(900),
            edges_truncated: true,
            source_context: None,
            assertion_inspect: None,
            diagnostics: None,
        });
        assert_eq!(cut.edges.len(), 1);
        assert_eq!(cut.edge_total_count, Some(900));
        assert!(cut.edges_truncated);

        let engine_zero = MemoryInspectDto::from(MemoryInspectResponse {
            memory_id: 2,
            text: String::new(),
            artifact: bundle(),
            edges: vec![edge(), edge()],
            edge_total_count: Some(0),
            edges_truncated: false,
            source_context: None,
            assertion_inspect: None,
            diagnostics: None,
        });
        assert_eq!(engine_zero.edges.len(), 2);
        assert_eq!(engine_zero.edge_total_count, Some(0));
        assert!(!engine_zero.edges_truncated);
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
    pub source_context: Option<SourceContextDto>,
    /// The embedding.
    pub vector: Vec<f32>,
    /// A 16-byte identifier for the model that produced it, lowercase hex
    /// (32 characters).
    pub model_fingerprint: String,
    /// Optional session id.
    #[serde(default)]
    pub session: Option<u64>,
    /// The memory's kind; `episodic` when omitted.
    #[serde(default)]
    pub kind: Option<MemoryKindDto>,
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
    #[serde(flatten, deserialize_with = "reject_retired_source_fields")]
    _other: RemainingWriteFields,
}

const fn default_deduplicate() -> bool {
    true
}

impl EncodeVectorBody {
    /// Build the wire request.
    ///
    /// # Errors
    /// A malformed fingerprint or an unknown memory kind.
    pub fn to_request(self) -> Result<EncodeVectorDirectRequest, String> {
        let fp = hex_decode(&self.model_fingerprint)?;
        let model_fingerprint: [u8; 16] = fp
            .try_into()
            .map_err(|_| "model_fingerprint must be 16 bytes (32 hex characters)".to_string())?;
        let kind = MemoryKindWire::try_from(self.kind.unwrap_or(MemoryKindDto::Episodic))?;
        Ok(EncodeVectorDirectRequest {
            text: self.text,
            source_context: self.source_context.map(Into::into),
            vector: self.vector,
            model_fingerprint,
            session_id: self.session.unwrap_or(0),
            kind,
            salience_hint: self.salience_hint.unwrap_or(0.0),
            edges: Vec::new(),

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
            source_context: None,
            vector: vec![0.1, 0.2],
            model_fingerprint: "000102030405060708090a0b0c0d0e0f".into(),
            session: None,
            kind: None,
            salience_hint: None,
            deduplicate: false,
            _other: RemainingWriteFields,
        }
    }

    #[test]
    fn encode_accepts_source_context_and_refuses_retired_time_fields() {
        let body: EncodeBody =
            serde_json::from_str(r#"{"text":"x","source_context":{"lang":"en-US"}}"#).unwrap();
        assert_eq!(body.source_context.unwrap().lang.as_deref(), Some("en-US"));
        for obsolete in [
            r#"{"text":"x","occurred_at_unix_nanos":7}"#,
            r#"{"text":"x","occurred_at":7}"#,
        ] {
            assert!(serde_json::from_str::<EncodeBody>(obsolete).is_err());
        }
    }

    #[test]
    fn memory_writes_refuse_a_client_ingestion_clock() {
        for field in ["ingested_at", "created_at_unix_nanos"] {
            let clock = format!(r#""{field}":null"#);
            let encode = format!(r#"{{"text":"x",{clock}}}"#);
            let vector = format!(
                r#"{{"text":"x","vector":[0.1],"model_fingerprint":"000102030405060708090a0b0c0d0e0f",{clock}}}"#
            );
            let errors = [
                serde_json::from_str::<EncodeBody>(&encode).unwrap_err(),
                serde_json::from_str::<EncodeVectorBody>(&vector).unwrap_err(),
            ];
            for error in errors {
                assert!(error.to_string().contains(field), "{error}");
            }
        }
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
    fn a_vector_encode_forwards_native_values_and_rejects_unknown_kind() {
        assert_eq!(
            EncodeVectorBody {
                text: "  ".into(),
                ..vector_body()
            }
            .to_request()
            .unwrap()
            .text,
            "  "
        );
        assert_eq!(
            EncodeVectorBody {
                vector: vec![],
                ..vector_body()
            }
            .to_request()
            .unwrap()
            .vector,
            Vec::<f32>::new()
        );
        assert_eq!(
            EncodeVectorBody {
                salience_hint: Some(2.0),
                ..vector_body()
            }
            .to_request()
            .unwrap()
            .salience_hint,
            2.0
        );
        assert!(
            EncodeVectorBody {
                kind: Some(MemoryKindDto::Unknown),
                ..vector_body()
            }
            .to_request()
            .is_err(),
            "`unknown` is not a request kind"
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
    use crate::port::space_names::SpaceNames;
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
            event_result: None,
            evidence_complete: true,
            memories: Vec::new(),
            is_final: true,
            cumulative_count: 0,
            estimated_remaining: Some(0),
            trace: Some(Box::new(RecallTrace {
                occurrence: brain_db_sdk::wire::types::RecallTraceOccurrence::default(),
                diagnostics: super::RecallTraceDiagnostics::default(),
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
                    graph_only: Vec::new(),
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
                    query_reused_cue: false,
                    query_hedge_fired: true,
                    query_hedge_won: true,
                },
            })),
        }
    }

    #[test]
    fn no_trace_on_the_frames_means_nothing_to_serialize() {
        let mut frame = frame_with_trace();
        frame.trace = None;
        assert!(
            RecallResponseDto::from_frames(
                vec![frame],
                &SpaceNames::own([0; 16], "own".into()),
                true
            )
            .trace
            .is_none()
        );
    }

    /// Ids in the trace are strings in their kind's spelling and enums are
    /// names: a memory id decimal, a statement id a UUID, no number lists.
    #[test]
    fn the_trace_renders_names_and_string_ids() {
        let dto = RecallResponseDto::from_frames(
            vec![frame_with_trace()],
            &SpaceNames::own([0; 16], "own".into()),
            true,
        );
        let json = serde_json::to_value(dto.trace.expect("trace")).expect("serialize");
        assert_eq!(json["resolution"]["outcome"], "not_declared");
        assert_eq!(json["resolution"]["gaps"][0]["item"]["kind"], "memory");
        assert_eq!(json["resolution"]["gaps"][0]["item"]["id"], "9");
        assert_eq!(json["resolution"]["gaps"][0]["reason"], "budget");
        assert_eq!(
            json["assembly"]["order_into_resolution"],
            serde_json::json!(["7", "9"])
        );
        assert_eq!(json["embed"]["query_hedge_fired"], true);
        assert_eq!(json["embed"]["query_hedge_won"], true);
    }

    /// A hedge that never fired still reports both flags, as `false`.
    #[test]
    fn an_unfired_hedge_reports_false() {
        let mut frame = frame_with_trace();
        if let Some(trace) = frame.trace.as_mut() {
            trace.embed.query_hedge_fired = false;
            trace.embed.query_hedge_won = false;
        }
        let dto = RecallResponseDto::from_frames(
            vec![frame],
            &SpaceNames::own([0; 16], "own".into()),
            true,
        );
        let json = serde_json::to_value(dto.trace.expect("trace")).expect("serialize");
        assert_eq!(json["embed"]["query_hedge_fired"], false);
        assert_eq!(json["embed"]["query_hedge_won"], false);
    }

    /// Brain's storage id for a space read never reaches the caller: the
    /// request's own space carries its public id, a space the edge cannot
    /// name carries `null`.
    #[test]
    fn a_space_read_is_named_by_its_public_id_or_null() {
        use brain_db_sdk::wire::types::{
            RecallTraceCoverage, RecallTraceReadStrategy, RecallTraceSpaceRead,
        };
        let read = |space: [u8; 16]| RecallTraceSpaceRead {
            space,
            tip: None,
            coverage: RecallTraceCoverage::Unavailable,
            strategy: RecallTraceReadStrategy::SharedHnsw,
            frames_opened: None,
            rows_scored: Some(3),
            rows_dropped_dead: None,
            hits: 1,
            latency_micros: 10,
        };
        let mut frame = frame_with_trace();
        if let Some(trace) = frame.trace.as_mut() {
            trace.space_reads = vec![read([1; 16]), read([2; 16])];
        }
        let dto = RecallResponseDto::from_frames(
            vec![frame],
            &SpaceNames::own([1; 16], "01a26973-210a-7882-a14e-813ac74189d1".into()),
            true,
        );
        let json = serde_json::to_value(dto.trace.expect("trace")).expect("serialize");
        let reads = &json["space_reads"];
        assert_eq!(reads[0]["space_id"], "01a26973-210a-7882-a14e-813ac74189d1");
        assert_eq!(reads[0]["coverage"], "unavailable");
        assert_eq!(reads[0]["strategy"], "shared_hnsw");
        assert!(reads[1]["space_id"].is_null());
        assert!(reads[0].get("space").is_none());
    }
}
