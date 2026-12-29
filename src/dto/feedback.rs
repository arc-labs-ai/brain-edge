//! `POST /v1/memories/feedback` — the caller's verdicts on memories a recall
//! returned.
//!
//! A verdict is a ranking signal for Brain, not a correction: `wrong` names
//! the claims the memory evidences in the reply, and a claim changes only by
//! an explicit supersede or retract.

// Field names are the API; see `dto/space.rs` for the manifest note.
#![allow(missing_docs)]

use brain_db_sdk::wire::types::{
    FeedbackVerdictWire, MEMORY_FEEDBACK_MAX_ITEMS, MemoryFeedbackBoundError, MemoryFeedbackItem,
    MemoryFeedbackRequest, MemoryFeedbackResponse,
};
use serde::{Deserialize, Serialize};

use crate::error::ApiError;
use crate::wire_text::{MemoryIdText, UuidText};

/// `POST /v1/memories/feedback` body: 1 to 64 verdicts, each on a distinct
/// memory.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MemoryFeedbackBody {
    items: Vec<MemoryFeedbackItemDto>,
}

/// One memory's verdict.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MemoryFeedbackItemDto {
    /// Decimal memory id.
    memory_id: String,
    verdict: MemoryFeedbackVerdictDto,
    /// The claim (statement UUID) the verdict is about, when the caller can
    /// name one.
    #[serde(default)]
    statement_id: Option<String>,
}

/// What the caller did with one recalled memory.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MemoryFeedbackVerdictDto {
    /// The memory contributed to the caller's answer.
    Used,
    /// The memory was recalled and not used.
    NotUsed,
    /// The memory states something the caller found to be false.
    Wrong,
}

impl From<MemoryFeedbackVerdictDto> for FeedbackVerdictWire {
    fn from(verdict: MemoryFeedbackVerdictDto) -> Self {
        match verdict {
            MemoryFeedbackVerdictDto::Used => Self::Used,
            MemoryFeedbackVerdictDto::NotUsed => Self::NotUsed,
            MemoryFeedbackVerdictDto::Wrong => Self::Wrong,
        }
    }
}

impl MemoryFeedbackBody {
    /// The native request, unscoped.
    ///
    /// # Errors
    /// `400 request.invalid` naming `items` for an empty list, more than 64
    /// verdicts or a memory named twice, and naming `items[i].memory_id` or
    /// `items[i].statement_id` for an id that does not parse.
    pub fn into_request(self) -> Result<MemoryFeedbackRequest, ApiError> {
        if self.items.is_empty() || self.items.len() > MEMORY_FEEDBACK_MAX_ITEMS {
            return Err(items_out_of_bounds());
        }
        let items = self
            .items
            .into_iter()
            .enumerate()
            .map(|(index, item)| item.into_wire(index))
            .collect::<Result<Vec<_>, _>>()?;
        MemoryFeedbackRequest::new(None, items, None).map_err(|error| match error {
            MemoryFeedbackBoundError::DuplicateMemory { memory_id } => ApiError::invalid_field(
                "items",
                &format!("names memory {memory_id} more than once"),
            ),
            _ => items_out_of_bounds(),
        })
    }
}

fn items_out_of_bounds() -> ApiError {
    ApiError::invalid_field(
        "items",
        &format!("must hold 1..={MEMORY_FEEDBACK_MAX_ITEMS} verdicts"),
    )
}

impl MemoryFeedbackItemDto {
    fn into_wire(self, index: usize) -> Result<MemoryFeedbackItem, ApiError> {
        let memory_id = (!self.memory_id.is_empty()
            && self.memory_id.bytes().all(|byte| byte.is_ascii_digit()))
        .then(|| {
            MemoryIdText::parse(&self.memory_id)
                .ok()
                .map(MemoryIdText::wire)
        })
        .flatten()
        .ok_or_else(|| {
            ApiError::invalid_field(
                &format!("items[{index}].memory_id"),
                "must be a decimal memory id",
            )
        })?;
        let statement_id = self
            .statement_id
            .as_deref()
            .map(|text| UuidText::parse(text).map(UuidText::bytes))
            .transpose()
            .map_err(|_| {
                ApiError::invalid_field(&format!("items[{index}].statement_id"), "must be a UUID")
            })?;
        Ok(MemoryFeedbackItem {
            memory_id,
            verdict: self.verdict.into(),
            statement_id,
        })
    }
}

/// `POST /v1/memories/feedback` response.
#[derive(Debug, Serialize)]
pub struct MemoryFeedbackResponseDto {
    /// Verdicts applied to memories the space holds.
    pub recorded: u32,
    /// Memories the space does not hold, as decimal ids; their verdicts were
    /// not recorded.
    pub unknown: Vec<String>,
    /// Current claims (statement UUIDs) the `wrong` memories evidence.
    pub wrong_claims: Vec<String>,
    /// When the feedback was first applied; a replay answers the same time.
    pub recorded_at_unix_nanos: u64,
}

