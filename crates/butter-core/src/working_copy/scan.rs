//! Turning the files on disk into a tree.

use std::collections::{BTreeMap, HashSet};
use std::ffi::OsStr;
use std::fs::{self, Metadata};
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use butter_store::object::{is_reserved_name, validate_name};
use butter_store::store::MAX_BLOB_SIZE;
use butter_store::{EntryKind, ObjectId, Store, Tree, TreeEntry};
use ignore::{DirEntry, ParallelVisitor, ParallelVisitorBuilder, WalkBuilder, WalkState};
use rayon::prelude::*;
use rustix::fs::{Mode, OFlags};
use rustix::io::Errno;

use super::state::{FileState, State};
use crate::config::OVERRIDE_CONFIG_FILE;
use crate::error::{Error, Result, io_error};
use crate::tree::{MAX_DEPTH, MAX_PATH_LEN};

/// Files modified this close to a scan may change again within the
/// filesystem's timestamp granularity, so the next scan rereads them.
const RACY_WINDOW_NS: i64 = 2_000_000_000;

/// Ignore files with `.gitignore` syntax that butter reads in addition to
/// `.gitignore`. Its rules take precedence where the two disagree.
pub const IGNORE_FILE: &str = ".butterignore";

pub struct Scan {
    pub tree_id: ObjectId,
    pub files: BTreeMap<Vec<u8>, FileState>,
    /// When the scan started, in nanoseconds since the epoch.
    pub time_ns: i64,
    /// Whether any file was read, added, or removed. If not, the saved
    /// state is still accurate and doesn't need rewriting.
    pub changed: bool,
    /// Files and directories left out, and why.
    pub skipped: Vec<Skipped>,
}

/// A file or directory a scan left out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Skipped {
    pub path: PathBuf,
    pub reason: &'static str,
}

struct Found {
    path: Vec<u8>,
    kind: EntryKind,
    size: u64,
    mtime_ns: i64,
    ctime_ns: i64,
    inode: u64,
    /// How many names the file has. An edit through one name changes the
    /// others, which a watcher reports under that name only.
    links: u64,
}

/// The paths a partial scan looks at: ones a watcher saw change, each with
/// everything under it, and the directories leading to them.
pub struct Scope {
    changed: HashSet<Vec<u8>>,
    ancestors: HashSet<Vec<u8>>,
}

impl Scope {
    /// The scope for `changed`, paths relative to the root with `/` between
    /// components. Returns `None` when only a full scan will do: when the
    /// root itself or an ignore file changed, since that can change what's
    /// tracked anywhere below it.
    pub fn new(changed: impl IntoIterator<Item = Vec<u8>>) -> Option<Scope> {
        let mut scope = Scope {
            changed: HashSet::new(),
            ancestors: HashSet::new(),
        };
        for path in changed {
            let name = path.rsplit(|&byte| byte == b'/').next().unwrap_or(&[]);
            if path.is_empty() || name == IGNORE_FILE.as_bytes() || name == b".gitignore" {
                return None;
            }
            let mut end = path.len();
            while let Some(slash) = path[..end].iter().rposition(|&byte| byte == b'/') {
                if !scope.ancestors.insert(path[..slash].to_vec()) {
                    break;
                }
                end = slash;
            }
            scope.changed.insert(path);
        }
        Some(scope)
    }

    /// Whether `path` changed, or is under a path that did.
    fn covers(&self, path: &[u8]) -> bool {
        if self.changed.contains(path) {
            return true;
        }
        let mut end = path.len();
        while let Some(slash) = path[..end].iter().rposition(|&byte| byte == b'/') {
            if self.changed.contains(&path[..slash]) {
                return true;
            }
            end = slash;
        }
        false
    }

    /// Whether a walk must enter or report `path`.
    fn reaches(&self, path: &[u8]) -> bool {
        self.ancestors.contains(path) || self.covers(path)
    }
}

/// Scans the working copy at `root`, storing any file that changed since
/// `previous` was saved. Files tracked in `previous` stay tracked even if an
/// ignore rule now matches them.
///
/// Only changed files are read, and the trees are only rebuilt if something
/// changed, so a scan of an unchanged working copy costs one `lstat` per file.
pub fn scan(store: &Store, root: &Path, previous: State) -> Result<Scan> {
    scan_in(store, root, previous, None)
}

