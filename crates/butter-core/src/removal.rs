//! Removing file contents that only timelines refer to.
//!
//! Edit events refer to the trees before and after each edit, so a file an
//! agent created and deleted mid-turn, such as one holding a secret, stays
//! in the object store. A reviewer can remove such a file's contents. The
//! trees stay, so the timeline still shows the file's name, and a signed
//! record in `.butter/removed/<object ID>` says who removed it.
//!
//! The record only explains an absence: an object that's present is always
//! used. `butter verify` reports missing file contents as damage unless a
//! trusted reviewer's record covers them and no visible commit holds them.
//!
//! Only contents no visible commit reaches can be removed. Removing holds
//! the operation lock while it checks and deletes, and every operation
//! checks, under the same lock, that the contents it reused from the store
//! weren't removed meanwhile.

use std::collections::HashSet;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use butter_store::object::ObjectKind;
use butter_store::{
    ChangeId, Commit, EntryKind, Event, EventKind, ObjectId, Store, StoreError, Tree,
};

use crate::error::{Error, Result, io_error};
use crate::redaction::reviewer_name;
use crate::repo::Repo;
use crate::review::{read_signed_file, split_signed, trusted_reviewers, verify_signature};
use crate::timeline;

pub const NAMESPACE: &str = "butter-remove";

const HEADER: &str = "butter removal v1";

const REMOVED_DIR: &str = "removed";

/// The largest file contents scanned for secrets.
pub const MAX_SCANNED_LEN: u64 = 1 << 20;

/// A reviewer's statement removing a file's contents from one repository's
/// store.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Removal {
    /// The repository's ID, so a record can't be copied into another.
    pub repository: String,
    pub object: ObjectId,
    pub reviewer_name: String,
    /// Milliseconds since the Unix epoch.
    pub time: i64,
}

impl Removal {
    pub fn encode(&self) -> String {
        format!(
            "{HEADER}\nrepository {}\nobject {}\nreviewer {}\ntime {}\n",
            self.repository,
            self.object.to_hex(),
            self.reviewer_name,
            self.time
        )
    }

    fn decode(text: &str) -> Option<Removal> {
        let mut lines = text.strip_suffix('\n')?.split('\n');
        if lines.next()? != HEADER {
            return None;
        }
        let mut field = |key: &str| lines.next()?.strip_prefix(key)?.strip_prefix(' ');
        let removal = Removal {
            repository: field("repository")?.to_owned(),
            object: ObjectId::from_hex(field("object")?)?,
            reviewer_name: field("reviewer")?.to_owned(),
            time: field("time")?.parse().ok()?,
        };
        if lines.next().is_some() {
            return None;
        }
        (removal.encode() == text).then_some(removal)
    }
}

/// Who removed an object, from a record whose signature checked out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Removed {
    pub reviewer: String,
    pub time: i64,
}

fn removed_dir(repo_dir: &Path) -> PathBuf {
    repo_dir.join(REMOVED_DIR)
}

fn record_path(repo_dir: &Path, id: &ObjectId) -> PathBuf {
    removed_dir(repo_dir).join(id.to_hex())
}

/// The objects with a removal record, valid or not.
fn recorded(repo_dir: &Path) -> Result<HashSet<ObjectId>> {
    let dir = removed_dir(repo_dir);
    let entries = match fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(HashSet::new()),
        Err(err) => return Err(io_error(format!("reading {}", dir.display()))(err)),
    };
    let mut ids = HashSet::new();
    for entry in entries {
        let entry = entry.map_err(io_error(format!("reading {}", dir.display())))?;
        if let Some(id) = entry.file_name().to_str().and_then(ObjectId::from_hex) {
            ids.insert(id);
        }
    }
    Ok(ids)
}

/// The removal of `id`, if a trusted reviewer signed one for this
/// repository.
pub fn removed(repo: &Repo, id: &ObjectId) -> Result<Option<Removed>> {
    let Some(file) = read_signed_file(&record_path(repo.repo_dir(), id)) else {
        return Ok(None);
    };
    let Some((text, signature)) = split_signed(&file) else {
        return Ok(None);
    };
    let Some(removal) = Removal::decode(text) else {
        return Ok(None);
    };
    if removal.object != *id || removal.repository != repo.repo_id()? {
        return Ok(None);
    }
    let (reviewers, _) = trusted_reviewers(repo)?;
    let verified = verify_signature(NAMESPACE, text, signature, &reviewers).is_ok();
    Ok(verified.then_some(Removed {
        reviewer: removal.reviewer_name,
        time: removal.time,
    }))
}

