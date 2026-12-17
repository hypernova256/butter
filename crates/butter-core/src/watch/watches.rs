//! Watching each directory on its own, so ignored ones, such as `target`
//! and `node_modules`, take no inotify watches and wake nobody.
//!
//! The watcher watches what a scan would walk, the directories on the way to
//! tracked files that an ignore rule now covers, and butter's own watch and
//! working-copy directories. A thread here adds watches as directories
//! appear, and redoes the whole set when an ignore file changes, a watched
//! directory is renamed, or a checkout writes a new state. Once a directory
//! is watched it's reported as changed again, so what was created in it
//! before its watch existed is scanned too.

use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::mpsc::Receiver;

use butter_store::object::is_reserved_name;
use notify::event::{ModifyKind, RenameMode};
use notify::{EventKind, PathOp, Watcher};

use super::WATCH_DIR;
use super::server::{Shared, WATCH_LIMIT};
use crate::repo::REPO_DIR;
use crate::working_copy::scan::{IGNORE_FILE, directories};

/// A change to what's watched.
pub(super) enum Rewatch {
    /// A directory appeared, by creation or rename: watch it and what's
    /// under it, unless ignored.
    Directory(Vec<u8>),
    /// Work out every directory to watch again.
    Everything,
}

/// Butter's own directories the watcher needs events from: its cookies,
/// and new working-copy states.
fn own_directories() -> [Vec<u8>; 2] {
    [
        format!("{REPO_DIR}/{WATCH_DIR}").into_bytes(),
        format!("{REPO_DIR}/working_copy").into_bytes(),
    ]
}

/// Every directory to watch, relative to the root, the root itself as the
/// empty path.
pub(super) fn wanted(root: &Path) -> BTreeSet<Vec<u8>> {
    let mut wanted: BTreeSet<Vec<u8>> = directories(root, None).into_iter().collect();
    wanted.insert(Vec::new());
    wanted.extend(own_directories());
    // Tracked files an ignore rule covers are still tracked, so the
    // directories leading to them are watched too.
    if let Ok(state) = crate::working_copy::State::load(&root.join(REPO_DIR)) {
        for path in state.files.keys() {
            let mut end = path.len();
            while let Some(slash) = path[..end].iter().rposition(|&byte| byte == b'/') {
                if !wanted.insert(path[..slash].to_vec()) {
                    break;
                }
                end = slash;
            }
        }
    }
    wanted
}

/// What `event` means for what's watched.
pub(super) fn rewatches(shared: &Shared, event: &notify::Event) -> Vec<Rewatch> {
    let mut rewatches = Vec::new();
    let new_state_prefix = format!("{REPO_DIR}/working_copy/base-");
    for path in &event.paths {
        let Ok(relative) = path.strip_prefix(&shared.root) else {
            continue;
        };
        let relative = relative.as_os_str().as_bytes();
        if relative.is_empty() {
            continue;
        }
        // A checkout writes a new base, and may have tracked files where
        // an ignore rule leaves nothing watched.
        if relative.starts_with(new_state_prefix.as_bytes()) {
            rewatches.push(Rewatch::Everything);
            continue;
        }
        if relative.split(|&byte| byte == b'/').any(is_reserved_name) {
            continue;
        }
        let name = relative.rsplit(|&byte| byte == b'/').next().unwrap_or(&[]);
        if name == b".gitignore" || name == IGNORE_FILE.as_bytes() {
            rewatches.push(Rewatch::Everything);
            continue;
        }
        let renamed_away = matches!(
            event.kind,
            EventKind::Modify(ModifyKind::Name(RenameMode::From | RenameMode::Both))
        );
        // A watched directory renamed keeps its watch under its old name:
        // start over.
        if renamed_away && shared.is_watched(path) {
            rewatches.push(Rewatch::Everything);
            continue;
        }
        let appeared = matches!(
            event.kind,
            EventKind::Create(_)
                | EventKind::Modify(ModifyKind::Name(
                    RenameMode::To | RenameMode::Both | RenameMode::Any
                ))
        );
        if appeared && fs::symlink_metadata(path).is_ok_and(|metadata| metadata.is_dir()) {
            rewatches.push(Rewatch::Directory(relative.to_vec()));
        }
    }
    rewatches
}

