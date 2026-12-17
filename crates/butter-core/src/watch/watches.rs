//! Watching each directory on its own, so ignored ones, such as `target`
//! and `node_modules`, take no inotify watches and wake nobody.
//!
//! The watcher watches what a scan would walk, the directories on the way to
//! tracked files that an ignore rule now covers, and butter's own watch and
//! working-copy directories. A thread here adds watches as directories
//! appear, and works out the whole set again when an ignore file changes, a
//! watched directory is renamed, or a checkout writes a new state.
//!
//! A directory is listed before it's watched, so what's created in it in
//! between makes no event. So once a directory is watched it's listed
//! again, and anything new under it watched, until nothing is; and it's
//! reported as changed, so a scan looks at what's in it.
//!
//! What's watched comes from the watcher itself at the start of each batch:
//! it drops a directory's watch when the directory is removed or renamed,
//! and a name used again needs a new one.

use std::collections::{BTreeSet, HashMap};
use std::ffi::OsStr;
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::mpsc::Receiver;
use std::time::{Duration, Instant};

use butter_store::object::is_reserved_name;
use notify::event::{ModifyKind, RenameMode};
use notify::{EventKind, PathOp, Watcher};

use super::WATCH_DIR;
use super::server::{MAX_REMEMBERED, Shared, WATCH_LIMIT};
use crate::repo::REPO_DIR;
use crate::working_copy::scan::{IGNORE_FILE, directories};

/// The least time between working out everything to watch, so a flood of
/// ignore-file changes can't keep the watcher walking the workspace without
/// pause. Short, since answers wait for it.
const EVERYTHING_EVERY: Duration = Duration::from_millis(100);

/// How long after working out everything a new working-copy state is
/// checked for tracked files to watch. A snapshot racing an ignore-file
/// change can track a file in a directory the change left unwatched.
const TRACKED_AFTER_EVERYTHING: Duration = Duration::from_secs(10);

/// A change to what's watched.
pub(super) enum Rewatch {
    /// A directory appeared, by creation or rename: watch it and what's
    /// under it, unless ignored.
    Directory(Vec<u8>),
    /// Work out every directory to watch again.
    Everything,
    /// The working-copy state changed: watch the directories leading to
    /// tracked files, if everything was worked out lately. Answers don't
    /// wait for this.
    Tracked,
}

impl Rewatch {
    /// Whether answers wait for it.
    pub(super) fn is_awaited(&self) -> bool {
        !matches!(self, Rewatch::Tracked)
    }
}

/// Butter's own directories the watcher needs events from: its cookies,
/// and new working-copy states.
fn own_directories() -> [Vec<u8>; 2] {
    [
        format!("{REPO_DIR}/{WATCH_DIR}").into_bytes(),
        format!("{REPO_DIR}/working_copy").into_bytes(),
    ]
}

/// Whether every component of `path`, relative to `root`, is a real
/// directory rather than a symlink, so watching it can't reach outside the
/// workspace. `known` remembers answers across calls.
fn is_real_directory(root: &Path, path: &[u8], known: &mut HashMap<Vec<u8>, bool>) -> bool {
    if path.is_empty() {
        return true;
    }
    if let Some(answer) = known.get(path) {
        return *answer;
    }
    let parent_real = match path.iter().rposition(|&byte| byte == b'/') {
        Some(slash) => is_real_directory(root, &path[..slash], known),
        None => true,
    };
    let real = parent_real
        && fs::symlink_metadata(root.join(OsStr::from_bytes(path)))
            .is_ok_and(|metadata| metadata.is_dir());
    known.insert(path.to_vec(), real);
    real
}