/// Says who removed a file's contents, for an error about reading them
/// that a removal explains. Other errors are returned as they are.
pub fn explain(repo: &Repo, error: Error) -> Error {
    let Error::Store(StoreError::NotFound(id)) = &error else {
        return error;
    };
    match removed(repo, id) {
        Ok(Some(removed)) => Error::Removed {
            object: *id,
            reviewer: removed.reviewer,
        },
        _ => error,
    }
}

/// Fails if a removal deleted any of `reused`, contents a command found
/// already stored and so didn't write. Called under the operation lock, so
/// no removal can start until the operation is recorded.
pub(crate) fn check_reused(repo: &Repo, reused: &[ObjectId]) -> Result<()> {
    if reused.is_empty() {
        return Ok(());
    }
    let recorded = recorded(repo.repo_dir())?;
    let lost = reused
        .iter()
        .any(|id| recorded.contains(id) && !repo.store().contains(id));
    if lost {
        return Err(Error::RemovedWhileRunning);
    }
    Ok(())
}

/// Fails if checking out any of `trees` would need contents that were
/// removed, so an operation never moves a workspace to files it can't
/// write. Call it under the operation lock, so no removal comes between the
/// check and the operation; the error is [`explain`]ed after.
pub(crate) fn check_trees(repo_dir: &Path, trees: &[ObjectId]) -> Result<()> {
    let recorded = recorded(repo_dir)?;
    if recorded.is_empty() {
        return Ok(());
    }
    let store = Store::open(&repo_dir.join("store"));
    let mut seen = HashSet::new();
    let mut pending = trees.to_vec();
    while let Some(tree_id) = pending.pop() {
        if !seen.insert(tree_id) {
            continue;
        }
        let tree: Tree = store.read(&tree_id)?;
        for entry in tree.entries() {
            if entry.kind == EntryKind::Tree {
                pending.push(entry.id);
            } else if recorded.contains(&entry.id) && !store.contains(&entry.id) {
                return Err(StoreError::NotFound(entry.id).into());
            }
        }
    }
    Ok(())
}

/// Whether a commit the current view shows, or one of its ancestors,
/// has `id` in its files.
pub(crate) fn visible(repo: &Repo, id: &ObjectId) -> Result<bool> {
    Ok(!visible_among(repo, &HashSet::from([*id]))?.is_empty())
}

/// Which of `ids` a commit the current view shows, or one of its
/// ancestors, has in its files, in one walk.
pub(crate) fn visible_among(repo: &Repo, ids: &HashSet<ObjectId>) -> Result<HashSet<ObjectId>> {
    let mut found = HashSet::new();
    if ids.is_empty() {
        return Ok(found);
    }
    let view = repo.view();
    let mut pending_commits: Vec<ObjectId> = view
        .heads
        .iter()
        .chain(view.workspaces.values().map(|workspace| &workspace.commit))
        .chain(view.bookmarks.values())
        .chain(
            view.remote_bookmarks
                .values()
                .flat_map(|marks| marks.values()),
        )
        .copied()
        .collect();
    let mut seen = HashSet::new();
    let mut pending_trees = Vec::new();
    while let Some(commit_id) = pending_commits.pop() {
        if commit_id == ObjectId::ROOT || !seen.insert(commit_id) {
            continue;
        }
        let commit: Commit = repo.store().read(&commit_id)?;
        pending_commits.extend(commit.parents);
        pending_trees.push(commit.tree);
    }
    while let Some(tree_id) = pending_trees.pop() {
        if !seen.insert(tree_id) {
            continue;
        }
        let tree: Tree = repo.store().read(&tree_id)?;
        for entry in tree.entries() {
            if ids.contains(&entry.id) {
                found.insert(entry.id);
                if found.len() == ids.len() {
                    return Ok(found);
                }
            }
            if entry.kind == EntryKind::Tree {
                pending_trees.push(entry.id);
            }
        }
    }
    Ok(found)
}

