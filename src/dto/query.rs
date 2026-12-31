//! Query-plan introspection — the public JSON contract for
//! `POST /v1/query/explain` (`QUERY_EXPLAIN`, `0x0161`) and
//! `POST /v1/query/trace` (`QUERY_TRACE`, `0x0162`).
//!
//! Both take the same query shape and differ in what they do with it: explain
//! returns the plan Brain WOULD run and its estimated cost without running it;
//! trace runs it and returns what actually happened, with the real latency.
//! So explain is free and trace is not, which is the whole reason they are two
//! verbs rather than one with a flag.
//!
//! There is no `POST /v1/query` that executes this shape and returns rows —
//! Brain has no such opcode, only these two. Retrieval is `/v1/recall`, whose
//! request is a different and much smaller thing. These exist to answer "why
//! was that slow" and "which retrievers would this hit", not to fetch
//! memories.

// Field names are the API; see `dto/space.rs` for the manifest note.
#![allow(missing_docs)]

use crate::dto::DecimalU64;
use brain_db_sdk::wire::types::{
    FusionConfigWire, QueryExplainRequest, QueryExplainResponse, QueryRequest, QueryTraceRequest,
    QueryTraceResponse, RetrieverSelectionWire, RetrieverWire, StatementKindWire, TimeRangeWire,
};
use serde::{Deserialize, Serialize};

use super::bounds::SessionFilter;
use crate::wire_text::UuidText;

/// Default row budget when the caller does not say.
const DEFAULT_LIMIT: u32 = 50;

/// Per-query fusion weights.
#[derive(Debug, Deserialize, Serialize)]
pub struct FusionConfigDto {
    /// Reciprocal-rank-fusion constant.
    pub k: u32,
    pub semantic_weight: f32,
    pub lexical_weight: f32,
    pub graph_weight: f32,
}

impl From<FusionConfigDto> for FusionConfigWire {
    fn from(f: FusionConfigDto) -> Self {
        Self {
            k: f.k,
            semantic_weight: f.semantic_weight,
            lexical_weight: f.lexical_weight,
            graph_weight: f.graph_weight,
        }
    }
}

/// A bi-temporal window. Milliseconds, matching the wire — the one place in
/// this contract that is not nanos, and changing it here would hide that.
#[derive(Debug, Default, Deserialize, Serialize)]
pub struct TimeRangeDto {
    #[serde(default)]
    pub from_unix_ms: Option<u64>,
    #[serde(default)]
    pub to_unix_ms: Option<u64>,
}

/// `POST /v1/query/{explain,trace}` body.
#[derive(Debug, Default, Deserialize)]
pub struct QueryBody {
    /// The query text.
    pub text: String,
    /// Anchor the query on one entity (UUID).
    #[serde(default)]
    pub entity_anchor: Option<String>,
    /// Only these statement kinds (`fact`, `preference`, …).
    #[serde(default)]
    pub kinds: Vec<String>,
    /// Only these predicates.
    #[serde(default)]
    pub predicates: Vec<String>,
    /// Session IDs as canonical decimal strings. `"0"` = the default session.
    /// At most `SessionFilter::MAX_SESSIONS` (1024) of them —
    /// Brain refuses a longer list, so a caller that wants a wider read drops
    /// the filter rather than enumerating every session.
    #[serde(default)]
    pub sessions: Vec<DecimalU64>,
    /// Restrict to a time window.
    #[serde(default)]
    pub time_range: Option<TimeRangeDto>,
    /// Read the graph as it was known at this record time (unix nanos) —
    /// the "what did we believe then" axis, distinct from `time_range`,
    /// which is about when the content was true.
    #[serde(default)]
    pub as_of_record_time_unix_nanos: Option<u64>,
    /// Drop anything below this confidence.
    #[serde(default)]
    pub confidence_min: Option<f32>,
    /// Include tombstoned rows.
    #[serde(default)]
    pub include_tombstoned: bool,
    /// Include superseded versions rather than only chain heads.
    #[serde(default)]
    pub include_superseded: bool,
    /// Row budget.
    #[serde(default)]
    pub limit: Option<u32>,
    /// Which retrievers to use: omitted or `["auto"]` lets Brain route, and a
    /// list of `semantic` / `lexical` / `graph` pins it. Pinning is what makes
    /// an explain answer "what would THIS plan cost" rather than "what would
    /// the router pick today".
    #[serde(default)]
    pub retrievers: Vec<String>,
    /// Per-query fusion override.
    #[serde(default)]
    pub fusion: Option<FusionConfigDto>,
}