/// Like [`scan`], but looks only at the paths in `scope`, trusting that
/// nothing else changed since `previous` was saved, as a watcher reported.
pub fn scan_scope(store: &Store, root: &Path, previous: State, scope: Scope) -> Result<Scan> {
    scan_in(store, root, previous, Some(Arc::new(scope)))
}

fn scan_in(store: &Store, root: &Path, previous: State, scope: Option<Arc<Scope>>) -> Result<Scan> {
    let time_ns = now_ns();
    let (mut found, mut skipped) = walk(root, scope.clone())?;

    let seen: HashSet<&[u8]> = found.iter().map(|file| file.path.as_slice()).collect();
    let mut still_tracked = Vec::new();
    let mut removed = Vec::new();
    let in_scope = |path: &[u8]| scope.as_ref().is_none_or(|scope| scope.covers(path));
    for path in previous
        .files
        .keys()
        .filter(|path| in_scope(path) && !seen.contains(path.as_slice()))
    {
        match stat_tracked(root, path)? {
            Some(file) => still_tracked.push(file),
            None => removed.push(path.clone()),
        }
    }
    // Tracked files outside the scope that are other names of a file that
    // changed: one the walk found, a tracked one now gone or ignored, or a
    // changed name the walk leaves out, such as an ignored one.
    if let Some(scope) = &scope {
        let mut linked: HashSet<u64> = found
            .iter()
            .chain(&still_tracked)
            .filter(|file| file.links > 1)
            .map(|file| file.inode)
            .collect();
        linked.extend(
            removed
                .iter()
                .filter_map(|path| previous.files.get(path))
                .map(|known| known.inode),
        );
        for path in &scope.changed {
            if seen.contains(path.as_slice()) || previous.files.contains_key(path) {
                continue;
            }
            if let Ok(metadata) = fs::symlink_metadata(root.join(OsStr::from_bytes(path)))
                && metadata.is_file()
                && metadata.nlink() > 1
            {
                linked.insert(metadata.ino());
            }
        }
        if !linked.is_empty() {
            for (path, known) in &previous.files {
                if !scope.covers(path) && linked.contains(&known.inode) {
                    match stat_tracked(root, path)? {
                        Some(file) => still_tracked.push(file),
                        None => removed.push(path.clone()),
                    }
                }
            }
        }
    }
    drop(seen);
    found.extend(still_tracked);
    found.retain(|file| {
        let fits = file.size <= MAX_BLOB_SIZE;
        if !fits {
            skipped.push(Skipped {
                path: root.join(OsStr::from_bytes(&file.path)),
                reason: "it's larger than 4 GiB",
            });
        }
        fits
    });

    let racy_after = previous.snapshot_time_ns.saturating_sub(RACY_WINDOW_NS);
    let unchanged = |file: &Found| {
        previous.files.get(&file.path).is_some_and(|known| {
            known.kind == file.kind
                && known.size == file.size
                && known.mtime_ns == file.mtime_ns
                && known.ctime_ns == file.ctime_ns
                && known.inode == file.inode
                && file.mtime_ns < racy_after
        })
    };
    let updates: Vec<(Vec<u8>, Option<FileState>)> = found
        .into_par_iter()
        .filter(|file| !unchanged(file))
        .map(|file| {
            let full_path = root.join(OsStr::from_bytes(&file.path));
            let Some(id) = store_contents(store, &full_path, file.kind)? else {
                // Deleted since the walk found it.
                return Ok((file.path, None));
            };
            let state = FileState {
                kind: file.kind,
                size: file.size,
                mtime_ns: file.mtime_ns,
                ctime_ns: file.ctime_ns,
                inode: file.inode,
                id,
            };
            Ok((file.path, Some(state)))
        })
        .collect::<Result<_>>()?;

    let changed = !updates.is_empty() || !removed.is_empty();
    let mut tree_changed = !removed.is_empty();
    let mut files = previous.files;
    for path in removed {
        files.remove(&path);
    }
    for (path, update) in updates {
        match update {
            Some(state) => {
                let same_content = files
                    .get(&path)
                    .is_some_and(|known| known.kind == state.kind && known.id == state.id);
                tree_changed |= !same_content;
                files.insert(path, state);
            }
            None => {
                tree_changed |= files.remove(&path).is_some();
            }
        }
    }

    let tree_id = if tree_changed {
        write_tree(store, &files)?
    } else {
        previous.tree_id
    };
    Ok(Scan {
        tree_id,
        files,
        time_ns,
        changed,
        skipped,
    })
}