/// The directories leading to tracked files, relative to the root, that
/// are real directories in the workspace.
fn tracked_directories(root: &Path) -> BTreeSet<Vec<u8>> {
    let mut directories = BTreeSet::new();
    let Ok(state) = crate::working_copy::State::load(&root.join(REPO_DIR)) else {
        return directories;
    };
    let mut known = HashMap::new();
    for path in state.files.keys() {
        let mut end = path.len();
        while let Some(slash) = path[..end].iter().rposition(|&byte| byte == b'/') {
            let directory = &path[..slash];
            if directories.contains(directory) {
                break;
            }
            if is_real_directory(root, directory, &mut known) {
                directories.insert(directory.to_vec());
            }
            end = slash;
        }
    }
    directories
}

/// Every directory to watch, relative to the root, the root itself as the
/// empty path.
fn wanted(root: &Path, tracked: &BTreeSet<Vec<u8>>) -> BTreeSet<Vec<u8>> {
    let mut wanted: BTreeSet<Vec<u8>> = directories(root, None).into_iter().collect();
    wanted.insert(Vec::new());
    wanted.extend(own_directories());
    wanted.extend(tracked.iter().cloned());
    wanted
}

/// The tracked directories at or under `path`.
fn tracked_under(tracked: &BTreeSet<Vec<u8>>, path: &[u8]) -> Vec<Vec<u8>> {
    let mut prefix = path.to_vec();
    prefix.push(b'/');
    let below = tracked
        .range(prefix.clone()..)
        .take_while(|directory| directory.starts_with(&prefix));
    tracked
        .get(path)
        .into_iter()
        .chain(below)
        .cloned()
        .collect()
}

/// What `event` means for what's watched.
pub(super) fn rewatches(shared: &Shared, event: &notify::Event) -> Vec<Rewatch> {
    let mut rewatches = Vec::new();
    let base_prefix = format!("{REPO_DIR}/working_copy/base-");
    let state_path = format!("{REPO_DIR}/working_copy/state");
    let appeared = matches!(
        event.kind,
        EventKind::Create(_)
            | EventKind::Modify(ModifyKind::Name(
                RenameMode::To | RenameMode::Both | RenameMode::Any
            ))
    );
    let renamed_away = matches!(
        event.kind,
        EventKind::Modify(ModifyKind::Name(RenameMode::From | RenameMode::Both))
    );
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
        if relative.starts_with(base_prefix.as_bytes()) {
            if appeared {
                rewatches.push(Rewatch::Everything);
            }
            continue;
        }
        if relative == state_path.as_bytes() {
            if appeared || matches!(event.kind, EventKind::Modify(_)) {
                rewatches.push(Rewatch::Tracked);
            }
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
        // A watched directory renamed keeps its watch under its old name:
        // start over.
        if renamed_away && shared.is_watched(path) {
            rewatches.push(Rewatch::Everything);
            continue;
        }
        if appeared && fs::symlink_metadata(path).is_ok_and(|metadata| metadata.is_dir()) {
            rewatches.push(Rewatch::Directory(relative.to_vec()));
        }
    }
    rewatches
}

/// The directories the watcher watches now, relative to the root.
fn watched_now(shared: &Shared) -> BTreeSet<Vec<u8>> {
    let Some(watcher) = shared.watcher.get() else {
        return BTreeSet::new();
    };
    let paths = watcher
        .lock()
        .unwrap_or_else(|err| err.into_inner())
        .watched_paths()
        .unwrap_or_default();
    paths
        .into_iter()
        .filter_map(|watched| {
            watched
                .path
                .strip_prefix(&shared.root)
                .ok()
                .map(|relative| relative.as_os_str().as_bytes().to_vec())
        })
        .collect()
}

/// Whether `err` is the system's limit on watches.
fn is_limit(err: &notify::Error) -> bool {
    matches!(err.kind, notify::ErrorKind::MaxFilesWatch)
        || matches!(&err.kind, notify::ErrorKind::Io(io) if io.raw_os_error() == Some(28))
}

/// Whether `err` means the path is gone or no longer a directory, so there
/// is nothing to watch.
fn is_gone(err: &notify::Error) -> bool {
    match &err.kind {
        notify::ErrorKind::PathNotFound => true,
        notify::ErrorKind::Io(io) => {
            matches!(
                io.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
            ) || io.raw_os_error() == Some(rustix::io::Errno::LOOP.raw_os_error())
        }
        _ => false,
    }
}

