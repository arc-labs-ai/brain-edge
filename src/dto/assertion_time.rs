//! Time values in the public JSON contract: points, precisions, interval
//! bounds and clocks, and the time an assertion states with where its memory
//! cites it. Every read that carries an assertion's time — recall claims and
//! path edges, statements, relations and memory inspection — renders it with
//! these types.
//!
//! An instant is a signed decimal string of Unix nanoseconds; a civil point is
//! a zone-free date-time object.

// The DTOs below mirror the HTTP contract one-for-one: the JSON field names are
// the API, and `tools/http_manifest.py` emits every one of them into
// `contract/http-routes.json`. The `remote` shims serialize SDK types whose
// shape is the contract; their variants are documented by the types they
// mirror.
#![allow(missing_docs)]

use brain_db_sdk::wire::types::{
    AnchorRelation, AssertionTimeAnchor, AssertionTimeAxis, AssertionTimeBound, CitedAssertionTime,
    CivilDateTime, ProjectedAssertionTime, Span, TimePoint, TimePrecision,
};
use serde::{Deserialize, Deserializer, Serialize, Serializer, de};

use super::receipt::AssertionIdDto;

#[derive(Debug, Serialize, Deserialize)]
#[serde(remote = "TimePoint", rename_all = "snake_case")]
pub enum TimePointDto {
    Instant(
        #[serde(
            serialize_with = "serialize_nanos",
            deserialize_with = "deserialize_nanos"
        )]
        i128,
    ),
    Civil(#[serde(deserialize_with = "deserialize_civil")] CivilDateTime),
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(remote = "TimePrecision", rename_all = "snake_case")]
pub enum TimePrecisionDto {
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

#[derive(Debug, Serialize, Deserialize)]
#[serde(remote = "CivilDateTime", deny_unknown_fields)]
pub struct CivilDateTimeDto {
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

/// The time one supporting assertion states, and where its memory cites it.
#[derive(Debug, Serialize)]
pub struct CitedAssertionTimeDto {
    pub assertion_id: AssertionIdDto,
    /// The half-open byte range of the assertion in its memory's text.
    pub citation: Span,
    pub time: ProjectedAssertionTimeDto,
    /// When Brain recorded the assertion, in Unix nanoseconds.
    pub recorded_at_unix_nanos: u64,
}

impl From<CitedAssertionTime> for CitedAssertionTimeDto {
    fn from(time: CitedAssertionTime) -> Self {
        Self {
            assertion_id: time.assertion_id.into(),
            citation: time.citation,
            time: time.time.into(),
            recorded_at_unix_nanos: time.recorded_at_unix_nanos,
        }
    }
}

/// An assertion's time on one clock, by `state`: `unknown` when the
/// assertion states none on that clock, or `stated` with the interval
/// `[start, end)`, its precision, whether it is approximate, and what
/// positions it.
#[derive(Debug, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum ProjectedAssertionTimeDto {
    Unknown {
        #[serde(with = "AssertionTimeAxisDto")]
        axis: AssertionTimeAxis,
    },
    Stated {
        #[serde(with = "AssertionTimeAxisDto")]
        axis: AssertionTimeAxis,
        #[serde(with = "AssertionTimeBoundDto")]
        start: AssertionTimeBound,
        #[serde(with = "AssertionTimeBoundDto")]
        end: AssertionTimeBound,
        #[serde(with = "TimePrecisionDto")]
        precision: TimePrecision,
        approximate: bool,
        anchor: ProjectedAssertionTimeAnchorDto,
    },
}

impl From<ProjectedAssertionTime> for ProjectedAssertionTimeDto {
    fn from(time: ProjectedAssertionTime) -> Self {
        match time {
            ProjectedAssertionTime::Unknown { axis } => Self::Unknown { axis },
            ProjectedAssertionTime::Stated {
                axis,
                bounds,
                precision,
                approximate,
                anchor,
            } => Self::Stated {
                axis,
                start: bounds.start,
                end: bounds.end,
                precision,
                approximate,
                anchor: anchor.into(),
            },
        }
    }
}

/// The clock a projected interval applies to: when the event occurred, when
/// the stated fact holds, or when it was recorded.
#[derive(Debug, Serialize)]
#[serde(remote = "AssertionTimeAxis", rename_all = "snake_case")]
pub enum AssertionTimeAxisDto {
    Occurred,
    Valid,
    Recorded,
}

/// What positions a projected interval, by `type`: an `absolute` statement;
/// the source's creation or recording time (`at`, `null` when the source
/// gives none); or another assertion of the same derivation, by `ordinal`,
/// in the stated `relation`.
#[derive(Debug, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ProjectedAssertionTimeAnchorDto {
    Absolute,
    SourceCreated {
        at: Option<AnchorTimePointDto>,
    },
    SourceRecorded {
        at: Option<AnchorTimePointDto>,
    },
    Assertion {
        ordinal: u32,
        relation: AnchorRelation,
    },
}

