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
mod decimal;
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

use brain_db_sdk::wire::types::WireMemoryId;

use crate::error::ApiError;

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

/// Resolve a caller-supplied numeric bound, or the default when it is omitted.
///
/// An omitted value is the caller declining to choose, so the default stands.
/// A value the caller actually sent is validated, never adjusted: Brain rejects
/// a bound outside its range, so quietly substituting a different one here
/// would give HTTP callers a different contract from the protocol — a request
/// for 101 rows would come back as a silently truncated page of 100 while the
/// same request over the wire is an error, and a client paginating on the count
/// it asked for would read that as the end of the data.
pub(crate) fn bounded(
    field: &str,
    supplied: Option<u32>,
    default: u32,
    max: u32,
) -> Result<u32, String> {
    match supplied {
        None => Ok(default),
        Some(n) if (1..=max).contains(&n) => Ok(n),
        Some(n) => Err(format!("{field} must be in 1..={max}, got {n}")),
    }
}

/// Ceiling on `session_filter` — the list of session ids a read may be
/// narrowed to.
///
/// Mirrors Brain's own cap. The engine accepted an unbounded list until it
/// didn't: a longer list is now `InvalidArgument`. So a caller that sends
/// 5,000 ids is refused either way, and the only question is whether the
/// refusal names the cap here, before a round trip, or arrives as a generic
/// validation error from the engine.
pub(crate) const MAX_SESSION_FILTER: usize = 1024;

/// Turn a caller's `sessions` list into the wire's optional `session_filter`.
///
/// An empty list is NO filter rather than a filter matching nothing — a
/// distinction an HTTP caller gets by omitting the field, and the reason this
/// returns an `Option` rather than the list.
///
/// # Errors
/// A list longer than [`MAX_SESSION_FILTER`].
pub(crate) fn session_filter(sessions: Vec<u64>) -> Result<Option<Vec<u64>>, String> {
    if sessions.len() > MAX_SESSION_FILTER {
        return Err(format!(
            "sessions must name at most {MAX_SESSION_FILTER} sessions, got {}",
            sessions.len()
        ));
    }
    Ok((!sessions.is_empty()).then_some(sessions))
}

/// Parse a decimal memory-id string to a 128-bit wire id.
pub(crate) fn parse_memory_id(s: &str) -> Result<WireMemoryId, String> {
    s.trim()
        .parse::<WireMemoryId>()
        .map_err(|_| format!("`{s}` is not a valid memory id"))
}

/// Format a 16-byte big-endian memory id as its 128-bit decimal string —
/// the same form `WireMemoryId` renders, so a memory row and a graph memory
/// node share one id representation.
pub(crate) fn mem_id_decimal(b: &[u8; 16]) -> String {
    u128::from_be_bytes(*b).to_string()
}

/// Lowercase-hex encode opaque bytes (keyset cursors) for a URL query param.
/// Dependency-free; cursors are short (≤ ~60 bytes).
pub(crate) fn hex_encode(b: &[u8]) -> String {
    use std::fmt::Write as _;
    // `write!` into the buffer directly; `format!` allocates a String per byte.
    b.iter()
        .fold(String::with_capacity(b.len() * 2), |mut s, byte| {
            let _ = write!(s, "{byte:02x}");
            s
        })
}

/// Decode a lowercase/uppercase-hex cursor string back to bytes.
pub(crate) fn hex_decode(s: &str) -> Result<Vec<u8>, String> {
    let s = s.trim();
    if !s.len().is_multiple_of(2) {
        return Err("cursor: odd-length hex".into());
    }
    (0..s.len())
        .step_by(2)
        .map(|i| {
            u8::from_str_radix(&s[i..i + 2], 16).map_err(|_| "cursor: invalid hex".to_string())
        })
        .collect()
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
    let limit = bounded("limit", limit, default, max)
        .map_err(|_| ApiError::invalid_field("limit", &format!("must be in 1..={max}")))?;
    let cursor = match cursor {
        None => Vec::new(),
        Some(raw) => {
            let invalid = || ApiError::invalid_field("cursor", "must be a hex continuation token");
            if raw.is_empty() || !raw.bytes().all(|byte| byte.is_ascii_hexdigit()) {
                return Err(invalid());
            }
            hex_decode(raw).map_err(|_| invalid())?
        }
    };
    Ok((limit, cursor))
}