/// What removing a file's contents would remove, for a reviewer to check
/// and sign.
#[derive(Debug, Clone)]
pub struct Plan {
    /// What's signed. Read-only, since removing trusts the plan's checks.
    removal: Removal,
    /// The file's path in the event's trees.
    pub path: Vec<u8>,
    /// The contents' size in bytes, if they're at most
    /// [`MAX_SCANNED_LEN`] and readable.
    pub size: Option<u64>,
    /// The scanner rules that match the contents, if they were scanned.
    pub rules: Vec<String>,
    /// The edit events in the change's timeline whose trees hold these
    /// contents at the path, by position.
    pub events: Vec<u64>,
    /// Tool calls near those events, by position, which may hold the same
    /// text, such as a call that wrote the file.
    pub tool_calls: Vec<u64>,
    /// The operation the visibility check saw, so removing can skip it if
    /// nothing has happened since.
    checked_at: ObjectId,
}

impl Plan {
    /// The statement a reviewer signs.
    pub fn removal(&self) -> &Removal {
        &self.removal
    }
}

/// A removal, by you, now, of the contents `path` had in edit event `index`
/// of `change`'s timeline: after the edit, or before it if the edit deleted
/// the file.
pub fn plan(repo: &Repo, change: &ChangeId, index: u64, path: &[u8]) -> Result<Plan> {
    let events = timeline::events(repo, change)?;
    let event = usize::try_from(index)
        .ok()
        .and_then(|index| events.get(index))
        .ok_or_else(|| Error::Review(format!("there's no event #{index}")))?;
    let EventKind::Edit { before, after } = &event.kind else {
        return Err(Error::Review(format!("event #{index} isn't an edit")));
    };
    let shown = String::from_utf8_lossy(path).into_owned();
    let entry = match crate::tree::lookup(repo.store(), after, path)? {
        Some(entry) => entry,
        None => crate::tree::lookup(repo.store(), before, path)?
            .ok_or_else(|| Error::Review(format!("event #{index} has no file {shown}")))?,
    };
    let object = entry.id;
    match repo.store().kind(&object) {
        Ok(ObjectKind::Blob) => {}
        Ok(_) => {
            return Err(Error::Review(format!(
                "{shown} in event #{index} doesn't name file contents; the timeline may be damaged"
            )));
        }
        Err(StoreError::NotFound(_)) => {
            return Err(match removed(repo, &object)? {
                Some(removed) => Error::Review(format!(
                    "{shown} in event #{index} was already removed by {}",
                    removed.reviewer
                )),
                None => Error::Review(format!(
                    "{shown} in event #{index} is already missing from the store"
                )),
            });
        }
        Err(err) => return Err(err.into()),
    }
    if visible(repo, &object)? {
        return Err(Error::Review(format!(
            "{shown} in event #{index} is in a visible commit, so it can't be removed; \
             only contents just the timeline refers to can be"
        )));
    }
    // Damaged contents can still be removed, just not scanned.
    let contents = repo
        .store()
        .read_blob_at_most(&object, MAX_SCANNED_LEN)
        .ok()
        .flatten();
    let size = contents.as_ref().map(|contents| contents.len() as u64);
    let rules = contents
        .map(|contents| rules_matching(repo, &contents))
        .unwrap_or_default();

    let mut holding = Vec::new();
    for (position, event) in events.iter().enumerate() {
        if let EventKind::Edit { before, after } = &event.kind {
            let mut trees = [before, after].into_iter();
            if trees.any(|tree| tree_holds(repo, tree, path, &object).unwrap_or(false)) {
                holding.push(position as u64);
            }
        }
    }
    // From the edit before the contents appeared to the last one holding
    // them, which covers the call that wrote them.
    let first = holding.first().copied().unwrap_or(index) as usize;
    let last = holding.last().copied().unwrap_or(index) as usize;
    let start = events[..first]
        .iter()
        .rposition(|event| matches!(event.kind, EventKind::Edit { .. }))
        .map_or(0, |edit| edit + 1);
    let tool_calls = (start..=last)
        .filter(|&position| matches!(events[position].kind, EventKind::ToolCall { .. }))
        .map(|position| position as u64)
        .collect();

    Ok(Plan {
        removal: Removal {
            repository: repo.repo_id()?,
            object,
            reviewer_name: reviewer_name(repo)?,
            time: repo.signature().timestamp.millis,
        },
        path: path.to_vec(),
        size,
        rules,
        events: holding,
        tool_calls,
        checked_at: repo.op_id(),
    })
}

