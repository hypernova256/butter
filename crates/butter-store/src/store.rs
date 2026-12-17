//! The on-disk object store.
//!
//! Each object is a zstd-compressed file at `objects/<first 2 hex digits>/<rest>`.
//! New objects are first written to `tmp/` and only move to `objects/` in
//! [`Store::flush`], after their contents are durable. A file in `objects/` is
//! therefore always complete, even after a crash, and a crash before the flush
//! leaves only stray files in `tmp/`, which [`Store::remove_stray_files`]
//! deletes.

use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::fs::{self, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

#[cfg(not(target_os = "linux"))]
use crate::durable::sync_dir;
use crate::durable::{empty_dir, random_suffix, sync_files};
use crate::encoding::DecodeError;
use crate::id::ObjectId;
use crate::object::{ObjectKind, StoredObject};

/// zstd's fastest level. Snapshots hash and store every changed file, so
/// speed matters more than size here.
const COMPRESSION_LEVEL: i32 = 1;

/// The largest blob the store accepts.
pub const MAX_BLOB_SIZE: u64 = 4 << 30;

/// The largest tree, commit, view, or operation. They're small in practice,
/// so a lower limit keeps a hostile object from exhausting memory.
pub const MAX_METADATA_SIZE: u64 = 64 << 20;

fn max_size(kind: ObjectKind) -> u64 {
    match kind {
        ObjectKind::Blob => MAX_BLOB_SIZE,
        _ => MAX_METADATA_SIZE,
    }
}

#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error("object {0} is missing from the store")]
    NotFound(ObjectId),
    #[error("object {id} is corrupt: {reason}")]
    Corrupt { id: ObjectId, reason: String },
    #[error("object {id} is a {actual}, not a {expected}")]
    WrongKind {
        id: ObjectId,
        expected: &'static str,
        actual: &'static str,
    },
    #[error("a {kind} of {size} bytes is larger than the {max}-byte limit")]
    TooLarge {
        kind: &'static str,
        size: u64,
        max: u64,
    },
    #[error("{context}: {source}")]
    Io {
        context: String,
        #[source]
        source: io::Error,
    },
}

pub type Result<T> = std::result::Result<T, StoreError>;

fn io_error(context: impl Into<String>) -> impl FnOnce(io::Error) -> StoreError {
    let context = context.into();
    move |source| StoreError::Io { context, source }
}

fn compress(kind: ObjectKind, body: &[u8]) -> io::Result<Vec<u8>> {
    let mut compressed = Vec::with_capacity(body.len() / 2 + 64);
    let mut encoder = zstd::Encoder::new(&mut compressed, COMPRESSION_LEVEL)?;
    encoder.write_all(&[kind.tag()])?;
    encoder.write_all(body)?;
    encoder.finish()?;
    Ok(compressed)
}

pub struct Store {
    objects_dir: PathBuf,
    tmp_dir: PathBuf,
    /// Objects written since the last flush, and where they wait in `tmp/`.
    staged: Mutex<HashMap<ObjectId, PathBuf>>,
}

impl Store {
    /// Creates an empty store in `path`, which must not exist yet.
    pub fn init(path: &Path) -> Result<Self> {
        fs::create_dir(path).map_err(io_error(format!("creating {}", path.display())))?;
        for dir in ["objects", "tmp"] {
            let dir = path.join(dir);
            fs::create_dir(&dir).map_err(io_error(format!("creating {}", dir.display())))?;
        }
        Ok(Self::open(path))
    }

    pub fn open(path: &Path) -> Self {
        Self {
            objects_dir: path.join("objects"),
            tmp_dir: path.join("tmp"),
            staged: Mutex::new(HashMap::new()),
        }
    }

    fn object_path(&self, id: &ObjectId) -> PathBuf {
        let hex = id.to_hex();
        self.objects_dir.join(&hex[..2]).join(&hex[2..])
    }