impl From<MemoryFeedbackResponse> for MemoryFeedbackResponseDto {
    fn from(response: MemoryFeedbackResponse) -> Self {
        Self {
            recorded: response.recorded(),
            unknown: response.unknown().iter().map(ToString::to_string).collect(),
            wrong_claims: response
                .wrong_claims()
                .iter()
                .map(UuidText::render)
                .collect(),
            recorded_at_unix_nanos: response.recorded_at_unix_nanos(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn body(items: serde_json::Value) -> Result<MemoryFeedbackBody, serde_json::Error> {
        serde_json::from_value(serde_json::json!({ "items": items }))
    }

    fn refusal(items: serde_json::Value) -> String {
        let error = body(items)
            .expect("body parses")
            .into_request()
            .expect_err("refused");
        error.message().to_owned()
    }

    #[test]
    fn feedback_maps_every_verdict_and_the_optional_claim() {
        let request = body(serde_json::json!([
            {"memory_id": "65536", "verdict": "used"},
            {"memory_id": "131072", "verdict": "not_used"},
            {
                "memory_id": "340282366920938463463374607431768211455",
                "verdict": "wrong",
                "statement_id": "019faf38-50f1-7202-a06f-fc1813453d61"
            },
        ]))
        .expect("body parses")
        .into_request()
        .expect("valid feedback");
        let items = request.items();
        assert_eq!(request.recall_request_id(), None);
        assert_eq!(request.act_as(), None);
        assert_eq!(items[0].memory_id, 65_536);
        assert_eq!(items[0].verdict, FeedbackVerdictWire::Used);
        assert_eq!(items[0].statement_id, None);
        assert_eq!(items[1].verdict, FeedbackVerdictWire::NotUsed);
        assert_eq!(items[2].memory_id, u128::MAX);
        assert_eq!(items[2].verdict, FeedbackVerdictWire::Wrong);
        assert_eq!(
            items[2].statement_id.map(|id| UuidText::render(&id)),
            Some("019faf38-50f1-7202-a06f-fc1813453d61".to_owned())
        );
    }

    #[test]
    fn feedback_refuses_empty_and_oversized_item_lists_naming_items() {
        assert!(refusal(serde_json::json!([])).contains("items: must hold 1..=64"));
        let item = |id: usize| serde_json::json!({"memory_id": id.to_string(), "verdict": "used"});
        let full: Vec<_> = (1..=64).map(item).collect();
        assert!(
            body(serde_json::json!(full))
                .expect("body parses")
                .into_request()
                .is_ok()
        );
        let over: Vec<_> = (1..=65).map(item).collect();
        assert!(refusal(serde_json::json!(over)).contains("items: must hold 1..=64"));
    }

    #[test]
    fn feedback_refuses_a_memory_named_twice() {
        let message = refusal(serde_json::json!([
            {"memory_id": "7", "verdict": "used"},
            {"memory_id": "9", "verdict": "used"},
            {"memory_id": "7", "verdict": "wrong"},
        ]));
        assert!(
            message.contains("items: names memory 7 more than once"),
            "{message}"
        );
    }

    #[test]
    fn feedback_refuses_a_malformed_id_naming_its_item() {
        for raw in [
            "",
            "abc",
            "+7",
            "-1",
            " 7",
            "340282366920938463463374607431768211456",
        ] {
            let message = refusal(serde_json::json!([
                {"memory_id": "1", "verdict": "used"},
                {"memory_id": raw, "verdict": "used"},
            ]));
            assert!(
                message.contains("items[1].memory_id: must be a decimal memory id"),
                "{raw}: {message}"
            );
        }
        let message = refusal(serde_json::json!([
            {"memory_id": "1", "verdict": "wrong", "statement_id": "not-a-uuid"},
        ]));
        assert!(
            message.contains("items[0].statement_id: must be a UUID"),
            "{message}"
        );
    }

    #[test]
    fn feedback_body_refuses_unknown_verdicts_and_fields() {
        for verdict in ["Used", "maybe", "0"] {
            let error = body(serde_json::json!([{"memory_id": "1", "verdict": verdict}]))
                .expect_err("unknown verdict");
            assert!(error.to_string().contains("unknown variant"), "{error}");
        }
        let error = body(serde_json::json!([{"memory_id": "1", "verdict": 0}]))
            .expect_err("numeric verdict");
        assert!(error.to_string().contains("invalid type"), "{error}");
        let error = serde_json::from_value::<MemoryFeedbackBody>(serde_json::json!({
            "items": [{"memory_id": "1", "verdict": "used"}],
            "recall_request_id": "019faf38-50f1-7202-a06f-fc1813453d61",
        }))
        .expect_err("recall_request_id is not a field");
        assert!(error.to_string().contains("unknown field"), "{error}");
        let error = body(serde_json::json!([{"memory_id": "1", "verdict": "used", "weight": 1}]))
            .expect_err("unknown item field");
        assert!(error.to_string().contains("unknown field"), "{error}");
    }

    #[test]
    fn feedback_response_renders_decimal_ids_and_uuid_claims() {
        let claim = [0x5e; 16];
        let response = MemoryFeedbackResponse::new(2, vec![u128::MAX], vec![claim], 1_700)
            .expect("bounded response");
        let json = serde_json::to_value(MemoryFeedbackResponseDto::from(response)).unwrap();
        assert_eq!(
            json,
            serde_json::json!({
                "recorded": 2,
                "unknown": ["340282366920938463463374607431768211455"],
                "wrong_claims": ["5e5e5e5e-5e5e-5e5e-5e5e-5e5e5e5e5e5e"],
                "recorded_at_unix_nanos": 1_700,
            })
        );
    }
}