/// Looks up a tracked file that the walk didn't find, either because an
/// ignore rule now matches it or because it's gone.
fn stat_tracked(root: &Path, path: &[u8]) -> Result<Option<Found>> {
    if !parents_are_directories(root, path)? {
        return Ok(None);
    }
    let full_path = root.join(OsStr::from_bytes(path));
    match fs::symlink_metadata(&full_path) {
        Ok(metadata) => Ok(describe(path.to_vec(), &metadata)),
        Err(err) if is_missing(&err) => Ok(None),
        Err(err) => Err(io_error(format!("reading {}", full_path.display()))(err)),
    }
}

/// Whether every directory above `path` is a real directory rather than a
/// symlink, so reading `path` can't reach outside the working copy.
fn parents_are_directories(root: &Path, path: &[u8]) -> Result<bool> {
    let mut dir = root.to_path_buf();
    let components: Vec<&[u8]> = path.split(|&byte| byte == b'/').collect();
    for component in &components[..components.len() - 1] {
        dir.push(OsStr::from_bytes(component));
        match fs::symlink_metadata(&dir) {
            Ok(metadata) if metadata.is_dir() => {}
            Ok(_) => return Ok(false),
            Err(err) if is_missing(&err) => return Ok(false),
            Err(err) => return Err(io_error(format!("reading {}", dir.display()))(err)),
        }
    }
    Ok(true)
}

fn now_ns() -> i64 {
    let since_epoch = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    i64::try_from(since_epoch.as_nanos()).unwrap_or(i64::MAX)
}

fn is_missing(err: &io::Error) -> bool {
    matches!(
        err.kind(),
        io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
    )
}

fn describe(path: Vec<u8>, metadata: &Metadata) -> Option<Found> {
    let file_type = metadata.file_type();
    let kind = if file_type.is_symlink() {
        EntryKind::Symlink
    } else if file_type.is_file() {
        if metadata.permissions().mode() & 0o111 != 0 {
            EntryKind::Executable
        } else {
            EntryKind::File
        }
    } else {
        return None;
    };
    Some(Found {
        path,
        kind,
        size: metadata.len(),
        mtime_ns: metadata
            .mtime()
            .saturating_mul(1_000_000_000)
            .saturating_add(metadata.mtime_nsec()),
        ctime_ns: metadata
            .ctime()
            .saturating_mul(1_000_000_000)
            .saturating_add(metadata.ctime_nsec()),
        inode: metadata.ino(),
        links: metadata.nlink(),
    })
}

/// Stores a file's contents, or a symlink's target. Returns `None` if the
/// file is gone or is no longer the kind the walk saw; the next scan will
/// see it as it is then.
fn store_contents(store: &Store, path: &Path, kind: EntryKind) -> Result<Option<ObjectId>> {
    let opened = match kind {
        EntryKind::Symlink => {
            fs::read_link(path).map(|target| Contents::Symlink(target.into_os_string()))
        }
        _ => open_regular_file(path).map(|file| match file {
            Some(file) => Contents::File(file),
            None => Contents::Gone,
        }),
    };
    let contents = match opened {
        Ok(contents) => contents,
        Err(err) if is_gone(&err) => Contents::Gone,
        Err(err) => return Err(io_error(format!("reading {}", path.display()))(err)),
    };
    Ok(match contents {
        Contents::Symlink(target) => Some(store.write_blob(target.as_bytes())?),
        Contents::File(file) => Some(store.write_blob_from(file)?),
        Contents::Gone => None,
    })
}

enum Contents {
    Symlink(std::ffi::OsString),
    File(fs::File),
    Gone,
}

/// Whether reading a path failed because it's gone or became a symlink.
fn is_gone(err: &io::Error) -> bool {
    is_missing(err) || err.raw_os_error() == Some(Errno::LOOP.raw_os_error())
}

