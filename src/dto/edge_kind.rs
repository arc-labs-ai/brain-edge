//! The snake_case names of the memory-graph edge kinds.

// Private to `dto`: reachable from the DTO modules, not part of the public API.
#![allow(unreachable_pub)]

use std::fmt;

use brain_db_sdk::wire::types::EdgeKindWire;

/// A memory-graph edge kind together with its HTTP name.
///
/// Requests must send one of the exact snake_case names; responses carry the
/// same names for links, graph exports, recall paths, traces and change events.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EdgeKindName(EdgeKindWire);

impl EdgeKindName {
    /// Parse a caller's edge-kind name.
    ///
    /// # Errors
    /// Any text other than one of the exact snake_case names.
    pub fn parse(name: &str) -> Result<Self, UnknownEdgeKind> {
        Ok(Self(match name {
            "caused" => EdgeKindWire::Caused,
            "followed_by" => EdgeKindWire::FollowedBy,
            "derived_from" => EdgeKindWire::DerivedFrom,
            "similar_to" => EdgeKindWire::SimilarTo,
            "contradicts" => EdgeKindWire::Contradicts,
            "supports" => EdgeKindWire::Supports,
            "references" => EdgeKindWire::References,
            "part_of" => EdgeKindWire::PartOf,
            "supersedes" => EdgeKindWire::Supersedes,
            "continued_by" => EdgeKindWire::ContinuedBy,
            other => {
                return Err(UnknownEdgeKind {
                    name: other.to_owned(),
                });
            }
        }))
    }

    /// The edge kind's snake_case name.
    pub const fn as_str(self) -> &'static str {
        match self.0 {
            EdgeKindWire::Caused => "caused",
            EdgeKindWire::FollowedBy => "followed_by",
            EdgeKindWire::DerivedFrom => "derived_from",
            EdgeKindWire::SimilarTo => "similar_to",
            EdgeKindWire::Contradicts => "contradicts",
            EdgeKindWire::Supports => "supports",
            EdgeKindWire::References => "references",
            EdgeKindWire::PartOf => "part_of",
            EdgeKindWire::Supersedes => "supersedes",
            EdgeKindWire::ContinuedBy => "continued_by",
        }
    }

    /// The snake_case name of a wire edge kind.
    pub const fn of(kind: EdgeKindWire) -> &'static str {
        Self(kind).as_str()
    }

    /// The wire edge kind.
    pub const fn wire(self) -> EdgeKindWire {
        self.0
    }
}

impl From<EdgeKindWire> for EdgeKindName {
    fn from(kind: EdgeKindWire) -> Self {
        Self(kind)
    }
}

impl fmt::Display for EdgeKindName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A name that is not one of the edge kinds; carries the name as sent.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UnknownEdgeKind {
    name: String,
}

impl fmt::Display for UnknownEdgeKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "unknown edge kind `{}`", self.name)
    }
}

impl std::error::Error for UnknownEdgeKind {}

impl From<UnknownEdgeKind> for String {
    fn from(error: UnknownEdgeKind) -> Self {
        error.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ALL: [EdgeKindWire; 10] = [
        EdgeKindWire::Caused,
        EdgeKindWire::FollowedBy,
        EdgeKindWire::DerivedFrom,
        EdgeKindWire::SimilarTo,
        EdgeKindWire::Contradicts,
        EdgeKindWire::Supports,
        EdgeKindWire::References,
        EdgeKindWire::PartOf,
        EdgeKindWire::Supersedes,
        EdgeKindWire::ContinuedBy,
    ];

    #[test]
    fn every_edge_kind_round_trips_through_its_name() {
        for kind in ALL {
            let name = EdgeKindName::of(kind);
            assert_eq!(EdgeKindName::parse(name).map(EdgeKindName::wire), Ok(kind));
            assert_eq!(EdgeKindName::from(kind).to_string(), name);
        }
    }

    #[test]
    fn edge_kind_names_are_snake_case() {
        assert_eq!(EdgeKindName::of(EdgeKindWire::FollowedBy), "followed_by");
        assert_eq!(EdgeKindName::of(EdgeKindWire::ContinuedBy), "continued_by");
    }

    #[test]
    fn a_name_that_is_not_exactly_an_edge_kind_is_refused() {
        for name in ["continues", "superseded_by", "Caused", " caused", ""] {
            assert!(EdgeKindName::parse(name).is_err(), "{name:?}");
        }
        let err = EdgeKindName::parse("continues").expect_err("unknown");
        assert_eq!(err.to_string(), "unknown edge kind `continues`");
        assert_eq!(String::from(err), "unknown edge kind `continues`");
    }
}