fn tree_holds(repo: &Repo, tree: &ObjectId, path: &[u8], object: &ObjectId) -> Result<bool> {
    let entry = crate::tree::lookup(repo.store(), tree, path)?;
    Ok(entry.is_some_and(|entry| entry.id == *object))
}

fn rules_matching(repo: &Repo, contents: &[u8]) -> Vec<String> {
    rules_in(repo.scanner(), contents)
}

fn rules_in(scanner: &butter_scan::Scanner, contents: &[u8]) -> Vec<String> {
    let text = String::from_utf8_lossy(contents);
    let mut rules: Vec<String> = scanner
        .scan(&text)
        .into_iter()
        .map(|finding| finding.rule)
        .collect();
    rules.sort();
    rules.dedup();
    rules
}

/// Checks the signature over `plan`'s removal, records it, and deletes the
/// contents, unless a visible commit has come to hold them. Returns the
/// reviewer's name.
pub fn remove(repo: &mut Repo, plan: &Plan, signature: &str) -> Result<String> {
    let removal = &plan.removal;
    let text = removal.encode();
    if removal.repository != repo.repo_id()? {
        return Err(Error::Review(
            "the removal is for another repository".to_owned(),
        ));
    }
    let (reviewers, _) = trusted_reviewers(repo)?;
    let reviewer = verify_signature(NAMESPACE, &text, signature, &reviewers)
        .map_err(|why| Error::Review(format!("the signature {why}")))?;

    // Held while checking and deleting: an operation that makes the
    // contents visible either comes first, and the check sees it, or comes
    // after, and sees the record. The check is the plan's, unless an
    // operation happened since.
    let _lock = repo.lock_operations()?;
    repo.reload()?;
    if repo.op_id() != plan.checked_at && visible(repo, &removal.object)? {
        return Err(Error::Review(
            "a visible commit now holds these contents, so they can't be removed".to_owned(),
        ));
    }
    match repo.store().kind(&removal.object)? {
        ObjectKind::Blob => {}
        _ => return Err(Error::Review("that isn't file contents".to_owned())),
    }

    let dir = removed_dir(repo.repo_dir());
    let context = || format!("writing {}", dir.display());
    if !dir.exists() {
        crate::repo::create_private_dir_all(&dir)?;
        butter_store::durable::sync_dir(repo.repo_dir()).map_err(io_error(context()))?;
    }
    let path = record_path(repo.repo_dir(), &removal.object);
    let file = format!("{text}{}\n", signature.trim_end());
    butter_store::durable::write_atomic(&path, file.as_bytes()).map_err(io_error(context()))?;
    butter_store::durable::sync_dir(&dir).map_err(io_error(context()))?;
    repo.store().remove_blob(&removal.object)?;
    Ok(reviewer.name)
}

/// File contents an edit event left that the change's commit doesn't have,
/// in which the scanner found what may be a secret.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Leftover {
    /// The first edit event that has them.
    pub event: u64,
    pub path: Vec<u8>,
    pub object: ObjectId,
    /// The rules that matched.
    pub rules: Vec<String>,
}

/// What scanning a timeline's leftover files found.
#[derive(Debug, Default)]
pub struct Scan {
    pub leftovers: Vec<Leftover>,
    /// How many leftover files were too large to scan, or couldn't be read.
    pub unscanned: usize,
}

