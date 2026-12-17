//! Content-addressed object storage for butter.

pub mod durable;
pub mod encoding;
pub mod id;
pub mod object;
pub mod store;

pub use encoding::DecodeError;
pub use id::{ChangeId, ObjectId};
pub use object::{
    Commit, EntryKind, Operation, Signature, StoredObject, Timestamp, Tree, TreeEntry, View,
};
pub use store::{Store, StoreError};