/// Opens a regular file without following a symlink or blocking on a FIFO
/// that replaced it since the walk. Returns `None` if it isn't a regular
/// file anymore.
fn open_regular_file(path: &Path) -> io::Result<Option<fs::File>> {
    let fd = rustix::fs::open(
        path,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::empty(),
    )?;
    let file = fs::File::from(fd);
    Ok(file.metadata()?.is_file().then_some(file))
}

/// Walks the working copy, or only the parts of it `scope` reaches.
fn walk(root: &Path, scope: Option<Arc<Scope>>) -> Result<(Vec<Found>, Vec<Skipped>)> {
    let found = Mutex::new(Vec::new());
    // The entry filter must be 'static, so it shares this through an Arc.
    let skipped = Arc::new(Mutex::new(Vec::new()));
    let first_error = Mutex::new(None);

    let skipped_by_filter = Arc::clone(&skipped);
    let root_len = root.as_os_str().len();
    let filter_scope = scope.clone();
    let filter_root = root.to_owned();
    let walker = WalkBuilder::new(root)
        .hidden(false)
        .ignore(false)
        .parents(false)
        .git_global(false)
        .git_exclude(false)
        .require_git(false)
        .add_custom_ignore_filename(IGNORE_FILE)
        .follow_links(false)
        .filter_entry(move |entry| {
            let name = entry.file_name();
            if entry.depth() == 0 {
                return true;
            }
            if let Some(scope) = &filter_scope {
                let relative = entry
                    .path()
                    .strip_prefix(&filter_root)
                    .unwrap_or(entry.path());
                if !scope.reaches(relative.as_os_str().as_bytes()) {
                    return false;
                }
            }
            if is_reserved_name(name.as_bytes()) {
                return false;
            }
            if entry.depth() == 1 && name == OVERRIDE_CONFIG_FILE {
                return false;
            }
            let reason = if validate_name(name.as_bytes()).is_err() {
                "butter can't store its name"
            } else if entry.depth() > MAX_DEPTH
                || entry.path().as_os_str().len() > root_len + 1 + MAX_PATH_LEN
            {
                "its path is too long or too deeply nested"
            } else {
                return true;
            };
            skipped_by_filter
                .lock()
                .unwrap_or_else(|err| err.into_inner())
                .push(Skipped {
                    path: entry.path().to_owned(),
                    reason,
                });
            false
        })
        .build_parallel();

    walker.visit(&mut CollectorBuilder {
        root,
        scope: scope.as_deref(),
        found: &found,
        first_error: &first_error,
    });

    if let Some(message) = first_error
        .into_inner()
        .unwrap_or_else(|err| err.into_inner())
    {
        return Err(Error::Io {
            context: "scanning the working copy".to_owned(),
            source: io::Error::other(message),
        });
    }
    Ok((
        found.into_inner().unwrap_or_else(|err| err.into_inner()),
        std::mem::take(&mut *skipped.lock().unwrap_or_else(|err| err.into_inner())),
    ))
}

/// Collects the files one walker thread finds, and hands them over when the
/// thread finishes, so threads don't contend on a lock for every file.
struct Collector<'a> {
    root: &'a Path,
    /// Only files this covers are collected; the rest of what the walk
    /// enters are the directories leading to them.
    scope: Option<&'a Scope>,
    local: Vec<Found>,
    found: &'a Mutex<Vec<Found>>,
    first_error: &'a Mutex<Option<String>>,
}

impl Collector<'_> {
    fn fail(&self, message: String) -> WalkState {
        self.first_error
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .get_or_insert(message);
        WalkState::Quit
    }
}

impl ParallelVisitor for Collector<'_> {
    fn visit(&mut self, result: std::result::Result<DirEntry, ignore::Error>) -> WalkState {
        let entry = match result {
            Ok(entry) => entry,
            Err(err) => return self.fail(err.to_string()),
        };
        if entry.depth() == 0 {
            return WalkState::Continue;
        }
        let relative = entry
            .path()
            .strip_prefix(self.root)
            .expect("walked paths are inside the root");
        if self
            .scope
            .is_some_and(|scope| !scope.covers(relative.as_os_str().as_bytes()))
        {
            return WalkState::Continue;
        }
        let metadata = match entry.metadata() {
            Ok(metadata) => metadata,
            Err(err) => {
                if err.into_io_error().as_ref().is_some_and(is_missing) {
                    return WalkState::Continue;
                }
                return self.fail(format!("reading {}", entry.path().display()));
            }
        };
        if let Some(file) = describe(relative.as_os_str().as_bytes().to_vec(), &metadata) {
            self.local.push(file);
        }
        WalkState::Continue
    }
}