/// Watches `paths`, relative to the root, each on its own. A directory gone,
/// or no longer a directory, is left out; one that can't be watched for any
/// other reason is listed in every answer instead. Reaching the system's
/// limit, or losing the watcher, gives up. Returns the ones now watched.
fn watch(shared: &Shared, paths: &[Vec<u8>]) -> Vec<Vec<u8>> {
    let Some(watcher) = shared.watcher.get() else {
        return Vec::new();
    };
    if paths.is_empty() {
        return Vec::new();
    }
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
            Some(PathOp::Watch(path, _)) => path.clone(),
            // Not about one path: the watcher itself failed.
            _ => {
                let reason = is_limit(&err.source).then(|| WATCH_LIMIT.to_owned());
                give_up(shared, reason);
                return Vec::new();
            }
        };
        if is_limit(&err.source) {
            give_up(shared, Some(WATCH_LIMIT.to_owned()));
            return Vec::new();
        }
        if !is_gone(&err.source)
            && let Ok(relative) = path.strip_prefix(&shared.root)
        {
            shared
                .log()
                .unwatchable
                .insert(relative.as_os_str().as_bytes().to_vec());
        }
        failed.insert(path);
        ops = err.remaining;
    }
    paths
        .iter()
        .filter(|path| !failed.contains(&absolute(path)))
        .cloned()
        .collect()
}

fn give_up(shared: &Shared, reason: Option<String>) {
    shared.log().give_up(reason);
    shared.wake.notify_all();
}

/// Stops watching `paths`, relative to the root.
fn unwatch(shared: &Shared, paths: &[Vec<u8>]) {
    let Some(watcher) = shared.watcher.get() else {
        return;
    };
    let mut ops: Vec<PathOp> = paths
        .iter()
        .map(|path| PathOp::unwatch(shared.root.join(OsStr::from_bytes(path))))
        .collect();
    // A watch already gone, such as for a removed directory, is fine; the
    // watcher failing isn't.
    while !ops.is_empty() {
        let result = watcher
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .update_paths(ops);
        match result {
            Ok(()) => break,
            Err(err) if err.origin.is_some() => ops = err.remaining,
            Err(_) => {
                give_up(shared, None);
                break;
            }
        }
    }
}

/// Watches `missing`, then lists again under what's newly watched and
/// watches what's there that isn't yet, until nothing new turns up.
/// `watched` is what's watched, kept up to date. Returns every directory
/// newly watched.
fn watch_all(
    shared: &Shared,
    tracked: &BTreeSet<Vec<u8>>,
    watched: &mut BTreeSet<Vec<u8>>,
    mut missing: BTreeSet<Vec<u8>>,
) -> Vec<Vec<u8>> {
    let mut tried: BTreeSet<Vec<u8>> = BTreeSet::new();
    let mut newly = Vec::new();
    while !missing.is_empty() && !shared.log().broken {
        let batch: Vec<Vec<u8>> = missing.into_iter().collect();
        tried.extend(batch.iter().cloned());
        let added = watch(shared, &batch);
        watched.extend(added.iter().cloned());
        // One walk under everything just watched.
        missing = directories(&shared.root, Some(&added))
            .into_iter()
            .chain(
                added
                    .iter()
                    .flat_map(|directory| tracked_under(tracked, directory)),
            )
            .filter(|path| !watched.contains(path) && !tried.contains(path))
            .collect();
        newly.extend(added);
    }
    // A directory swapped for a symlink between listing and watching would
    // have the watch follow it out of the workspace.
    let mut known = HashMap::new();
    let (real, swapped): (Vec<Vec<u8>>, Vec<Vec<u8>>) = newly
        .into_iter()
        .partition(|path| is_real_directory(&shared.root, path, &mut known));
    unwatch(shared, &swapped);
    for path in &swapped {
        watched.remove(path);
    }
    real
}

