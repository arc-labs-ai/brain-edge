//! The names a response gives the spaces its rows came from.

use std::collections::HashMap;

use brain_db_sdk::wire::types::RecallResponseFrame;
use brain_db_sdk::{ConnectionInfo, derive_space_id};

use crate::dto::uuid_string;
use crate::port::ResolvedCredential;

/// The names a response gives the spaces its rows came from.
///
/// Brain reports a row's space by its storage id, which is Brain's own
/// addressing and never leaves the edge. The request's own space is named by
/// its public id; another space of the namespace (a namespace-scoped recall)
/// by the name Brain lists it under. A space with no name the edge can learn
/// is reported as `null`.
#[derive(Clone, Debug)]
pub struct SpaceNames {
    own_storage_id: [u8; 16],
    own: String,
    others: HashMap<[u8; 16], String>,
}

impl SpaceNames {
    /// Names for a request whose own space has storage id `own_storage_id`
    /// and public id `own`.
    #[must_use]
    pub fn own(own_storage_id: [u8; 16], own: String) -> Self {
        Self {
            own_storage_id,
            own,
            others: HashMap::new(),
        }
    }

    /// Names for `ident`'s request over `connection`: its own space is the
    /// one Brain runs the request in, named as the deployment names it.
    #[must_use]
    pub fn of(ident: &ResolvedCredential, connection: &ConnectionInfo) -> Self {
        let storage = ident.space_id(connection);
        Self::own(storage, ident.public_space_id(&uuid_string(&storage)))
    }

    /// The request's own storage id.
    #[must_use]
    pub fn own_storage_id(&self) -> &[u8; 16] {
        &self.own_storage_id
    }

    /// Learn the other spaces of `namespace` from the names Brain lists.
    #[must_use]
    pub fn with_listed<'a>(
        mut self,
        namespace: &str,
        names: impl IntoIterator<Item = &'a str>,
    ) -> Self {
        for name in names {
            if name.is_empty() {
                continue;
            }
            let id = derive_space_id(namespace, name);
            if id != self.own_storage_id {
                self.others.insert(id, name.to_owned());
            }
        }
        self
    }

    /// The public id of the space whose storage id is `storage_id`.
    #[must_use]
    pub fn name(&self, storage_id: &[u8; 16]) -> Option<String> {
        if *storage_id == self.own_storage_id {
            Some(self.own.clone())
        } else {
            self.others.get(storage_id).cloned()
        }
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

/// Whether a recall's frames name a space other than the request's own, in
/// a hit or in the trace's per-space reads.
#[must_use]
pub fn foreign_spaces(frames: &[RecallResponseFrame], own_storage_id: &[u8; 16]) -> bool {
    frames.iter().any(|frame| {
        frame.memories.iter().any(|m| m.space_id != *own_storage_id)
            || frame.trace.as_ref().is_some_and(|t| {
                t.space_reads
                    .iter()
                    .any(|read| read.space != *own_storage_id)
            })
    })
}