impl Drop for Collector<'_> {
    fn drop(&mut self) {
        self.found
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .append(&mut self.local);
    }
}

struct CollectorBuilder<'a> {
    root: &'a Path,
    scope: Option<&'a Scope>,
    found: &'a Mutex<Vec<Found>>,
    first_error: &'a Mutex<Option<String>>,
}

impl<'s> ParallelVisitorBuilder<'s> for CollectorBuilder<'s> {
    fn build(&mut self) -> Box<dyn ParallelVisitor + 's> {
        Box::new(Collector {
            root: self.root,
            scope: self.scope,
            local: Vec::new(),
            found: self.found,
            first_error: self.first_error,
        })
    }
}

#[derive(Default)]
struct Dir {
    files: Vec<TreeEntry>,
    dirs: BTreeMap<Vec<u8>, Dir>,
}

/// Writes the tree for `files`, and a subtree for each directory in it.
pub fn write_tree(store: &Store, files: &BTreeMap<Vec<u8>, FileState>) -> Result<ObjectId> {
    let mut root = Dir::default();
    for (path, file) in files {
        let mut components = path.split(|&byte| byte == b'/').peekable();
        let mut dir = &mut root;
        while let Some(component) = components.next() {
            if components.peek().is_none() {
                dir.files.push(TreeEntry {
                    name: component.to_vec(),
                    kind: file.kind,
                    id: file.id,
                });
            } else {
                dir = dir.dirs.entry(component.to_vec()).or_default();
            }
        }
    }
    write_dir(store, root)
}