/// Watches `paths`, relative to the root, each on its own. A directory that
/// can't be read or is gone is left out; reaching the system's limit gives
/// up. Returns the ones now watched.
pub(super) fn watch(shared: &Shared, paths: Vec<Vec<u8>>) -> Vec<Vec<u8>> {
    let Some(watcher) = shared.watcher.get() else {
        return Vec::new();
    };
    let absolute = |relative: &[u8]| shared.root.join(OsStr::from_bytes(relative));
    let mut ops: Vec<PathOp> = paths
        .iter()
        .map(|path| PathOp::watch_non_recursive(absolute(path)))
        .collect();
    let mut failed: BTreeSet<PathBuf> = BTreeSet::new();
    loop {
        let result = watcher
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .update_paths(ops);
        let Err(err) = result else {
            break;
        };
        let path = match &err.origin {
            Some(PathOp::Watch(path, _)) => Some(path.clone()),
            _ => None,
        };
        let io = match &err.source.kind {
            notify::ErrorKind::Io(io) => Some(io.kind()),
            notify::ErrorKind::PathNotFound => Some(std::io::ErrorKind::NotFound),
            _ => None,
        };
        let limit = matches!(err.source.kind, notify::ErrorKind::MaxFilesWatch)
            || matches!(&err.source.kind, notify::ErrorKind::Io(io) if io.raw_os_error() == Some(28));
        match (path, io) {
            (Some(path), Some(std::io::ErrorKind::PermissionDenied)) if !limit => {
                // Every answer lists it instead.
                if let Ok(relative) = path.strip_prefix(&shared.root) {
                    shared
                        .log()
                        .unwatchable
                        .insert(relative.as_os_str().as_bytes().to_vec());
                }
                failed.insert(path);
            }
            (Some(path), Some(std::io::ErrorKind::NotFound)) if !limit => {
                failed.insert(path);
            }
            _ => {
                let reason = limit.then(|| WATCH_LIMIT.to_owned());
                shared.log().give_up(reason);
                shared.wake.notify_all();
                return Vec::new();
            }
        }
        ops = err.remaining;
    }
    let watched: Vec<Vec<u8>> = paths
        .into_iter()
        .filter(|path| !failed.contains(&absolute(path)))
        .collect();
    shared.note_watched(watched.iter().map(|path| absolute(path)), []);
    watched
}

/// Stops watching `paths`, absolute.
fn unwatch(shared: &Shared, paths: Vec<PathBuf>) {
    let Some(watcher) = shared.watcher.get() else {
        return;
    };
    let mut ops: Vec<PathOp> = paths.iter().cloned().map(PathOp::unwatch).collect();
    // A watch already gone, such as for a removed directory, is fine.
    while let Err(err) = watcher
        .lock()
        .unwrap_or_else(|err| err.into_inner())
        .update_paths(ops)
    {
        ops = err.remaining;
    }
    shared.note_watched([], paths);
}

/// Carries out rewatches until the watcher stops.
pub(super) fn run(shared: &Shared, requests: &Receiver<Rewatch>) {
    while let Ok(first) = requests.recv() {
        let mut batch = vec![first];
        batch.extend(requests.try_iter());
        let count = batch.len();
        let newly = if batch
            .iter()
            .any(|request| matches!(request, Rewatch::Everything))
        {
            let wanted = wanted(&shared.root);
            let absolute = |relative: &[u8]| shared.root.join(OsStr::from_bytes(relative));
            let wanted_absolute: BTreeSet<PathBuf> =
                wanted.iter().map(|path| absolute(path)).collect();
            let current = shared.watched_paths();
            // Stale ones first: a renamed directory's watch is found under
            // its old name, and must go before its new name is watched.
            unwatch(
                shared,
                current.difference(&wanted_absolute).cloned().collect(),
            );
            let current = shared.watched_paths();
            let missing: Vec<Vec<u8>> = wanted
                .into_iter()
                .filter(|path| !current.contains(&absolute(path)))
                .collect();
            watch(shared, missing)
        } else {
            let mut missing = Vec::new();
            for request in batch {
                if let Rewatch::Directory(path) = request {
                    missing.extend(directories(&shared.root, Some(&path)).into_iter().filter(
                        |path| !shared.is_watched(&shared.root.join(OsStr::from_bytes(path))),
                    ));
                }
            }
            watch(shared, missing)
        };
        let mut log = shared.log();
        for path in newly {
            if path.is_empty() || path.split(|&byte| byte == b'/').any(is_reserved_name) {
                continue;
            }
            log.seq += 1;
            let seq = log.seq;
            log.changed.insert(path, seq);
            log.mark_changed();
        }
        shared.pending.fetch_sub(count, Ordering::SeqCst);
        drop(log);
        shared.wake.notify_all();
    }
}
