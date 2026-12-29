//! Public naming for the request's exact space.

use brain_db_sdk::ConnectionInfo;

use crate::port::ResolvedCredential;
use crate::wire_text::UuidText;

/// Maps the request's storage space ID to its public ID. Other storage
/// IDs have no public name in the response.
#[derive(Clone, Debug)]
pub struct SpaceNames {
    own_storage_id: [u8; 16],
    own: String,
}

impl SpaceNames {
    /// Names for a request whose own space has storage id `own_storage_id`
    /// and public id `own`.
    #[must_use]
    pub fn own(own_storage_id: [u8; 16], own: String) -> Self {
        Self {
            own_storage_id,
            own,
        }
    }

    /// Names for `ident`'s request over `connection`: its own space is the
    /// one Brain runs the request in, named as the deployment names it.
    #[must_use]
    pub fn of(ident: &ResolvedCredential, connection: &ConnectionInfo) -> Self {
        let storage = ident.space_id(connection);
        Self::own(storage, ident.public_space_id(&UuidText::render(&storage)))
    }

    /// The public id of the space whose storage id is `storage_id`.
    #[must_use]
    pub fn name(&self, storage_id: &[u8; 16]) -> Option<String> {
        self.is_own(storage_id).then(|| self.own.clone())
    }

    /// The request's own space.
    #[must_use]
    pub fn own_id(&self) -> &str {
        &self.own
    }

    /// Whether `storage_id` is the request's own space.
    #[must_use]
    pub fn is_own(&self, storage_id: &[u8; 16]) -> bool {
        *storage_id == self.own_storage_id
    }
}
