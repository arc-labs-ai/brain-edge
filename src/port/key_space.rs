//! The name a credential's own key gives the space it is bound to.
//!
//! Brain mints a key into a space either by name — the storage id is then
//! `UUIDv5(UUIDv5(ROOT, namespace), name)`, the same derivation it applies to
//! an `act_as.space` string — or by storage id alone. A key bound by name
//! reaches the same space as a delegated request naming that string, and both
//! deployments must then report the space by that name, never by Brain's
//! storage id.

use std::sync::Arc;

use brain_db_sdk::derive_space_id;

/// What the edge knows of the name a credential's own key binds.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum KeySpace {
    /// Not learnt from Brain yet.
    #[default]
    Unknown,
    /// The key binds its space by this name.
    Named(Arc<str>),
    /// The key binds its space by storage id alone, or Brain will not list
    /// the key's namespace to it; the storage id is the space's only name.
    Unnamed,
}

impl KeySpace {
    /// The key's space among the names Brain lists for its namespace: the
    /// first non-empty name that derives `space_id` in `namespace`.
    ///
    /// [`Self::Unnamed`] when none does. Brain lists the spaces of the shard
    /// the connection is bound to, which is the shard holding the key's own
    /// space, so a space the key reaches is among them once it exists.
    #[must_use]
    pub fn among<'a>(
        namespace: &str,
        space_id: [u8; 16],
        names: impl IntoIterator<Item = &'a str>,
    ) -> Self {
        names
            .into_iter()
            .find(|name| !name.is_empty() && derive_space_id(namespace, name) == space_id)
            .map_or(Self::Unnamed, |name| Self::Named(Arc::from(name)))
    }

    /// The name, when the key binds its space by one.
    #[must_use]
    pub fn name(&self) -> Option<Arc<str>> {
        match self {
            Self::Named(name) => Some(Arc::clone(name)),
            Self::Unknown | Self::Unnamed => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SPACE: &str = "01a26961-64f5-7c00-bb01-0def32cfc36b";

    #[test]
    fn the_name_that_derives_the_bound_id_is_the_key_space() {
        let bound = derive_space_id("acme", SPACE);
        let found = KeySpace::among("acme", bound, ["other", "", SPACE]);
        assert_eq!(found, KeySpace::Named(Arc::from(SPACE)));
    }

    #[test]
    fn a_name_from_another_namespace_is_not_the_key_space() {
        let bound = derive_space_id("acme", SPACE);
        assert_eq!(
            KeySpace::among("globex", bound, [SPACE]),
            KeySpace::Unnamed,
            "the derivation folds the namespace, so the same string elsewhere is another space"
        );
    }

    #[test]
    fn a_key_bound_by_storage_id_has_no_name() {
        let mut bound = [0u8; 16];
        bound[0] = 0x01;
        assert_eq!(
            KeySpace::among("acme", bound, [SPACE, "notes"]),
            KeySpace::Unnamed
        );
        assert_eq!(KeySpace::Unnamed.name(), None);
        assert_eq!(KeySpace::Unknown.name(), None);
    }
}