/// The storage byte for a statement kind name. `QueryRequest.kind_filter` is
/// a list of plain storage bytes (`fact` = 0), and an empty list is no filter.
fn kind_byte(raw: &str) -> Result<u8, String> {
    let kind = match raw {
        "fact" => StatementKindWire::Fact,
        "preference" => StatementKindWire::Preference,
        "event" => StatementKindWire::Event,
        "attribute" => StatementKindWire::Attribute,
        "relation" => StatementKindWire::Relation,
        "directive" => StatementKindWire::Directive,
        other => return Err(format!("`{other}` is not a statement kind")),
    };
    Ok(kind.to_storage_byte())
}

fn retriever(raw: &str) -> Result<RetrieverWire, String> {
    Ok(match raw {
        "semantic" => RetrieverWire::Semantic,
        "lexical" => RetrieverWire::Lexical,
        "graph" => RetrieverWire::Graph,
        other => return Err(format!("`{other}` is not a retriever")),
    })
}

impl QueryBody {
    /// Build the wire query.
    ///
    /// # Errors
    /// An anchor that is not a UUID, an unknown kind or retriever, or a session list past
    /// `SessionFilter::MAX_SESSIONS`.
    pub fn to_request(self) -> Result<QueryRequest, String> {
        // Empty or an explicit "auto" both mean let Brain route; anything else
        // pins the list.
        let retrievers =
            if self.retrievers.is_empty() || self.retrievers.iter().any(|r| r == "auto") {
                RetrieverSelectionWire::Auto
            } else {
                RetrieverSelectionWire::Explicit(
                    self.retrievers
                        .iter()
                        .map(|r| retriever(r))
                        .collect::<Result<Vec<_>, _>>()?,
                )
            };

        Ok(QueryRequest {
            text: self.text,
            entity_anchor: self
                .entity_anchor
                .as_deref()
                .map(|text| UuidText::parse(text).map(UuidText::bytes))
                .transpose()?,
            kind_filter: self
                .kinds
                .iter()
                .map(|k| kind_byte(k))
                .collect::<Result<Vec<_>, _>>()?,
            predicate_filter: self.predicates,
            session_filter: SessionFilter::new(
                self.sessions.into_iter().map(DecimalU64::get).collect(),
            )?
            .into_wire(),
            time_filter: self.time_range.map(|t| TimeRangeWire {
                from_unix_ms: t.from_unix_ms,
                to_unix_ms: t.to_unix_ms,
            }),
            as_of_record_time_unix_nanos: self.as_of_record_time_unix_nanos,
            confidence_min: self.confidence_min,
            include_tombstoned: self.include_tombstoned,
            include_superseded: self.include_superseded,
            limit: self.limit.unwrap_or(DEFAULT_LIMIT),
            retrievers,
            fusion_config: self.fusion.map(Into::into),
        })
    }

    /// Wrap the query as an EXPLAIN.
    ///
    /// # Errors
    /// As [`Self::to_request`].
    pub fn to_explain(self) -> Result<QueryExplainRequest, String> {
        Ok(QueryExplainRequest {
            query: self.to_request()?,
            act_as: None,
        })
    }

    /// Wrap the query as a TRACE.
    ///
    /// # Errors
    /// As [`Self::to_request`].
    pub fn to_trace(self) -> Result<QueryTraceRequest, String> {
        Ok(QueryTraceRequest {
            query: self.to_request()?,
            act_as: None,
        })
    }
}

/// `POST /v1/query/explain` response.
#[derive(Debug, Serialize)]
pub struct QueryExplainResponseDto {
    /// The plan, as Brain renders it.
    pub plan_text: String,
    /// What Brain expects it to cost. An estimate, not a measurement — for
    /// the real figure, trace it.
    pub estimated_cost_ms: f32,
}