/// Makes the watcher give up if the rewatching thread ends while it's
/// still wanted, such as by a panic: without it, nothing would be watched
/// as directories appear, and answers would wait on it.
struct GiveUpUnlessDone<'a> {
    shared: &'a Shared,
    done: bool,
}

impl Drop for GiveUpUnlessDone<'_> {
    fn drop(&mut self) {
        if !self.done {
            give_up(self.shared, None);
        }
    }
}

/// Carries out rewatches until the watcher stops.
pub(super) fn run(shared: &Shared, requests: &Receiver<Rewatch>) {
    let mut guard = GiveUpUnlessDone {
        shared,
        done: false,
    };
    let mut tracked = tracked_directories(&shared.root);
    let mut last_everything: Option<Instant> = None;
    let mut watched = watched_now(shared);
    let initial = wanted(&shared.root, &tracked);
    // Nothing to report at the start: no question can ask about earlier.
    watch_all(shared, &tracked, &mut watched, initial);
    finish(shared, &watched, Vec::new(), 0);
    shared.started_watching();

    while let Ok(first) = requests.recv() {
        let mut batch = vec![first];
        batch.extend(requests.try_iter());
        let everything = batch
            .iter()
            .any(|request| matches!(request, Rewatch::Everything));
        if everything && let Some(last) = last_everything {
            let wait = EVERYTHING_EVERY.saturating_sub(last.elapsed());
            if !wait.is_zero() {
                std::thread::sleep(wait);
                batch.extend(requests.try_iter());
            }
        }
        let awaited = batch.iter().filter(|request| request.is_awaited()).count();
        let recent = last_everything.is_some_and(|last| last.elapsed() < TRACKED_AFTER_EVERYTHING);
        // Most snapshots save the state; that matters only just after the
        // ignore rules changed.
        if awaited == 0 && !recent {
            continue;
        }
        watched = watched_now(shared);
        let missing: BTreeSet<Vec<u8>> = if everything {
            last_everything = Some(Instant::now());
            tracked = tracked_directories(&shared.root);
            shared.log().unwatchable.clear();
            let wanted = wanted(&shared.root, &tracked);
            // Stale ones first: a renamed directory's watch is found under
            // its old name, and must go before its new name is watched.
            let stale: Vec<Vec<u8>> = watched.difference(&wanted).cloned().collect();
            unwatch(shared, &stale);
            for path in &stale {
                watched.remove(path);
            }
            wanted.difference(&watched).cloned().collect()
        } else {
            let mut missing = BTreeSet::new();
            if recent
                && batch
                    .iter()
                    .any(|request| matches!(request, Rewatch::Tracked))
            {
                tracked = tracked_directories(&shared.root);
                missing.extend(tracked.iter().cloned());
            }
            let appeared: Vec<Vec<u8>> = batch
                .iter()
                .filter_map(|request| match request {
                    Rewatch::Directory(path) => Some(path.clone()),
                    _ => None,
                })
                .collect();
            missing.extend(directories(&shared.root, Some(&appeared)));
            for path in &appeared {
                missing.extend(tracked_under(&tracked, path));
            }
            missing.retain(|path| !watched.contains(path));
            missing
        };
        let newly = watch_all(shared, &tracked, &mut watched, missing);
        finish(shared, &watched, newly, awaited);
    }
    guard.done = true;
}

/// Records `watched` as what's watched, reports what's newly watched as
/// changed, and counts `done` rewatches as carried out.
fn finish(shared: &Shared, watched: &BTreeSet<Vec<u8>>, newly: Vec<Vec<u8>>, done: usize) {
    let root = &shared.root;
    shared.set_watched(
        watched
            .iter()
            .map(|path| root.join(OsStr::from_bytes(path))),
    );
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
    if log.changed.len() > MAX_REMEMBERED {
        log.seq += 1;
        log.valid_from = log.seq;
        log.changed.clear();
    }
    shared.pending.fetch_sub(done, Ordering::SeqCst);
    drop(log);
    shared.wake.notify_all();
}