/// Scans the files the edits in `events`, a change's timeline, added or
/// changed that `tree`, the change's files now, doesn't have anywhere. Only
/// the timeline refers to those, and they're never pushed or reviewed with
/// the commit, so a secret in one would go unseen.
pub fn scan_leftovers(repo: &Repo, events: &[Event], tree: &ObjectId) -> Result<Scan> {
    use rayon::prelude::*;

    let mut scan = Scan::default();
    let mut seen = HashSet::new();
    let mut kept: Option<HashSet<ObjectId>> = None;
    // The files to scan, in timeline order: the event, path, and contents.
    let mut candidates = Vec::new();
    for (position, event) in events.iter().enumerate() {
        let EventKind::Edit { before, after } = &event.kind else {
            continue;
        };
        let Ok(changes) = crate::diff::diff_trees(repo.store(), before, after) else {
            scan.unscanned += 1;
            continue;
        };
        for change in changes {
            let Some(entry) = change.after else {
                continue;
            };
            if !seen.insert(entry.id) || !repo.store().contains(&entry.id) {
                continue;
            }
            if kept.is_none() {
                let files = crate::tree::flatten(repo.store(), tree)?;
                kept = Some(files.values().map(|file| file.id).collect());
            }
            if kept.as_ref().is_some_and(|kept| kept.contains(&entry.id)) {
                continue;
            }
            candidates.push((position as u64, change.path, entry.id));
        }
    }

    // Reading and scanning is most of the cost, and each file is separate.
    // Files found to hold a secret before aren't scanned again.
    let scanner = repo.scanner();
    let mut cache = FindingsCache::load(repo, scanner);
    let results: Vec<Option<Vec<String>>> = candidates
        .par_iter()
        .map(|(_, _, id)| {
            if let Some(rules) = cache.found.get(id) {
                return Some(rules.clone());
            }
            match repo.store().read_blob_at_most(id, MAX_SCANNED_LEN) {
                Ok(Some(contents)) => Some(rules_in(scanner, &contents)),
                Ok(None) | Err(_) => None,
            }
        })
        .collect();
    for ((_, _, id), rules) in candidates.iter().zip(&results) {
        if let Some(rules) = rules.as_ref().filter(|rules| !rules.is_empty()) {
            cache.remember(*id, rules);
        }
    }
    cache.save();
    for ((event, path, object), rules) in candidates.into_iter().zip(results) {
        match rules {
            None => scan.unscanned += 1,
            Some(rules) if rules.is_empty() => {}
            Some(rules) => scan.leftovers.push(Leftover {
                event,
                path,
                object,
                rules,
            }),
        }
    }
    Ok(scan)
}

/// Where files found to hold a secret are remembered, per rule set.
const FINDINGS_DIR: &str = "leftover_findings";

/// The most files remembered, and the largest cache file read.
const MAX_REMEMBERED: usize = 10_000;
const MAX_FINDINGS_LEN: u64 = 4 << 20;

/// Files a scan with the same rules found secrets in, so they needn't be
/// read and scanned again. Only findings are kept, never that a file looked
/// clean: anyone who can write `.butter` can edit this, and an edit can then
/// only add a warning or cause a rescan, never hide a secret.
struct FindingsCache {
    path: PathBuf,
    found: std::collections::HashMap<ObjectId, Vec<String>>,
    changed: bool,
}

impl FindingsCache {
    fn load(repo: &Repo, scanner: &butter_scan::Scanner) -> FindingsCache {
        let name = blake3::Hash::from(scanner.fingerprint()).to_hex();
        let path = repo.repo_dir().join(FINDINGS_DIR).join(name.as_str());
        let mut found = std::collections::HashMap::new();
        let text = read_small_file(&path).unwrap_or_default();
        for line in text.lines().take(MAX_REMEMBERED) {
            let Some((id, rules)) = line.split_once(' ') else {
                continue;
            };
            let Some(id) = ObjectId::from_hex(id) else {
                continue;
            };
            let rules: Vec<String> = rules.split(',').map(str::to_owned).collect();
            if rules.iter().all(|rule| plain_rule_id(rule)) {
                found.insert(id, rules);
            }
        }
        FindingsCache {
            path,
            found,
            changed: false,
        }
    }

    fn remember(&mut self, id: ObjectId, rules: &[String]) {
        let plain = rules.iter().all(|rule| plain_rule_id(rule));
        if plain && self.found.len() < MAX_REMEMBERED && !self.found.contains_key(&id) {
            self.found.insert(id, rules.to_vec());
            self.changed = true;
        }
    }

