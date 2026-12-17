//! Reading trees as flat lists of files.

use std::collections::BTreeMap;

use butter_store::{EntryKind, ObjectId, Store, Tree};

use crate::error::Result;

/// A file in a flattened tree.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileEntry {
    pub kind: EntryKind,
    pub id: ObjectId,
}

/// Lists every file in a tree by its path, with `/` between components.
pub fn flatten(store: &Store, tree_id: &ObjectId) -> Result<BTreeMap<Vec<u8>, FileEntry>> {
    let mut files = BTreeMap::new();
    flatten_into(store, tree_id, &mut Vec::new(), &mut files)?;
    Ok(files)
}

fn flatten_into(
    store: &Store,
    tree_id: &ObjectId,
    prefix: &mut Vec<u8>,
    files: &mut BTreeMap<Vec<u8>, FileEntry>,
) -> Result<()> {
    let tree: Tree = store.read(tree_id)?;
    for entry in tree.entries() {
        let prefix_len = prefix.len();
        if !prefix.is_empty() {
            prefix.push(b'/');
        }
        prefix.extend_from_slice(&entry.name);
        if entry.kind == EntryKind::Tree {
            flatten_into(store, &entry.id, prefix, files)?;
        } else {
            files.insert(
                prefix.clone(),
                FileEntry {
                    kind: entry.kind,
                    id: entry.id,
                },
            );
        }
        prefix.truncate(prefix_len);
    }
    Ok(())
}
