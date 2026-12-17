//! The record of what the files on disk were last snapshotted or checked out
//! as. Comparing a file's metadata with this record tells a snapshot whether
//! it needs to read the file again.

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use butter_store::durable::write_atomic;
use butter_store::encoding::{DecodeError, Reader, Writer};
use butter_store::{EntryKind, ObjectId};

use crate::error::{Error, Result, io_error};

const FORMAT_VERSION: u8 = 2;

/// Version 1 had no change times. Its entries load with a change time of
/// zero, which never matches, so the next snapshot rereads every file once.
const FORMAT_VERSION_WITHOUT_CTIME: u8 = 1;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileState {
    pub kind: EntryKind,
    pub size: u64,
    pub mtime_ns: i64,
    /// When the file's metadata last changed. Unlike the modification time,
    /// no process can set it back, so it catches edits that hide their
    /// modification time.
    pub ctime_ns: i64,
    pub inode: u64,
    pub id: ObjectId,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct State {
    /// The commit the files on disk belong to.
    pub commit_id: ObjectId,
    /// The tree the files on disk matched when this state was saved.
    pub tree_id: ObjectId,
    /// When the files were last examined, in nanoseconds since the epoch.
    pub snapshot_time_ns: i64,
    /// Tracked files by path, with `/` between components.
    pub files: BTreeMap<Vec<u8>, FileState>,
}

fn state_path(repo_dir: &Path) -> PathBuf {
    repo_dir.join("working_copy").join("state")
}

fn watch_token_path(workspace_dir: &Path) -> PathBuf {
    workspace_dir.join("working_copy").join("watch_token")
}

/// The watcher's token for when the files were last scanned, and when the
/// last full scan was, in seconds since the epoch, if there is one.
/// Anything unreadable counts as none, which means a full scan.
pub fn load_watch_token(workspace_dir: &Path) -> Option<(crate::watch::Token, u64)> {
    let text = fs::read_to_string(watch_token_path(workspace_dir)).ok()?;
    let mut fields = text.trim_end().split(' ');
    let (watcher, seq, full_scan) = (fields.next()?, fields.next()?, fields.next()?);
    let plain = !watcher.is_empty()
        && watcher.len() <= 64
        && watcher.bytes().all(|byte| byte.is_ascii_alphanumeric());
    let token = crate::watch::Token {
        watcher: plain.then(|| watcher.to_owned())?,
        seq: seq.parse().ok()?,
    };
    Some((token, full_scan.parse().ok()?))
}

/// Saves the watcher's token and when the last full scan was, or removes
/// them. Never written through a symlink, and not synced to disk: losing
/// it only costs a full scan.
pub fn save_watch_token(workspace_dir: &Path, token: Option<&crate::watch::Token>, full_scan: u64) {
    let path = watch_token_path(workspace_dir);
    let saved = token.is_some_and(|token| {
        let text = format!("{} {} {full_scan}\n", token.watcher, token.seq);
        let dir = path.parent().expect("the token path has a parent");
        crate::watch::write_private(dir, "watch_token", text.as_bytes())
    });
    if !saved {
        let _ = fs::remove_file(&path);
    }
}

impl State {
    pub fn new(commit_id: ObjectId, tree_id: ObjectId) -> Self {
        Self {
            commit_id,
            tree_id,
            snapshot_time_ns: 0,
            files: BTreeMap::new(),
        }
    }

    pub fn load(repo_dir: &Path) -> Result<Self> {
        let path = state_path(repo_dir);
        let data = fs::read(&path).map_err(io_error(format!("reading {}", path.display())))?;
        Self::decode(&data)
            .map_err(|err| Error::Damaged(format!("{} is invalid: {err}", path.display())))
    }

    pub fn save(&self, repo_dir: &Path) -> Result<()> {
        let path = state_path(repo_dir);
        let dir = path.parent().expect("the state path has a parent");
        match fs::create_dir(dir) {
            Ok(()) => {}
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
            Err(err) => return Err(io_error(format!("creating {}", dir.display()))(err)),
        }
        write_atomic(&path, &self.encode()).map_err(io_error(format!("writing {}", path.display())))
    }

    fn encode(&self) -> Vec<u8> {
        let mut w = Writer::default();
        w.u8(FORMAT_VERSION);
        w.object_id(&self.commit_id);
        w.object_id(&self.tree_id);
        w.i64(self.snapshot_time_ns);
        w.length(self.files.len());
        for (path, file) in &self.files {
            w.bytes(path);
            w.u8(file.kind.tag());
            w.u64(file.size);
            w.i64(file.mtime_ns);
            w.i64(file.ctime_ns);
            w.u64(file.inode);
            w.object_id(&file.id);
        }
        w.into_bytes()
    }

    fn decode(data: &[u8]) -> std::result::Result<Self, DecodeError> {
        let mut r = Reader::new(data);
        let has_ctime = match r.u8()? {
            FORMAT_VERSION => true,
            FORMAT_VERSION_WITHOUT_CTIME => false,
            version => {
                return Err(DecodeError::new(format!(
                    "unsupported format version {version}"
                )));
            }
        };
        let commit_id = r.object_id()?;
        let tree_id = r.object_id()?;
        let snapshot_time_ns = r.i64()?;
        let count = r.length()?;
        let mut files = BTreeMap::new();
        for _ in 0..count {
            let path = r.bytes()?.to_vec();
            let kind = EntryKind::from_tag(r.u8()?)
                .ok_or_else(|| DecodeError::new("unknown file kind"))?;
            let file = FileState {
                kind,
                size: r.u64()?,
                mtime_ns: r.i64()?,
                ctime_ns: if has_ctime { r.i64()? } else { 0 },
                inode: r.u64()?,
                id: r.object_id()?,
            };
            files.insert(path, file);
        }
        r.finish()?;
        Ok(Self {
            commit_id,
            tree_id,
            snapshot_time_ns,
            files,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_through_disk() {
        let dir = tempfile::tempdir().unwrap();
        let mut state = State::new(ObjectId::from_bytes([1; 32]), ObjectId::from_bytes([2; 32]));
        state.snapshot_time_ns = 123;
        state.files.insert(
            b"src/main.rs".to_vec(),
            FileState {
                kind: EntryKind::Executable,
                size: 42,
                mtime_ns: -5,
                ctime_ns: 7,
                inode: 9,
                id: ObjectId::from_bytes([3; 32]),
            },
        );
        state.save(dir.path()).unwrap();
        assert_eq!(State::load(dir.path()).unwrap(), state);

        // A version 1 state, which had no change times, still loads.
        let mut old = Writer::default();
        old.u8(FORMAT_VERSION_WITHOUT_CTIME);
        old.object_id(&state.commit_id);
        old.object_id(&state.tree_id);
        old.i64(state.snapshot_time_ns);
        old.length(1);
        old.bytes(b"src/main.rs");
        old.u8(EntryKind::Executable.tag());
        old.u64(42);
        old.i64(-5);
        old.u64(9);
        old.object_id(&ObjectId::from_bytes([3; 32]));
        fs::write(state_path(dir.path()), old.into_bytes()).unwrap();
        let loaded = State::load(dir.path()).unwrap();
        assert_eq!(loaded.files[&b"src/main.rs".to_vec()].ctime_ns, 0);
        assert_eq!(loaded.files[&b"src/main.rs".to_vec()].size, 42);

        fs::write(state_path(dir.path()), b"garbage").unwrap();
        assert!(matches!(State::load(dir.path()), Err(Error::Damaged(_))));
    }
}
