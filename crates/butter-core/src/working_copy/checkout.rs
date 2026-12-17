//! Updating the files on disk from one tree to another.
//!
//! Every path is opened one component at a time relative to the working
//! copy's root directory, refusing to follow symlinks. A symlink on disk, or
//! one checked out earlier, can never redirect a write outside the working
//! copy. Tree entry names were validated when the trees were read, so no
//! component is empty, `.`, `..`, or contains a slash.

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::fs::File;
use std::io::{self, Write};
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

use butter_store::durable::random_name;
use butter_store::{EntryKind, ObjectId, Store};
use rustix::fs::{AtFlags, Mode, OFlags};
use rustix::io::Errno;

use super::state::FileState;
use crate::diff::diff_trees;
use crate::error::{Error, Result};

/// Where new files are written before being renamed into place. It's inside
/// `.butter`, on the same filesystem as the working copy, and out of sight
/// of snapshots.
pub(crate) const CHECKOUT_TMP_DIR: &str = "checkout_tmp";

const DIR_FLAGS: OFlags = OFlags::DIRECTORY
    .union(OFlags::NOFOLLOW)
    .union(OFlags::RDONLY)
    .union(OFlags::CLOEXEC);

fn checkout_error(path: &[u8], action: &str, err: impl std::fmt::Display) -> Error {
    Error::Checkout(format!(
        "can't {action} {}: {err}",
        String::from_utf8_lossy(path)
    ))
}

/// Changes the files in `root` from `from` to `to`, and returns the updated
/// state of every tracked file.
pub(crate) fn checkout(
    store: &Store,
    root: &Path,
    repo_dir: &Path,
    from: &ObjectId,
    to: &ObjectId,
    files: &BTreeMap<Vec<u8>, FileState>,
) -> Result<BTreeMap<Vec<u8>, FileState>> {
    let changes = diff_trees(store, from, to)?;
    let root_dir = rustix::fs::open(root, DIR_FLAGS, Mode::empty())
        .map_err(|err| checkout_error(root.as_os_str().as_bytes(), "open", err))?;
    let tmp_path = repo_dir.join(CHECKOUT_TMP_DIR);
    match std::fs::create_dir(&tmp_path) {
        Ok(()) => {}
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
        Err(err) => {
            return Err(checkout_error(
                tmp_path.as_os_str().as_bytes(),
                "create",
                err,
            ));
        }
    }
    let tmp_dir = rustix::fs::open(&tmp_path, DIR_FLAGS, Mode::empty())
        .map_err(|err| checkout_error(tmp_path.as_os_str().as_bytes(), "open", err))?;

    let mut files = files.clone();

    // Remove deleted files first, so a directory can take the place of a
    // file, then remove directories they leave empty.
    let mut emptied_dirs = Vec::new();
    for change in changes.iter().filter(|change| change.after.is_none()) {
        let (parent, name) = split_parent(&change.path);
        if let Some(dir) = open_dir(&root_dir, parent, false)? {
            match rustix::fs::unlinkat(&dir, OsStr::from_bytes(name), AtFlags::empty()) {
                Ok(()) | Err(Errno::NOENT) => {}
                Err(err) => return Err(checkout_error(&change.path, "delete", err)),
            }
        }
        files.remove(&change.path);
        let mut dir = parent;
        while !dir.is_empty() {
            emptied_dirs.push(dir.to_vec());
            dir = split_parent(dir).0;
        }
    }
    emptied_dirs.sort_by_key(|dir| std::cmp::Reverse(dir.len()));
    emptied_dirs.dedup();
    for path in &emptied_dirs {
        let (parent, name) = split_parent(path);
        if let Some(dir) = open_dir(&root_dir, parent, false)? {
            // Directories that still hold untracked files stay.
            let _ = rustix::fs::unlinkat(&dir, OsStr::from_bytes(name), AtFlags::REMOVEDIR);
        }
    }

    for change in &changes {
        let Some(entry) = change.after else {
            continue;
        };
        let (parent, name) = split_parent(&change.path);
        let dir = open_dir(&root_dir, parent, true)?.expect("open_dir creates directories");
        let contents = store.read_blob(&entry.id)?;
        let tmp_name = random_name();
        write_tmp(&tmp_dir, &tmp_name, entry.kind, &contents)
            .map_err(|err| checkout_error(&change.path, "write", err))?;
        if let Err(err) = rustix::fs::renameat(&tmp_dir, &tmp_name, &dir, OsStr::from_bytes(name)) {
            let _ = rustix::fs::unlinkat(&tmp_dir, &tmp_name, AtFlags::empty());
            return Err(checkout_error(&change.path, "replace", err));
        }
        let stat = rustix::fs::statat(&dir, OsStr::from_bytes(name), AtFlags::SYMLINK_NOFOLLOW)
            .map_err(|err| checkout_error(&change.path, "read", err))?;
        files.insert(
            change.path.clone(),
            FileState {
                kind: entry.kind,
                size: stat.st_size as u64,
                mtime_ns: (stat.st_mtime as i64)
                    .saturating_mul(1_000_000_000)
                    .saturating_add(stat.st_mtime_nsec as i64),
                inode: stat.st_ino as u64,
                id: entry.id,
            },
        );
    }
    Ok(files)
}

fn split_parent(path: &[u8]) -> (&[u8], &[u8]) {
    match path.iter().rposition(|&byte| byte == b'/') {
        Some(index) => (&path[..index], &path[index + 1..]),
        None => (&[], path),
    }
}

/// Opens the directory at `path` below `root` without following symlinks.
/// Returns `None` if it doesn't exist and `create` is false.
fn open_dir(root: &OwnedFd, path: &[u8], create: bool) -> Result<Option<OwnedFd>> {
    let mut dir = rustix::io::dup(root).map_err(|err| checkout_error(b".", "open", err))?;
    if path.is_empty() {
        return Ok(Some(dir));
    }
    for component in path.split(|&byte| byte == b'/') {
        let name = OsStr::from_bytes(component);
        let opened = match rustix::fs::openat(&dir, name, DIR_FLAGS, Mode::empty()) {
            Err(Errno::NOENT) if create => {
                match rustix::fs::mkdirat(&dir, name, Mode::from_raw_mode(0o777)) {
                    Ok(()) | Err(Errno::EXIST) => {}
                    Err(err) => return Err(checkout_error(path, "create directory", err)),
                }
                rustix::fs::openat(&dir, name, DIR_FLAGS, Mode::empty())
            }
            other => other,
        };
        dir = match opened {
            Ok(fd) => fd,
            Err(Errno::NOENT) => return Ok(None),
            Err(Errno::NOTDIR | Errno::LOOP) => {
                return Err(checkout_error(
                    path,
                    "use directory",
                    "a file or symlink is in the way",
                ));
            }
            Err(err) => return Err(checkout_error(path, "open directory", err)),
        };
    }
    Ok(Some(dir))
}

fn write_tmp(dir: &impl AsFd, name: &str, kind: EntryKind, contents: &[u8]) -> io::Result<()> {
    if kind == EntryKind::Symlink {
        rustix::fs::symlinkat(OsStr::from_bytes(contents), dir, name)?;
        return Ok(());
    }
    let mode = if kind == EntryKind::Executable {
        0o777
    } else {
        0o666
    };
    let fd = rustix::fs::openat(
        dir,
        name,
        OFlags::CREATE | OFlags::EXCL | OFlags::WRONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::from_raw_mode(mode),
    )?;
    let mut file = File::from(fd);
    file.write_all(contents)
}