impl From<QueryExplainResponse> for QueryExplainResponseDto {
    fn from(r: QueryExplainResponse) -> Self {
        Self {
            plan_text: r.plan_text,
            estimated_cost_ms: r.estimated_cost_ms,
        }
    }
}

/// `POST /v1/query/trace` response.
#[derive(Debug, Serialize)]
pub struct QueryTraceResponseDto {
    /// What actually happened, stage by stage.
    pub trace_text: String,
    /// The measured latency. The query RAN to produce this.
    pub total_latency_ms: f64,
}

impl From<QueryTraceResponse> for QueryTraceResponseDto {
    fn from(r: QueryTraceResponse) -> Self {
        Self {
            trace_text: r.trace_text,
            total_latency_ms: r.total_latency_ms,
        }
    }
}

#[cfg(test)]
mod query_tests {
    use super::*;

    fn body(text: &str) -> QueryBody {
        QueryBody {
            text: text.into(),
            ..QueryBody::default()
        }
    }

    #[test]
    fn query_maps_decimal_session_ids() {
        let body: QueryBody = serde_json::from_str(r#"{"text":"query","sessions":["8"]}"#).unwrap();
        assert_eq!(body.to_request().unwrap().session_filter, Some(vec![8]));
    }

    #[test]
    fn query_refuses_invalid_session_ids() {
        for sessions in ["[8]", r#"["08"]"#] {
            let json = format!(r#"{{"text":"query","sessions":{sessions}}}"#);
            assert!(serde_json::from_str::<QueryBody>(&json).is_err(), "{json}");
        }
    }

    #[test]
    fn a_session_filter_past_the_cap_is_refused_before_the_round_trip() {
        let req = QueryBody {
            sessions: vec![DecimalU64::from(1); SessionFilter::MAX_SESSIONS],
            ..body("who works at Arc")
        }
        .to_request()
        .expect("a list at the cap is accepted");
        assert_eq!(
            req.session_filter.unwrap().len(),
            SessionFilter::MAX_SESSIONS
        );

        let err = QueryBody {
            sessions: vec![DecimalU64::from(1); SessionFilter::MAX_SESSIONS + 1],
            ..body("who works at Arc")
        }
        .to_request()
        .expect_err("a list past the cap is Brain's InvalidArgument; say so here");
        assert!(err.contains("1024"), "names the cap: {err}");
    }

    #[test]
    fn an_omitted_retriever_list_lets_brain_route() {
        let req = body("who works at Arc").to_request().unwrap();
        assert_eq!(req.retrievers, RetrieverSelectionWire::Auto);
        assert_eq!(req.limit, DEFAULT_LIMIT);
    }

    #[test]
    fn auto_is_accepted_as_a_word_among_the_list() {
        let req = QueryBody {
            retrievers: vec!["semantic".into(), "auto".into()],
            ..body("x")
        }
        .to_request()
        .unwrap();
        assert_eq!(
            req.retrievers,
            RetrieverSelectionWire::Auto,
            "asking for auto alongside a pin means auto; the alternative is \
             silently ignoring one of the two"
        );
    }

    #[test]
    fn pinning_retrievers_is_what_makes_an_explain_answerable() {
        let req = QueryBody {
            retrievers: vec!["graph".into(), "lexical".into()],
            ..body("x")
        }
        .to_request()
        .unwrap();
        // Without a pin an explain answers "what would the router pick
        // today", not "what would this plan cost".
        assert_eq!(
            req.retrievers,
            RetrieverSelectionWire::Explicit(vec![RetrieverWire::Graph, RetrieverWire::Lexical])
        );
    }

    #[test]
    fn both_temporal_axes_survive_the_mapping() {
        let req = QueryBody {
            time_range: Some(TimeRangeDto {
                from_unix_ms: Some(1),
                to_unix_ms: Some(2),
            }),
            as_of_record_time_unix_nanos: Some(3),
            ..body("x")
        }
        .to_request()
        .unwrap();
        // `time_filter` is when the content was true; `as_of_record_time` is
        // what was BELIEVED then. Collapsing them is how bi-temporal data
        // stops being bi-temporal.
        let t = req.time_filter.unwrap();
        assert_eq!((t.from_unix_ms, t.to_unix_ms), (Some(1), Some(2)));
        assert_eq!(req.as_of_record_time_unix_nanos, Some(3));
    }

    /// The storage byte, not the LIST route's filter byte.
    ///
    /// This test asserted `vec![1, 6]` and so enshrined an off-by-one: those
    /// are the filter bytes for a route where `0` means "no filter", and
    /// `kind_filter` is a list where an empty vec already means that. Every
    /// kind was shifted up one, so a query for facts filtered preferences and
    /// a query for directives sent a byte that is no kind at all.
    #[test]
    fn kinds_map_to_the_storage_byte_the_sdk_defines() {
        let req = QueryBody {
            kinds: vec!["fact".into(), "directive".into()],
            ..body("x")
        }
        .to_request()
        .unwrap();
        assert_eq!(req.kind_filter, vec![0, 5]);
    }

    /// Every name round-trips to the byte its own `StatementKindWire` reports,
    /// so the table above cannot drift from the SDK again.
    #[test]
    fn every_kind_name_matches_its_wire_kind() {
        for (name, kind) in [
            ("fact", StatementKindWire::Fact),
            ("preference", StatementKindWire::Preference),
            ("event", StatementKindWire::Event),
            ("attribute", StatementKindWire::Attribute),
            ("relation", StatementKindWire::Relation),
            ("directive", StatementKindWire::Directive),
        ] {
            let req = QueryBody {
                kinds: vec![name.into()],
                ..body("x")
            }
            .to_request()
            .unwrap();
            assert_eq!(
                req.kind_filter,
                vec![kind.to_storage_byte()],
                "`{name}` must send the byte the SDK calls {kind:?}"
            );
        }
    }

    #[test]
    fn native_values_are_forwarded_and_malformed_names_and_anchors_refused() {
        assert_eq!(body("   ").to_request().unwrap().text, "   ");
        assert!(
            QueryBody {
                kinds: vec!["nonsense".into()],
                ..body("x")
            }
            .to_request()
            .is_err(),
            "unknown kind"
        );
        assert!(
            QueryBody {
                retrievers: vec!["telepathy".into()],
                ..body("x")
            }
            .to_request()
            .is_err(),
            "unknown retriever"
        );
        assert_eq!(
            QueryBody {
                confidence_min: Some(1.5),
                ..body("x")
            }
            .to_request()
            .unwrap()
            .confidence_min,
            Some(1.5)
        );
        assert!(
            QueryBody {
                entity_anchor: Some("not-a-uuid".into()),
                ..body("x")
            }
            .to_request()
            .is_err(),
            "anchor that is not a uuid"
        );
    }

    #[test]
    fn limit_defaults_and_is_forwarded() {
        assert_eq!(body("x").to_request().unwrap().limit, DEFAULT_LIMIT);
        assert_eq!(
            QueryBody {
                limit: Some(0),
                ..body("x")
            }
            .to_request()
            .unwrap()
            .limit,
            0
        );
        assert_eq!(
            QueryBody {
                limit: Some(99_999),
                ..body("x")
            }
            .to_request()
            .unwrap()
            .limit,
            99_999
        );
    }

    #[test]
    fn explain_and_trace_wrap_the_same_query() {
        let a = body("x").to_explain().unwrap();
        let b = body("x").to_trace().unwrap();
        assert_eq!(a.query.text, b.query.text);
        assert_eq!(a.query.limit, b.query.limit);
    }

    #[test]
    fn the_two_responses_say_estimate_versus_measurement() {
        let e = QueryExplainResponseDto::from(QueryExplainResponse {
            plan_text: "scan".into(),
            estimated_cost_ms: 1.5,
        });
        let t = QueryTraceResponseDto::from(QueryTraceResponse {
            trace_text: "ran".into(),
            total_latency_ms: 2.5,
        });
        // Distinct field names on purpose: one is a guess that cost nothing,
        // the other a measurement that ran the query.
        let je = serde_json::to_value(e).unwrap();
        let jt = serde_json::to_value(t).unwrap();
        assert!(je.get("estimated_cost_ms").is_some());
        assert!(je.get("total_latency_ms").is_none());
        assert!(jt.get("total_latency_ms").is_some());
    }
}
