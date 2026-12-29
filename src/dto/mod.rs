//! The public JSON contract for `/v1/*`, grouped by domain.
//!
//! Deliberately identical to the Arc cloud gateway's data-plane contract, so the
//! same SDK/curl works against a self-hosted `brain-edge` and the hosted API —
//! only the base URL changes.
//!
//! # Value conventions
//!
//! Every route follows these; a field that departs from them is a defect.
//!
//! - **Ids.** 128-bit memory ids are decimal strings (they exceed the JS
//!   safe-integer range); 16-byte ids are hyphenated lowercase UUID strings.
//! - **Spaces.** A space is named by the id the deployment addresses it with
//!   (`space_id`: the control-plane id on the hosted gateway, the key's space
//!   name on a self-host edge) and by its human-readable name (`space` on
//!   whoami: the slug where the deployment has slugs, otherwise equal to
//!   `space_id`). Brain's internal storage id for a space never appears.
//! - **Enumerations** are lowercase `snake_case` names, never numbers, in
//!   requests and responses. A request must send one of the documented names.
//!   A response may carry a name a client was not built with — Brain gains
//!   kinds, stages and states over time, and a value the edge itself does not
//!   recognise is sent as `"unknown"` — so a client decodes any unrecognised
//!   name to an `unknown` variant of its own rather than failing the response.
//!   Bit sets (`flags`) stay integers.
//! - **Opaque bytes** — cursors, fingerprints, blobs, trace ids — are
//!   lowercase hex strings. A cursor is sent back exactly as received; an
//!   absent cursor means there is no further page.
//! - **Timestamps** are integers named for their unit, `<name>_unix_nanos`.

pub mod assertion_time;
mod bounds;
mod decimal;
mod edge_kind;
pub mod entity;
pub mod feedback;
pub mod graph;
pub mod identity;
pub mod llm_credential;
pub mod memory;
pub mod query;
pub mod reasoning;
pub mod reasoning_trace;
pub mod receipt;
pub mod relation;
pub mod schema;
pub mod session;
pub mod space;
pub mod speaker;
pub mod statement;
pub mod subscribe;

use crate::error::ApiError;
use crate::wire_text::Hex;

use bounds::CountBound;

pub use decimal::DecimalU64;

/// The validity filter of a relation or graph read, from its three optional
/// parameters: `as_of_unix_nanos` keeps edges valid at that instant;
/// `valid_from_unix_nanos` / `valid_to_unix_nanos` keep edges whose validity
/// overlaps `[valid_from, valid_to)`; none of them keeps every edge.
///
/// # Errors
/// `as_of_unix_nanos` with a window bound, or a window whose `valid_from` is
/// not before its `valid_to`.
pub fn validity_filter(
    as_of: Option<u64>,
    valid_from: Option<u64>,
    valid_to: Option<u64>,
) -> Result<brain_db_sdk::wire::types::ValidityFilterWire, String> {
    use brain_db_sdk::wire::types::ValidityFilterWire;
    match (as_of, valid_from, valid_to) {
        (None, None, None) => Ok(ValidityFilterWire::Any),
        (Some(at_unix_nanos), None, None) => Ok(ValidityFilterWire::AsOf { at_unix_nanos }),
        (Some(_), ..) => Err(
            "as_of_unix_nanos selects one instant; send it without valid_from_unix_nanos / \
             valid_to_unix_nanos"
                .into(),
        ),
        (None, Some(from), Some(to)) if from >= to => {
            Err("valid_from_unix_nanos must be before valid_to_unix_nanos".into())
        }
        (None, from, to) => Ok(ValidityFilterWire::Window {
            from_unix_nanos: from,
            to_unix_nanos: to,
        }),
    }
}

/// Parse a comma-separated list, skipping empty items.
pub fn csv<T, F>(raw: Option<&String>, parse: F) -> Result<Option<Vec<T>>, String>
where
    F: Fn(&str) -> Result<T, String>,
{
    let Some(raw) = raw else { return Ok(None) };
    let items = raw
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(parse)
        .collect::<Result<Vec<_>, _>>()?;
    Ok(if items.is_empty() { None } else { Some(items) })
}

/// Decode an HTTP memory kind selector: one of the memory kind names.
pub fn memory_kind(raw: &str) -> Result<brain_db_sdk::wire::types::MemoryKindWire, String> {
    use brain_db_sdk::wire::types::MemoryKindWire;
    match raw {
        "episodic" => Ok(MemoryKindWire::Episodic),
        "semantic" => Ok(MemoryKindWire::Semantic),
        "consolidated" => Ok(MemoryKindWire::Consolidated),
        _ => Err(format!("`{raw}` is not a memory kind")),
    }
}

/// A cursor-paged list's `limit` and `cursor` query parameters, as the wire
/// request's `(limit, cursor)`.
///
/// An omitted `limit` is `default`; a sent one must be an unsigned integer in
/// `1..=max`. An omitted `cursor` is the first page (an empty wire cursor); a
/// sent one must be the non-empty hex token a previous page returned.
///
/// # Errors
/// `400 request.invalid` naming `limit` or `cursor`.
pub fn page_query(
    limit: Option<&str>,
    cursor: Option<&str>,
    default: u32,
    max: u32,
) -> Result<(u32, Vec<u8>), ApiError> {
    let limit = limit
        .map(str::parse::<u32>)
        .transpose()
        .map_err(|_| ApiError::invalid_field("limit", "must be an unsigned integer"))?;
    let limit = CountBound::new("limit", default, max)
        .resolve(limit)
        .map_err(|_| ApiError::invalid_field("limit", &format!("must be in 1..={max}")))?;
    let cursor = match cursor {
        None => Vec::new(),
        Some(raw) => {
            let invalid = || ApiError::invalid_field("cursor", "must be a hex continuation token");
            if raw.is_empty() || !raw.bytes().all(|byte| byte.is_ascii_hexdigit()) {
                return Err(invalid());
            }
            Hex::decode(raw).map_err(|_| invalid())?
        }
    };
    Ok((limit, cursor))
}

/// A page's `meta.next_cursor`: the hex token for the next page, or `None`
/// when Brain's empty cursor says the list is exhausted.
#[must_use]
pub fn next_cursor(cursor: &[u8]) -> Option<String> {
    (!cursor.is_empty()).then(|| Hex::encode(cursor))
}
