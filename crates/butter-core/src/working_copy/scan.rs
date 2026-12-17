//! Turning the files on disk into a tree.

use std::collections::{BTreeMap, HashSet};
use std::fs::{self, Metadata};
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use butter_store::object::validate_name;
use butter_store::{EntryKind, ObjectId, Store, Tree, TreeEntry};
use ignore::{WalkBuilder, WalkState};
use rayon::prelude::*;

use super::state::FileState;
use crate::config::OVERRIDE_CONFIG_FILE;
use crate::error::{Error, Result, io_error};

/// Files modified this close to a scan may change again within the
/// filesystem's timestamp granularity, so the next scan rereads them.
const RACY_WINDOW_NS: i64 = 2_000_000_000;

/// Ignore files with `.gitignore` syntax that butter reads in addition to
/// `.gitignore`. Its rules take precedence where the two disagree.
pub const IGNORE_FILE: &str = ".butterignore";

/// Directories that are never part of the working copy, at any depth.
const METADATA_DIRS: [&str; 3] = [".butter", ".git", ".jj"];

pub struct Scan {
    pub tree_id: ObjectId,
    pub files: BTreeMap<Vec<u8>, FileState>,
    /// When the scan started, in nanoseconds since the epoch.
    pub time_ns: i64,
    /// Files and directories left out because their names can't be stored.
    pub skipped: Vec<PathBuf>,
}

struct Found {
    path: Vec<u8>,
    kind: EntryKind,
    size: u64,
    mtime_ns: i64,
    inode: u64,
}

/// Scans the working copy at `root`, storing any file that changed since
/// `previous`. Files tracked in `previous` stay tracked even if an ignore
/// rule now matches them.
pub fn scan(
    store: &Store,
    root: &Path,
    previous: &BTreeMap<Vec<u8>, FileState>,
    previous_time_ns: i64,
) -> Result<Scan> {
    let time_ns = now_ns();
    let (mut found, skipped) = walk(root)?;

    let seen: HashSet<&[u8]> = found.iter().map(|file| file.path.as_slice()).collect();
    let mut still_tracked = Vec::new();
    for path in previous
        .keys()
        .filter(|path| !seen.contains(path.as_slice()))
    {
        if !parents_are_directories(root, path)? {
            continue;
        }
        let full_path = root.join(std::ffi::OsStr::from_bytes(path));
        match fs::symlink_metadata(&full_path) {
            Ok(metadata) => {
                if let Some(file) = describe(path.clone(), &metadata) {
                    still_tracked.push(file);
                }
            }
            Err(err) if is_missing(&err) => {}
            Err(err) => return Err(io_error(format!("reading {}", full_path.display()))(err)),
        }
    }
    drop(seen);
    found.extend(still_tracked);

    let racy_after = previous_time_ns.saturating_sub(RACY_WINDOW_NS);
    let files: Vec<(Vec<u8>, FileState)> = found
        .into_par_iter()
        .map(|file| {
            if let Some(known) = previous.get(&file.path)
                && known.kind == file.kind
                && known.size == file.size
                && known.mtime_ns == file.mtime_ns
                && known.inode == file.inode
                && file.mtime_ns < racy_after
            {
                return Ok(Some((file.path, known.clone())));
            }
            let full_path = root.join(std::ffi::OsStr::from_bytes(&file.path));
            let Some(contents) = read_contents(&full_path, file.kind)? else {
                // Deleted since the walk found it.
                return Ok(None);
            };
            let id = store.write_blob(&contents)?;
            let state = FileState {
                kind: file.kind,
                size: file.size,
                mtime_ns: file.mtime_ns,
                inode: file.inode,
                id,
            };
            Ok(Some((file.path, state)))
        })
        .filter_map(Result::transpose)
        .collect::<Result<_>>()?;
    let files: BTreeMap<Vec<u8>, FileState> = files.into_iter().collect();

    let tree_id = write_tree(store, &files)?;
    Ok(Scan {
        tree_id,
        files,
        time_ns,
        skipped,
    })
}

/// Whether every directory above `path` is a real directory rather than a
/// symlink, so reading `path` can't reach outside the working copy.
fn parents_are_directories(root: &Path, path: &[u8]) -> Result<bool> {
    let mut dir = root.to_path_buf();
    let components: Vec<&[u8]> = path.split(|&byte| byte == b'/').collect();
    for component in &components[..components.len() - 1] {
        dir.push(std::ffi::OsStr::from_bytes(component));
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
        inode: metadata.ino(),
    })
}

fn read_contents(path: &Path, kind: EntryKind) -> Result<Option<Vec<u8>>> {
    let result = match kind {
        EntryKind::Symlink => {
            fs::read_link(path).map(|target| target.as_os_str().as_bytes().to_vec())
        }
        _ => fs::read(path),
    };
    match result {
        Ok(contents) => Ok(Some(contents)),
        Err(err) if is_missing(&err) => Ok(None),
        Err(err) => Err(io_error(format!("reading {}", path.display()))(err)),
    }
}

fn walk(root: &Path) -> Result<(Vec<Found>, Vec<PathBuf>)> {
    let found = Mutex::new(Vec::new());
    // The entry filter must be 'static, so it shares this through an Arc.
    let skipped = Arc::new(Mutex::new(Vec::new()));
    let first_error = Mutex::new(None);

    let skipped_by_filter = Arc::clone(&skipped);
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
            if METADATA_DIRS
                .iter()
                .any(|dir| name.as_bytes().eq_ignore_ascii_case(dir.as_bytes()))
            {
                return false;
            }
            if entry.depth() == 1 && name == OVERRIDE_CONFIG_FILE {
                return false;
            }
            if validate_name(name.as_bytes()).is_err() {
                skipped_by_filter
                    .lock()
                    .unwrap_or_else(|err| err.into_inner())
                    .push(entry.path().to_owned());
                return false;
            }
            true
        })
        .build_parallel();

    walker.run(|| {
        Box::new(|result| {
            let entry = match result {
                Ok(entry) => entry,
                Err(err) => {
                    first_error
                        .lock()
                        .unwrap_or_else(|err| err.into_inner())
                        .get_or_insert(err.to_string());
                    return WalkState::Quit;
                }
            };
            if entry.depth() == 0 {
                return WalkState::Continue;
            }
            let relative = entry
                .path()
                .strip_prefix(root)
                .expect("walked paths are inside the root");
            let metadata = match entry.metadata() {
                Ok(metadata) => metadata,
                Err(err) => {
                    let io_err = err.into_io_error();
                    if io_err.as_ref().is_some_and(is_missing) {
                        return WalkState::Continue;
                    }
                    first_error
                        .lock()
                        .unwrap_or_else(|err| err.into_inner())
                        .get_or_insert(format!("reading {}", entry.path().display()));
                    return WalkState::Quit;
                }
            };
            if let Some(file) = describe(relative.as_os_str().as_bytes().to_vec(), &metadata) {
                found
                    .lock()
                    .unwrap_or_else(|err| err.into_inner())
                    .push(file);
            }
            WalkState::Continue
        })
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
