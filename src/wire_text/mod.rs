//! The text forms the HTTP contract gives to Brain's binary identifiers and
//! opaque bytes.
//!
//! - A 128-bit memory id is a decimal string ([`MemoryIdText`]).
//! - A 16-byte entity, statement, relation, space or generation id is a
//!   hyphenated lowercase UUID string ([`UuidText`]).
//! - Opaque bytes — cursors, fingerprints, blobs, trace ids — are lowercase hex
//!   ([`Hex`]).
//!
//! Each type parses the caller's text exactly once, refusing a malformed value
//! with a typed error, and renders the one canonical form every response uses.
//! The module is crate-internal: the DTOs, handlers and ports reach it through
//! `crate::wire_text`, and nothing here is part of the library's public API.

// Crate-internal by construction: the module is private to the crate root, so
// its `pub` items are reachable from every edge module and from no other crate.
#![allow(unreachable_pub)]

mod hex;
mod memory_id;
mod uuid;

pub use hex::Hex;
pub use memory_id::MemoryIdText;
pub use uuid::UuidText;