fn write_dir(store: &Store, dir: Dir) -> Result<ObjectId> {
    let mut entries = dir.files;
    for (name, subdir) in dir.dirs {
        entries.push(TreeEntry {
            name,
            kind: EntryKind::Tree,
            id: write_dir(store, subdir)?,
        });
    }
    let tree = Tree::new(entries).map_err(|err| Error::Damaged(err.to_string()))?;
    Ok(store.write(&tree)?)
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::symlink;

    use super::*;
    use crate::repo::Repo;

    fn write(root: &Path, path: &str, contents: &str) {
        let path = root.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, contents).unwrap();
    }

    /// The state a full scan from `previous` leaves.
    fn rescan(repo: &Repo, previous: State) -> State {
        let scan = scan(repo.store(), repo.root(), previous).unwrap();
        State {
            commit_id: ObjectId::ROOT,
            tree_id: scan.tree_id,
            snapshot_time_ns: scan.time_ns,
            files: scan.files,
        }
    }

    fn scope(paths: &[&str]) -> Scope {
        Scope::new(paths.iter().map(|path| path.as_bytes().to_vec())).unwrap()
    }

    /// A partial scan of exactly the changed paths finds what a full scan
    /// finds.
    #[test]
    fn a_scan_of_the_changed_paths_matches_a_full_scan() {
        let dir = tempfile::tempdir().unwrap();
        let repo = Repo::init(dir.path(), None).unwrap();
        let root = dir.path();
        write(root, "keep.txt", "keep");
        write(root, "edit.txt", "before");
        write(root, "gone.txt", "gone");
        write(root, "old/a.txt", "a");
        write(root, "old/deep/b.txt", "b");
        write(root, "tracked/ignored.log", "tracked before the rule");
        // The log file was tracked before the rule that ignores it.
        let previous = rescan(&repo, State::new(ObjectId::ROOT, ObjectId::ROOT));
        write(root, ".gitignore", "*.log\n");
        let previous = rescan(&repo, previous);

        write(root, "edit.txt", "after, and longer");
        fs::remove_file(root.join("gone.txt")).unwrap();
        fs::rename(root.join("old"), root.join("new")).unwrap();
        write(root, "fresh/dir/c.txt", "c");
        write(root, "fresh/skip.log", "ignored");
        symlink("keep.txt", root.join("link")).unwrap();
        write(root, "tracked/ignored.log", "tracked, and edited");

        let full = scan(repo.store(), root, previous.clone()).unwrap();
        let partial = scan_scope(
            repo.store(),
            root,
            previous,
            scope(&[
                "edit.txt",
                "gone.txt",
                "old",
                "new",
                "fresh",
                "link",
                "tracked/ignored.log",
            ]),
        )
        .unwrap();
        assert_eq!(partial.files, full.files);
        assert_eq!(partial.tree_id, full.tree_id);
        assert!(partial.files.contains_key(b"new/deep/b.txt".as_slice()));
        assert!(!partial.files.contains_key(b"fresh/skip.log".as_slice()));
        assert!(
            partial
                .files
                .contains_key(b"tracked/ignored.log".as_slice())
        );
    }

    #[test]
    fn a_partial_scan_trusts_that_nothing_else_changed() {
        let dir = tempfile::tempdir().unwrap();
        let repo = Repo::init(dir.path(), None).unwrap();
        let root = dir.path();
        write(root, "a.txt", "a");
        write(root, "b.txt", "b");
        let previous = rescan(&repo, State::new(ObjectId::ROOT, ObjectId::ROOT));
        write(root, "a.txt", "a, edited");
        write(root, "b.txt", "b, edited");
        let partial = scan_scope(repo.store(), root, previous.clone(), scope(&["a.txt"])).unwrap();
        assert_ne!(
            partial.files[b"a.txt".as_slice()],
            previous.files[b"a.txt".as_slice()]
        );
        assert_eq!(
            partial.files[b"b.txt".as_slice()],
            previous.files[b"b.txt".as_slice()]
        );
    }

    #[test]
    fn an_edit_through_one_hard_link_is_seen_through_the_others() {
        let dir = tempfile::tempdir().unwrap();
        let repo = Repo::init(dir.path(), None).unwrap();
        let root = repo.root().to_owned();
        write(&root, "a.txt", "shared");
        fs::hard_link(root.join("a.txt"), root.join("b.txt")).unwrap();
        let previous = rescan(&repo, State::new(ObjectId::ROOT, ObjectId::ROOT));
        write(&root, "a.txt", "shared, edited");
        let partial = scan_scope(repo.store(), &root, previous, scope(&["a.txt"])).unwrap();
        assert_eq!(
            partial.files[b"a.txt".as_slice()].id,
            partial.files[b"b.txt".as_slice()].id
        );
        assert_eq!(
            partial.tree_id,
            rescan(&repo, State::new(ObjectId::ROOT, ObjectId::ROOT)).tree_id
        );
    }

    #[test]
    fn an_edit_through_a_hard_link_since_removed_or_ignored_is_still_seen() {
        let dir = tempfile::tempdir().unwrap();
        let repo = Repo::init(dir.path(), None).unwrap();
        let root = repo.root().to_owned();
        write(&root, ".gitignore", "*.log\n");
        write(&root, "c.txt", "shared");
        fs::hard_link(root.join("c.txt"), root.join("d.txt")).unwrap();
        write(&root, "e.txt", "also shared");
        fs::hard_link(root.join("e.txt"), root.join("hidden.log")).unwrap();
        let previous = rescan(&repo, State::new(ObjectId::ROOT, ObjectId::ROOT));

        write(&root, "c.txt", "shared, edited");
        fs::remove_file(root.join("c.txt")).unwrap();
        write(&root, "hidden.log", "also shared, edited");
        let partial = scan_scope(
            repo.store(),
            &root,
            previous,
            scope(&["c.txt", "hidden.log"]),
        )
        .unwrap();
        let full = rescan(&repo, State::new(ObjectId::ROOT, ObjectId::ROOT));
        assert_eq!(partial.tree_id, full.tree_id);
    }

    #[test]
    fn ignore_files_and_the_root_need_a_full_scan() {
        let paths = |paths: &[&str]| {
            Scope::new(paths.iter().map(|path| path.as_bytes().to_vec())).is_none()
        };
        assert!(paths(&["src/.gitignore"]));
        assert!(paths(&[".butterignore"]));
        assert!(paths(&[""]));
        assert!(!paths(&["src/main.rs", "src/gitignore"]));
    }
}