/// A page's `meta.next_cursor`: the hex token for the next page, or `None`
/// when Brain's empty cursor says the list is exhausted.
#[must_use]
pub fn next_cursor(cursor: &[u8]) -> Option<String> {
    (!cursor.is_empty()).then(|| hex_encode(cursor))
}

/// Parse a canonical UUID string (hyphenated or not) into a raw 16-byte id.
/// Dependency-free counterpart to [`uuid_string`]; entity / statement / relation
/// path ids arrive as UUID strings and resolve back to the wire's 16-byte form.
pub(crate) fn parse_uuid(s: &str) -> Result<[u8; 16], String> {
    let hex: String = s.trim().chars().filter(|c| *c != '-').collect();
    if hex.len() != 32 {
        return Err(format!("`{s}` is not a valid UUID"));
    }
    let mut out = [0u8; 16];
    for (i, byte) in out.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&hex[i * 2..i * 2 + 2], 16)
            .map_err(|_| format!("`{s}` is not a valid UUID"))?;
    }
    Ok(out)
}

/// Format a 16-byte id as a canonical hyphenated UUID string (no `uuid` dep).
pub(crate) fn uuid_string(b: &[u8; 16]) -> String {
    let h = |i: usize| format!("{:02x}", b[i]);
    format!(
        "{}{}{}{}-{}{}-{}{}-{}{}-{}{}{}{}{}{}",
        h(0),
        h(1),
        h(2),
        h(3),
        h(4),
        h(5),
        h(6),
        h(7),
        h(8),
        h(9),
        h(10),
        h(11),
        h(12),
        h(13),
        h(14),
        h(15),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hex_round_trips() {
        let bytes = vec![0x2a, 0x00, 0xff, 0x18, 0x7b];
        let s = hex_encode(&bytes);
        assert_eq!(s, "2a00ff187b");
        assert_eq!(hex_decode(&s).unwrap(), bytes);
    }

    #[test]
    fn hex_decode_rejects_odd_and_nonhex() {
        assert!(hex_decode("abc").is_err());
        assert!(hex_decode("zz").is_err());
    }

    #[test]
    fn mem_id_decimal_is_be_u128() {
        let mut b = [0u8; 16];
        b[15] = 1;
        assert_eq!(mem_id_decimal(&b), "1");
        b = [0xffu8; 16];
        assert_eq!(mem_id_decimal(&b), u128::MAX.to_string());
    }

    #[test]
    fn uuid_parse_round_trips() {
        let mut b = [0u8; 16];
        b[0] = 0x11;
        b[15] = 0x2a;
        let s = uuid_string(&b);
        assert_eq!(s, "11000000-0000-0000-0000-00000000002a");
        assert_eq!(parse_uuid(&s).unwrap(), b);
        // Hyphen-free form parses identically.
        assert_eq!(
            parse_uuid(
                "110000000000000000000000000000 2a"
                    .replace(' ', "")
                    .as_str()
            )
            .unwrap(),
            b
        );
    }

    #[test]
    fn uuid_parse_rejects_bad_shapes() {
        assert!(parse_uuid("not-a-uuid").is_err());
        assert!(parse_uuid("11000000-0000-0000-0000-00000000002").is_err()); // 31 hex
        assert!(parse_uuid("zz000000-0000-0000-0000-00000000002a").is_err()); // non-hex
    }

    #[test]
    fn an_empty_session_list_is_no_filter_at_all() {
        // Not a filter matching nothing: that would answer every read with an
        // empty page for callers who simply did not narrow it.
        assert!(session_filter(Vec::new()).unwrap().is_none());
        assert_eq!(session_filter(vec![7]).unwrap().unwrap(), vec![7]);
    }

    #[test]
    fn a_session_list_past_the_cap_is_refused_here() {
        // At the cap, not over it. An off-by-one here would make the edge
        // refuse a list the engine accepts, which is worse than not checking.
        assert!(
            session_filter(vec![1; MAX_SESSION_FILTER])
                .unwrap()
                .is_some()
        );
        let err = session_filter(vec![1; MAX_SESSION_FILTER + 1]).expect_err("past the cap");
        assert!(err.contains("1024"), "names the cap: {err}");
        assert!(err.contains("1025"), "and what was sent: {err}");
    }
}