    /// Saves what's new, best effort: a lost cache only costs a rescan.
    /// Caches for other rules are deleted, since nothing uses them again.
    fn save(&self) {
        if !self.changed {
            return;
        }
        let Some(dir) = self.path.parent() else {
            return;
        };
        if crate::repo::create_private_dir_all(dir).is_err() {
            return;
        }
        let mut lines: Vec<String> = self
            .found
            .iter()
            .map(|(id, rules)| format!("{} {}\n", id.to_hex(), rules.join(",")))
            .collect();
        lines.sort();
        if butter_store::durable::write_atomic(&self.path, lines.concat().as_bytes()).is_err() {
            return;
        }
        let Ok(others) = fs::read_dir(dir) else {
            return;
        };
        for other in others.flatten() {
            let name = other.file_name();
            let is_cache = name.to_str().is_some_and(|name| {
                name.len() == 64 && name.bytes().all(|b| b.is_ascii_hexdigit())
            });
            if is_cache && other.path() != self.path {
                let _ = fs::remove_file(other.path());
            }
        }
    }
}

/// Whether a rule ID can be kept in the cache as it is.
fn plain_rule_id(rule: &str) -> bool {
    !rule.is_empty()
        && rule.len() <= 128
        && rule
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
}

/// Reads a regular file of at most [`MAX_FINDINGS_LEN`] bytes, never
/// through a symlink.
fn read_small_file(path: &Path) -> Option<String> {
    use rustix::fs::{Mode, OFlags};
    use std::io::Read;

    let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
    let file = fs::File::from(rustix::fs::open(path, flags, Mode::empty()).ok()?);
    if !file.metadata().ok()?.is_file() {
        return None;
    }
    let mut text = String::new();
    file.take(MAX_FINDINGS_LEN).read_to_string(&mut text).ok()?;
    Some(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn removal() -> Removal {
        Removal {
            repository: "0123456789abcdef0123456789abcdef".to_owned(),
            object: ObjectId::from_bytes([0xab; 32]),
            reviewer_name: "Essam".to_owned(),
            time: 1_700_000_000_000,
        }
    }

    #[test]
    fn statements_have_one_form() {
        let removal = removal();
        let text = removal.encode();
        assert_eq!(
            text,
            format!(
                "butter removal v1\nrepository 0123456789abcdef0123456789abcdef\nobject {}\n\
                 reviewer Essam\ntime 1700000000000\n",
                "ab".repeat(32)
            )
        );
        assert_eq!(Removal::decode(&text), Some(removal));
        assert_eq!(Removal::decode(&text.replace("time 1", "time 01")), None);
        assert_eq!(Removal::decode(&text.replace("ab", "AB")), None);
        assert_eq!(Removal::decode(&format!("{text}extra\n")), None);
    }

    #[test]
    fn an_operation_fails_if_contents_it_reused_were_removed_meanwhile() {
        let dir = tempfile::tempdir().unwrap();
        let mut repo = Repo::init(dir.path(), None).unwrap();
        let blob = repo.store().write_blob(b"secret").unwrap();
        repo.store().flush().unwrap();
        repo.store().take_reused_blobs();

        // A snapshot finds the contents already stored, and so doesn't
        // write them...
        assert_eq!(repo.store().write_blob(b"secret").unwrap(), blob);
        // ...when a reviewer removes them, before its operation.
        crate::repo::create_private_dir_all(&removed_dir(repo.repo_dir())).unwrap();
        fs::write(record_path(repo.repo_dir(), &blob), "record").unwrap();
        repo.store().remove_blob(&blob).unwrap();

        let result = repo.transact("snapshot", None, |_| Ok(()));
        assert!(
            matches!(result, Err(Error::RemovedWhileRunning)),
            "{result:?}"
        );
        // The failed operation keeps checking until the contents are back.
        let again = repo.transact("snapshot", None, |_| Ok(()));
        assert!(
            matches!(again, Err(Error::RemovedWhileRunning)),
            "{again:?}"
        );
        repo.store().write_blob(b"secret").unwrap();
        repo.store().flush().unwrap();
        repo.transact("snapshot", None, |_| Ok(())).unwrap();
        assert!(repo.store().contains(&blob));
    }

    #[test]
    fn leftovers_come_in_timeline_order() {
        let dir = tempfile::tempdir().unwrap();
        let mut repo = Repo::init(dir.path(), None).unwrap();
        let token = ["ghp_8xZq2Lm4Rt7Vw1Ny5K", "b9Pc3Hd6Fj0Sg2Ue4A"].concat();
        // Each version holds a secret, and the last one is committed.
        for version in 0..40 {
            let text = format!("version {version}\nTOKEN={token}\n");
            fs::write(dir.path().join("secret.env"), text).unwrap();
            crate::working_copy::snapshot(&mut repo).unwrap();
        }
        let commit = repo
            .read_commit(&repo.working_copy_commit_id().unwrap())
            .unwrap();
        let events = timeline::events(&repo, &commit.change_id).unwrap();
        let scan = scan_leftovers(&repo, &events, &commit.tree).unwrap();
        assert_eq!(scan.leftovers.len(), 39);
        assert!(
            scan.leftovers
                .windows(2)
                .all(|pair| pair[0].event < pair[1].event)
        );
        assert_eq!(scan.unscanned, 0);
    }

    /// A change whose timeline left one file with a secret and one without.
    fn two_leftovers(dir: &Path) -> (Repo, Vec<Event>, ObjectId) {
        let mut repo = Repo::init(dir, None).unwrap();
        let token = ["ghp_8xZq2Lm4Rt7Vw1Ny5K", "b9Pc3Hd6Fj0Sg2Ue4A"].concat();
        fs::write(dir.join("secret.env"), format!("TOKEN={token}\n")).unwrap();
        fs::write(dir.join("plain.txt"), "nothing here\n").unwrap();
        crate::working_copy::snapshot(&mut repo).unwrap();
        fs::remove_file(dir.join("secret.env")).unwrap();
        fs::remove_file(dir.join("plain.txt")).unwrap();
        crate::working_copy::snapshot(&mut repo).unwrap();
        let commit = repo
            .read_commit(&repo.working_copy_commit_id().unwrap())
            .unwrap();
        let events = timeline::events(&repo, &commit.change_id).unwrap();
        (repo, events, commit.tree)
    }

    fn cache_files(repo: &Repo) -> Vec<PathBuf> {
        fs::read_dir(repo.repo_dir().join(FINDINGS_DIR))
            .map(|entries| entries.flatten().map(|entry| entry.path()).collect())
            .unwrap_or_default()
    }

    #[test]
    fn findings_are_remembered_and_clean_files_never_are() {
        let dir = tempfile::tempdir().unwrap();
        let (repo, events, tree) = two_leftovers(dir.path());
        let scan = scan_leftovers(&repo, &events, &tree).unwrap();
        assert_eq!(scan.leftovers.len(), 1);
        let secret = scan.leftovers[0].object;

        let files = cache_files(&repo);
        assert_eq!(files.len(), 1);
        let text = fs::read_to_string(&files[0]).unwrap();
        assert_eq!(text, format!("{} github-pat\n", secret.to_hex()));

        // The next scan takes the finding from the cache.
        fs::write(&files[0], format!("{} remembered-rule\n", secret.to_hex())).unwrap();
        let again = scan_leftovers(&repo, &events, &tree).unwrap();
        assert_eq!(again.leftovers[0].rules, ["remembered-rule"]);

        // Losing the cache only means scanning again.
        fs::remove_file(&files[0]).unwrap();
        let rescanned = scan_leftovers(&repo, &events, &tree).unwrap();
        assert_eq!(rescanned.leftovers, scan.leftovers);
    }

    #[test]
    fn a_cache_for_other_rules_is_ignored_and_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let (repo, events, tree) = two_leftovers(dir.path());
        let stale = repo.repo_dir().join(FINDINGS_DIR).join("ab".repeat(32));
        crate::repo::create_private_dir_all(stale.parent().unwrap()).unwrap();
        fs::write(&stale, "garbage\n").unwrap();
        let scan = scan_leftovers(&repo, &events, &tree).unwrap();
        assert_eq!(scan.leftovers.len(), 1);
        assert!(!stale.exists());
        assert_eq!(cache_files(&repo).len(), 1);
    }

    #[test]
    fn only_blobs_are_removed() {
        let dir = tempfile::tempdir().unwrap();
        let repo = Repo::init(dir.path(), None).unwrap();
        let op = repo.op_id();
        let result = repo.store().remove_blob(&op);
        assert!(
            matches!(result, Err(StoreError::WrongKind { .. })),
            "{result:?}"
        );
        assert!(repo.store().contains(&op));
    }
}
