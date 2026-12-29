//! Caller-supplied sizes a read is bounded by: page and traversal counts, and
//! the list of sessions a read may be narrowed to.

// Private to `dto`: reachable from the DTO modules, not part of the public API.
#![allow(unreachable_pub)]

use std::fmt;

/// A count parameter's range: `1..=max`, with `default` standing in when the
/// caller omits it.
///
/// An omitted value is the caller declining to choose, so the default stands.
/// A value the caller actually sent is validated, never adjusted: Brain rejects
/// a bound outside its range, so HTTP callers get the protocol's contract — a
/// request for 101 rows is an error, never a silently truncated page of 100
/// that a client paginating on the count it asked for would read as the end of
/// the data.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CountBound {
    field: &'static str,
    default: u32,
    max: u32,
}

impl CountBound {
    /// The bound on the request field `field`. `default` lies in `1..=max`.
    pub const fn new(field: &'static str, default: u32, max: u32) -> Self {
        debug_assert!(default != 0 && default <= max);
        Self {
            field,
            default,
            max,
        }
    }

    /// The count to send Brain: the default when `supplied` is absent,
    /// otherwise `supplied` itself.
    ///
    /// # Errors
    /// A supplied count outside `1..=max`.
    pub fn resolve(self, supplied: Option<u32>) -> Result<u32, CountOutOfRange> {
        match supplied {
            None => Ok(self.default),
            Some(count) if (1..=self.max).contains(&count) => Ok(count),
            Some(count) => Err(CountOutOfRange {
                field: self.field,
                max: self.max,
                got: count,
            }),
        }
    }
}

/// A supplied count outside its field's range.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CountOutOfRange {
    field: &'static str,
    max: u32,
    got: u32,
}

impl fmt::Display for CountOutOfRange {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} must be in 1..={}, got {}",
            self.field, self.max, self.got
        )
    }
}

impl std::error::Error for CountOutOfRange {}

impl From<CountOutOfRange> for String {
    fn from(error: CountOutOfRange) -> Self {
        error.to_string()
    }
}

/// The sessions a read is narrowed to, as the wire's optional
/// `session_filter`.
///
/// An empty list is no filter rather than a filter matching nothing — the
/// distinction an HTTP caller gets by omitting the field.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionFilter(Vec<u64>);

impl SessionFilter {
    /// The most sessions one read may name. Brain refuses a longer list as an
    /// invalid argument, so the edge refuses it first, naming the cap.
    pub const MAX_SESSIONS: usize = 1024;

    /// The filter over `sessions`.
    ///
    /// # Errors
    /// More than [`Self::MAX_SESSIONS`] sessions.
    pub fn new(sessions: Vec<u64>) -> Result<Self, TooManySessions> {
        if sessions.len() > Self::MAX_SESSIONS {
            return Err(TooManySessions {
                got: sessions.len(),
            });
        }
        Ok(Self(sessions))
    }

    /// The wire's `session_filter`: `None` for an empty list.
    pub fn into_wire(self) -> Option<Vec<u64>> {
        (!self.0.is_empty()).then_some(self.0)
    }
}

/// A session list longer than [`SessionFilter::MAX_SESSIONS`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TooManySessions {
    got: usize,
}

impl fmt::Display for TooManySessions {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "sessions must name at most {} sessions, got {}",
            SessionFilter::MAX_SESSIONS,
            self.got
        )
    }
}

impl std::error::Error for TooManySessions {}

impl From<TooManySessions> for String {
    fn from(error: TooManySessions) -> Self {
        error.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LIMIT: CountBound = CountBound::new("limit", 50, 100);

    #[test]
    fn an_omitted_count_is_the_default() {
        assert_eq!(LIMIT.resolve(None), Ok(50));
    }

    #[test]
    fn a_supplied_count_from_one_to_the_max_is_kept_as_sent() {
        assert_eq!(LIMIT.resolve(Some(1)), Ok(1));
        assert_eq!(LIMIT.resolve(Some(100)), Ok(100));
    }

    #[test]
    fn a_supplied_count_outside_the_range_is_refused_not_clamped() {
        let over = LIMIT.resolve(Some(101)).expect_err("one past the max");
        assert_eq!(over.to_string(), "limit must be in 1..=100, got 101");
        let zero = CountBound::new("max_depth", 2, 8)
            .resolve(Some(0))
            .expect_err("zero");
        assert_eq!(String::from(zero), "max_depth must be in 1..=8, got 0");
    }

    #[test]
    fn an_empty_session_list_is_no_filter_at_all() {
        // Not a filter matching nothing: that would answer every read with an
        // empty page for callers who simply did not narrow it.
        assert_eq!(SessionFilter::new(Vec::new()).unwrap().into_wire(), None);
        assert_eq!(
            SessionFilter::new(vec![7]).unwrap().into_wire(),
            Some(vec![7])
        );
    }

    #[test]
    fn a_session_list_at_the_cap_is_kept_and_one_past_it_is_refused() {
        // At the cap, not over it. An off-by-one here would make the edge
        // refuse a list the engine accepts, which is worse than not checking.
        let at_cap = SessionFilter::new(vec![1; SessionFilter::MAX_SESSIONS]).unwrap();
        assert_eq!(
            at_cap.into_wire().unwrap_or_default().len(),
            SessionFilter::MAX_SESSIONS
        );
        let err =
            SessionFilter::new(vec![1; SessionFilter::MAX_SESSIONS + 1]).expect_err("past the cap");
        assert_eq!(
            err.to_string(),
            "sessions must name at most 1024 sessions, got 1025"
        );
    }
}
