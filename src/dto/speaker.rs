//! `GET /v1/memories/speakers` — the speaker names the caller's space's live
//! memories carry, one cursor page at a time.
//!
//! Each name is exactly what `GET /v1/memories?speaker=` accepts. The order is
//! stable and carries no meaning; counts are not part of this read.

// Field names are the API; see `dto/space.rs` for the manifest note.
#![allow(missing_docs)]

use brain_db_sdk::wire::types::{
    MEMORY_SPEAKERS_MAX_LIMIT, MemorySpeakersRequest, MemorySpeakersResponse,
};
use serde::{Deserialize, Serialize};

use crate::error::ApiError;

/// Page size when the caller names none.
const DEFAULT_LIMIT: u32 = 50;

/// `GET /v1/memories/speakers` query parameters.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MemorySpeakersQuery {
    limit: Option<String>,
    cursor: Option<String>,
}

impl MemorySpeakersQuery {
    /// The native request, unscoped.
    ///
    /// # Errors
    /// `400 request.invalid` naming `limit` outside `1..=100` or not an
    /// unsigned integer, and naming `cursor` when it is not the hex token a
    /// previous page returned.
    pub fn into_request(self) -> Result<MemorySpeakersRequest, ApiError> {
        let (limit, cursor) = super::page_query(
            self.limit.as_deref(),
            self.cursor.as_deref(),
            DEFAULT_LIMIT,
            MEMORY_SPEAKERS_MAX_LIMIT,
        )?;
        Ok(MemorySpeakersRequest {
            limit,
            cursor,
            act_as: None,
        })
    }
}

/// One speaker named by at least one live memory.
#[derive(Debug, Serialize)]
pub struct MemorySpeakerDto {
    /// The name the memory list's `speaker` filter accepts.
    pub name: String,
}

#[derive(Debug, Serialize)]
pub struct MemorySpeakersMetaDto {
    /// Hex continuation token; absent on the last page.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
}

/// One cursor page of speakers.
#[derive(Debug, Serialize)]
pub struct MemorySpeakersPageDto {
    pub data: Vec<MemorySpeakerDto>,
    pub meta: MemorySpeakersMetaDto,
}

impl From<MemorySpeakersResponse> for MemorySpeakersPageDto {
    fn from(page: MemorySpeakersResponse) -> Self {
        Self {
            data: page
                .speakers
                .into_iter()
                .map(|name| MemorySpeakerDto { name })
                .collect(),
            meta: MemorySpeakersMetaDto {
                next_cursor: super::next_cursor(&page.next_cursor),
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn query(raw: &str) -> Result<MemorySpeakersRequest, String> {
        let pairs: serde_json::Map<String, serde_json::Value> = raw
            .split('&')
            .filter(|pair| !pair.is_empty())
            .map(|pair| {
                let (name, value) = pair.split_once('=').unwrap_or((pair, ""));
                (name.to_owned(), serde_json::Value::from(value))
            })
            .collect();
        let query: MemorySpeakersQuery =
            serde_json::from_value(pairs.into()).map_err(|error| error.to_string())?;
        query
            .into_request()
            .map_err(|error| error.message().to_owned())
    }

    #[test]
    fn speakers_default_to_fifty_from_the_first_page() {
        let request = query("").expect("defaults");
        assert_eq!(request.limit, 50);
        assert_eq!(request.cursor, Vec::<u8>::new());
        assert_eq!(request.act_as, None);
    }

    #[test]
    fn speakers_honour_limit_bounds() {
        assert_eq!(query("limit=1").expect("lower bound").limit, 1);
        assert_eq!(query("limit=100").expect("upper bound").limit, 100);
        for raw in ["limit=0", "limit=101"] {
            assert_eq!(query(raw).expect_err(raw), "limit: must be in 1..=100");
        }
        for raw in ["limit=-1", "limit=ten", "limit=", "limit=4294967296"] {
            assert_eq!(
                query(raw).expect_err(raw),
                "limit: must be an unsigned integer"
            );
        }
    }

    #[test]
    fn speakers_cursor_is_hex_and_round_trips() {
        assert_eq!(
            query("cursor=0aFF").expect("hex cursor").cursor,
            vec![0x0a, 0xff]
        );
        for raw in ["cursor=", "cursor=abc", "cursor=zz", "cursor=0x10"] {
            assert_eq!(
                query(raw).expect_err(raw),
                "cursor: must be a hex continuation token"
            );
        }
    }

    #[test]
    fn speakers_query_refuses_unknown_parameters() {
        let error = query("limit=5&speaker=Ada").expect_err("unknown parameter");
        assert!(error.contains("unknown field"), "{error}");
    }

    #[test]
    fn speakers_page_omits_the_cursor_on_the_last_page() {
        let last = MemorySpeakersPageDto::from(MemorySpeakersResponse {
            speakers: vec!["Ada".into(), "Grace".into()],
            next_cursor: Vec::new(),
        });
        assert_eq!(
            serde_json::to_value(last).unwrap(),
            serde_json::json!({"data": [{"name": "Ada"}, {"name": "Grace"}], "meta": {}})
        );
        let more = MemorySpeakersPageDto::from(MemorySpeakersResponse {
            speakers: vec!["Ada".into()],
            next_cursor: vec![0xab, 0x01],
        });
        assert_eq!(
            serde_json::to_value(more).unwrap(),
            serde_json::json!({"data": [{"name": "Ada"}], "meta": {"next_cursor": "ab01"}})
        );
    }
}