    fn staged(&self) -> std::sync::MutexGuard<'_, HashMap<ObjectId, PathBuf>> {
        // A panic while holding the lock can't leave the map half-updated, so
        // a poisoned lock is still safe to use.
        self.staged.lock().unwrap_or_else(|err| err.into_inner())
    }

    pub fn contains(&self, id: &ObjectId) -> bool {
        self.staged().contains_key(id) || self.object_path(id).exists()
    }

    pub fn write<T: StoredObject>(&self, object: &T) -> Result<ObjectId> {
        self.write_raw(T::KIND, &object.encode())
    }

    pub fn write_blob(&self, data: &[u8]) -> Result<ObjectId> {
        self.write_raw(ObjectKind::Blob, data)
    }

    fn write_raw(&self, kind: ObjectKind, body: &[u8]) -> Result<ObjectId> {
        let size = body.len() as u64;
        if size > max_size(kind) {
            return Err(StoreError::TooLarge {
                kind: kind.name(),
                size,
                max: max_size(kind),
            });
        }
        let id = ObjectId::hash(kind, body);
        if self.contains(&id) {
            return Ok(id);
        }

        let compressed =
            compress(kind, body).map_err(io_error(format!("compressing object {id}")))?;

        let tmp = self.tmp_dir.join(format!("{id}-{}", random_suffix()));
        let write = || -> io::Result<()> {
            let mut file = OpenOptions::new().write(true).create_new(true).open(&tmp)?;
            file.write_all(&compressed)
        };
        write().map_err(io_error(format!("writing {}", tmp.display())))?;

        match self.staged().entry(id) {
            Entry::Vacant(entry) => {
                entry.insert(tmp);
            }
            Entry::Occupied(_) => {
                // Another thread staged the same object first.
                let _ = fs::remove_file(&tmp);
            }
        }
        Ok(id)
    }

    pub fn read<T: StoredObject>(&self, id: &ObjectId) -> Result<T> {
        let body = self.read_raw(id, T::KIND)?;
        T::decode(&body).map_err(|DecodeError(reason)| StoreError::Corrupt { id: *id, reason })
    }

    pub fn read_blob(&self, id: &ObjectId) -> Result<Vec<u8>> {
        self.read_raw(id, ObjectKind::Blob)
    }

    fn read_raw(&self, id: &ObjectId, expected: ObjectKind) -> Result<Vec<u8>> {
        let path = self
            .staged()
            .get(id)
            .cloned()
            .unwrap_or_else(|| self.object_path(id));
        let compressed = match fs::read(&path) {
            Ok(data) => data,
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                return Err(StoreError::NotFound(*id));
            }
            Err(err) => return Err(io_error(format!("reading {}", path.display()))(err)),
        };

        let corrupt = |reason: String| StoreError::Corrupt { id: *id, reason };
        // The kind byte comes before the body.
        let limit = max_size(expected) + 1;
        let mut data = Vec::new();
        zstd::Decoder::new(compressed.as_slice())
            .and_then(|decoder| decoder.take(limit + 1).read_to_end(&mut data))
            .map_err(|err| corrupt(format!("can't decompress: {err}")))?;
        if data.len() as u64 > limit {
            return Err(corrupt(format!(
                "larger than the {}-byte limit for a {}",
                max_size(expected),
                expected.name()
            )));
        }

        let (&tag, body) = data
            .split_first()
            .ok_or_else(|| corrupt("empty".to_owned()))?;
        let kind = ObjectKind::from_tag(tag)
            .ok_or_else(|| corrupt(format!("unknown object kind {tag}")))?;
        if ObjectId::hash(kind, body) != *id {
            return Err(corrupt("its contents don't match its ID".to_owned()));
        }
        if kind != expected {
            return Err(StoreError::WrongKind {
                id: *id,
                expected: expected.name(),
                actual: kind.name(),
            });
        }
        data.remove(0);
        Ok(data)
    }

    /// Makes every object written since the last flush durable and moves it
    /// into place. Call this before recording anything that refers to them.
    pub fn flush(&self) -> Result<()> {
        let staged: Vec<(ObjectId, PathBuf)> = self.staged().drain().collect();
        if staged.is_empty() {
            return Ok(());
        }
        let result = self.move_into_place(&staged);
        if result.is_err() {
            // Keep the objects that didn't move readable, so a retry can
            // flush them.
            let mut still_staged = self.staged();
            for (id, tmp) in staged {
                if tmp.exists() {
                    still_staged.insert(id, tmp);
                }
            }
        }
        result
    }

    fn move_into_place(&self, staged: &[(ObjectId, PathBuf)]) -> Result<()> {
        sync_files(&self.tmp_dir, staged.iter().map(|(_, tmp)| tmp.as_path()))
            .map_err(io_error("syncing new objects"))?;

        let mut touched_dirs = Vec::new();
        for (id, tmp) in staged {
            let path = self.object_path(id);
            let dir = path.parent().expect("object paths have a parent");
            match fs::create_dir(dir) {
                Ok(()) => touched_dirs.push(self.objects_dir.clone()),
                Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
                Err(err) => return Err(io_error(format!("creating {}", dir.display()))(err)),
            }
            fs::rename(tmp, &path).map_err(io_error(format!("storing object {id}")))?;
            touched_dirs.push(dir.to_path_buf());
        }

        touched_dirs.sort();
        touched_dirs.dedup();
        #[cfg(target_os = "linux")]
        {
            // One syncfs covers every directory on the filesystem.
            let _ = &touched_dirs;
            sync_files(&self.objects_dir, []).map_err(io_error("syncing the object store"))?;
        }
        #[cfg(not(target_os = "linux"))]
        for dir in &touched_dirs {
            sync_dir(dir).map_err(io_error(format!("syncing {}", dir.display())))?;
        }
        Ok(())
    }

    /// Deletes objects left in `tmp/` by a process that crashed before
    /// flushing. Only call this while holding the repository lock, so no
    /// other process is writing.
    pub fn remove_stray_files(&self) -> Result<()> {
        empty_dir(&self.tmp_dir)
            .map_err(io_error(format!("cleaning up {}", self.tmp_dir.display())))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::object::{EntryKind, Tree, TreeEntry};

    fn store() -> (tempfile::TempDir, Store) {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::init(&dir.path().join("store")).unwrap();
        (dir, store)
    }

    #[test]
    fn reads_staged_and_flushed_objects() {
        let (_dir, store) = store();
        let blob = store.write_blob(b"hello").unwrap();
        assert_eq!(store.read_blob(&blob).unwrap(), b"hello");
        store.flush().unwrap();
        assert_eq!(store.read_blob(&blob).unwrap(), b"hello");

        let reopened = Store::open(&_dir.path().join("store"));
        assert_eq!(reopened.read_blob(&blob).unwrap(), b"hello");
    }

    #[test]
    fn unflushed_objects_are_gone_after_a_crash() {
        let (dir, store) = store();
        let blob = store.write_blob(b"unflushed").unwrap();
        drop(store);

        let reopened = Store::open(&dir.path().join("store"));
        assert!(matches!(
            reopened.read_blob(&blob),
            Err(StoreError::NotFound(_))
        ));
        fs::create_dir(dir.path().join("store/tmp/leftover-dir")).unwrap();
        reopened.remove_stray_files().unwrap();
        assert_eq!(
            fs::read_dir(dir.path().join("store/tmp")).unwrap().count(),
            0
        );
    }

    #[test]
    fn writing_the_same_object_twice_is_a_no_op() {
        let (_dir, store) = store();
        let first = store.write_blob(b"same").unwrap();
        let second = store.write_blob(b"same").unwrap();
        assert_eq!(first, second);
        store.flush().unwrap();
        assert_eq!(store.write_blob(b"same").unwrap(), first);
        store.flush().unwrap();
    }

    #[test]
    fn detects_corruption_and_wrong_kinds() {
        let (dir, store) = store();
        let tree = Tree::new(vec![TreeEntry {
            name: b"file".to_vec(),
            kind: EntryKind::File,
            id: ObjectId::ROOT,
        }])
        .unwrap();
        let tree_id = store.write(&tree).unwrap();
        let blob_id = store.write_blob(b"contents").unwrap();
        store.flush().unwrap();

        assert!(matches!(
            store.read_blob(&tree_id),
            Err(StoreError::WrongKind { .. })
        ));

        let hex = blob_id.to_hex();
        let path = dir
            .path()
            .join("store/objects")
            .join(&hex[..2])
            .join(&hex[2..]);
        let other = zstd::encode_all(&b"\x01tampered"[..], 1).unwrap();
        fs::write(&path, other).unwrap();
        assert!(matches!(
            store.read_blob(&blob_id),
            Err(StoreError::Corrupt { .. })
        ));

        fs::write(&path, b"not zstd").unwrap();
        assert!(matches!(
            store.read_blob(&blob_id),
            Err(StoreError::Corrupt { .. })
        ));
    }
}