impl From<AssertionTimeAnchor> for ProjectedAssertionTimeAnchorDto {
    fn from(anchor: AssertionTimeAnchor) -> Self {
        match anchor {
            AssertionTimeAnchor::Absolute => Self::Absolute,
            AssertionTimeAnchor::SourceCreated(at) => Self::SourceCreated {
                at: at.map(Into::into),
            },
            AssertionTimeAnchor::SourceRecorded(at) => Self::SourceRecorded {
                at: at.map(Into::into),
            },
            AssertionTimeAnchor::Assertion { ordinal, relation } => {
                Self::Assertion { ordinal, relation }
            }
        }
    }
}

/// A point in time: an `instant` in signed decimal Unix nanoseconds, or a
/// `civil` date-time with no zone.
#[derive(Debug, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AnchorTimePointDto {
    Instant(#[serde(serialize_with = "serialize_nanos")] i128),
    Civil(#[serde(with = "CivilDateTimeDto")] CivilDateTime),
}

impl From<TimePoint> for AnchorTimePointDto {
    fn from(point: TimePoint) -> Self {
        match point {
            TimePoint::Instant(nanos) => Self::Instant(nanos),
            TimePoint::Civil(civil) => Self::Civil(civil),
        }
    }
}

#[derive(Debug, Serialize)]
#[serde(remote = "AssertionTimeBound", rename_all = "snake_case")]
pub enum AssertionTimeBoundDto {
    Known(#[serde(with = "TimePointDto")] TimePoint),
    Uncertain(#[serde(with = "TimePointDto")] TimePoint),
    Open,
    Unknown,
    Unresolved,
}

#[cfg(test)]
mod tests {
    use super::*;
    use brain_db_sdk::wire::types::AssertionTimeBounds;
    use serde_json::json;

    fn stated(anchor: AssertionTimeAnchor) -> ProjectedAssertionTime {
        ProjectedAssertionTime::Stated {
            axis: AssertionTimeAxis::Valid,
            bounds: AssertionTimeBounds {
                start: AssertionTimeBound::Known(TimePoint::Instant(1_700_000_000_000_000_000)),
                end: AssertionTimeBound::Open,
            },
            precision: TimePrecision::Day,
            approximate: true,
            anchor,
        }
    }

    /// Every anchor and the unknown time reach the response under their own
    /// names, a civil point with its fields and an absent point as null.
    #[test]
    fn every_projected_time_and_anchor_has_its_own_shape() {
        let civil = CivilDateTime {
            year: 2024,
            month: 2,
            day: 29,
            hour: 9,
            minute: 30,
            second: 0,
            nanosecond: 0,
        };
        for (anchor, expected) in [
            (AssertionTimeAnchor::Absolute, json!({"type": "absolute"})),
            (
                AssertionTimeAnchor::SourceCreated(None),
                json!({"type": "source_created", "at": null}),
            ),
            (
                AssertionTimeAnchor::SourceRecorded(Some(TimePoint::Civil(civil))),
                json!({"type": "source_recorded", "at": {"civil": {
                    "year": 2024, "month": 2, "day": 29, "hour": 9,
                    "minute": 30, "second": 0, "nanosecond": 0
                }}}),
            ),
            (
                AssertionTimeAnchor::Assertion {
                    ordinal: 3,
                    relation: AnchorRelation::Until,
                },
                json!({"type": "assertion", "ordinal": 3, "relation": "until"}),
            ),
        ] {
            let json =
                serde_json::to_value(ProjectedAssertionTimeDto::from(stated(anchor))).unwrap();
            assert_eq!(json["anchor"], expected);
        }
        for (axis, name) in [
            (AssertionTimeAxis::Occurred, "occurred"),
            (AssertionTimeAxis::Valid, "valid"),
            (AssertionTimeAxis::Recorded, "recorded"),
        ] {
            assert_eq!(
                serde_json::to_value(ProjectedAssertionTimeDto::from(
                    ProjectedAssertionTime::Unknown { axis }
                ))
                .unwrap(),
                json!({"state": "unknown", "axis": name})
            );
        }
    }
}
