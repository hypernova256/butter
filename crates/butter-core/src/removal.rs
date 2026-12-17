//! Removing file contents that only timelines refer to.
//!
//! Edit events refer to the trees before and after each edit, so a file an
//! agent created and deleted mid-turn, such as one holding a secret, stays
//! in the object store. A reviewer can remove such a file's contents. The
//! trees stay, so the timeline still shows the file's name, and a signed
//! record in `.butter/removed/<object ID>` says who removed it.
//!
//! The record only explains an absence: an object that's present is always
//! used. `butter verify` reports a missing file's contents as damage unless
//! a trusted reviewer's record covers them.
//!
//! Only contents no visible commit reaches can be removed. Removing holds
//! the operation lock while it checks and deletes, and every operation
//! checks, under the same lock, that the contents it reused from the store
//! weren't removed meanwhile.

use std::collections::HashSet;
use std::fs;
use std::path::PathBuf;

use butter_store::{ChangeId, Commit, EntryKind, EventKind, ObjectId, StoreError, Tree};

use crate::error::{Error, Result, io_error};
use crate::redaction::reviewer_name;
use crate::repo::Repo;
use crate::review::{read_signed_file, split_signed, trusted_reviewers, verify_signature};
use crate::timeline;

pub const NAMESPACE: &str = "butter-remove";

const HEADER: &str = "butter removal v1";

const REMOVED_DIR: &str = "removed";

/// A reviewer's statement removing a file's contents from the store.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Removal {
    pub object: ObjectId,
    pub reviewer_name: String,
    /// Milliseconds since the Unix epoch.
    pub time: i64,
}

impl Removal {
    pub fn encode(&self) -> String {
        format!(
            "{HEADER}\nobject {}\nreviewer {}\ntime {}\n",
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
            object: ObjectId::from_hex(field("object")?)?,
            reviewer_name: field("reviewer")?.to_owned(),
            time: field("time")?.parse().ok()?,
        };
        (removal.encode() == text).then_some(removal)
    }
}

/// Who removed an object, from a record whose signature checked out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Removed {
    pub reviewer: String,
    pub time: i64,
}

fn removed_dir(repo: &Repo) -> PathBuf {
    repo.repo_dir().join(REMOVED_DIR)
}

fn record_path(repo: &Repo, id: &ObjectId) -> PathBuf {
    removed_dir(repo).join(id.to_hex())
}

/// The objects with a removal record, valid or not.
fn recorded(repo: &Repo) -> HashSet<ObjectId> {
    let Ok(entries) = fs::read_dir(removed_dir(repo)) else {
        return HashSet::new();
    };
    entries
        .filter_map(|entry| entry.ok())
        .filter_map(|entry| ObjectId::from_hex(entry.file_name().to_str()?))
        .collect()
}

/// The removal of `id`, if a trusted reviewer signed one.
pub fn removed(repo: &Repo, id: &ObjectId) -> Result<Option<Removed>> {
    let Some(file) = read_signed_file(&record_path(repo, id)) else {
        return Ok(None);
    };
    let Some((text, signature)) = split_signed(&file) else {
        return Ok(None);
    };
    let Some(removal) = Removal::decode(text).filter(|removal| removal.object == *id) else {
        return Ok(None);
    };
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
    let recorded = recorded(repo);
    if recorded.is_empty() {
        return Ok(());
    }
    let lost = reused
        .iter()
        .any(|id| recorded.contains(id) && !repo.store().contains(id));
    if lost {
        return Err(Error::RemovedWhileRunning);
    }
    Ok(())
}

/// Fails if checking out `tree` would need contents a reviewer removed, so
/// an operation never moves a workspace to files it can't write.
pub(crate) fn check_tree(repo: &Repo, tree: &ObjectId) -> Result<()> {
    let recorded = recorded(repo);
    if recorded.is_empty() {
        return Ok(());
    }
    let mut seen = HashSet::new();
    let mut pending = vec![*tree];
    while let Some(tree_id) = pending.pop() {
        if !seen.insert(tree_id) {
            continue;
        }
        let tree: Tree = repo.store().read(&tree_id)?;
        for entry in tree.entries() {
            if entry.kind == EntryKind::Tree {
                pending.push(entry.id);
            } else if recorded.contains(&entry.id) && !repo.store().contains(&entry.id) {
                return Err(explain(repo, StoreError::NotFound(entry.id).into()));
            }
        }
    }
    Ok(())
}

/// Whether a commit the current view shows, or one of its ancestors,
/// has `id` in its files.
fn visible(repo: &Repo, id: &ObjectId) -> Result<bool> {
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
            if entry.id == *id {
                return Ok(true);
            }
            if entry.kind == EntryKind::Tree {
                pending_trees.push(entry.id);
            }
        }
    }
    Ok(false)
}

/// What removing a file's contents would remove, for a reviewer to sign.
#[derive(Debug, Clone)]
pub struct Plan {
    pub removal: Removal,
    /// The file's path in the event's trees.
    pub path: Vec<u8>,
    /// The edit events in the change's timeline whose trees hold these
    /// contents, by position.
    pub events: Vec<u64>,
    /// Tool calls near those events, by position, which may hold the same
    /// text, such as a call that wrote the file.
    pub tool_calls: Vec<u64>,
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
    if !repo.store().contains(&object) {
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
    if visible(repo, &object)? {
        return Err(Error::Review(format!(
            "{shown} in event #{index} is in a visible commit, so it can't be removed; \
             only contents just the timeline refers to can be"
        )));
    }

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
            object,
            reviewer_name: reviewer_name(repo)?,
            time: repo.signature().timestamp.millis,
        },
        path: path.to_vec(),
        events: holding,
        tool_calls,
    })
}

fn tree_holds(repo: &Repo, tree: &ObjectId, path: &[u8], object: &ObjectId) -> Result<bool> {
    let entry = crate::tree::lookup(repo.store(), tree, path)?;
    Ok(entry.is_some_and(|entry| entry.id == *object))
}

/// Checks the signature over `removal`, records it, and deletes the
/// contents, unless a visible commit has come to hold them. Returns the
/// reviewer's name.
pub fn remove(repo: &mut Repo, removal: &Removal, signature: &str) -> Result<String> {
    let text = removal.encode();
    let (reviewers, _) = trusted_reviewers(repo)?;
    let reviewer = verify_signature(NAMESPACE, &text, signature, &reviewers)
        .map_err(|why| Error::Review(format!("the signature {why}")))?;

    // Held while checking and deleting: an operation that makes the
    // contents visible either comes first, and the check sees it, or comes
    // after, and sees the record.
    let _lock = repo.lock_operations()?;
    repo.reload()?;
    let dir = removed_dir(repo);
    crate::repo::create_private_dir_all(&dir)?;
    let path = record_path(repo, &removal.object);
    let context = || format!("writing {}", path.display());
    let file = format!("{text}{}\n", signature.trim_end());
    butter_store::durable::write_atomic(&path, file.as_bytes()).map_err(io_error(context()))?;
    butter_store::durable::sync_dir(&dir).map_err(io_error(context()))?;
    if visible(repo, &removal.object)? {
        let _ = fs::remove_file(&path);
        return Err(Error::Review(
            "a visible commit now holds these contents, so they can't be removed".to_owned(),
        ));
    }
    repo.store().remove(&removal.object)?;
    Ok(reviewer.name)
}

/// The largest file contents scanned for secrets.
const MAX_SCANNED_LEN: usize = 1 << 20;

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
    /// How many leftover files were too large to scan.
    pub too_large: usize,
}

/// Scans the files the edits in `events`, a change's timeline, from
/// position `first` on, added or changed that `tree`, the change's files
/// now, doesn't have at the same path. Only the timeline refers to those,
/// and they're never pushed or reviewed with the commit, so a secret in one
/// would go unseen.
pub fn scan_leftovers(
    repo: &Repo,
    events: &[butter_store::Event],
    first: usize,
    tree: &ObjectId,
) -> Result<Scan> {
    let mut scan = Scan::default();
    let mut seen = HashSet::new();
    for (position, event) in events.iter().enumerate().skip(first) {
        let EventKind::Edit { before, after } = &event.kind else {
            continue;
        };
        for change in crate::diff::diff_trees(repo.store(), before, after)? {
            let Some(entry) = change.after else {
                continue;
            };
            if !seen.insert(entry.id) || !repo.store().contains(&entry.id) {
                continue;
            }
            let kept = crate::tree::lookup(repo.store(), tree, &change.path)?;
            if kept.is_some_and(|kept| kept.id == entry.id) {
                continue;
            }
            // Compressed contents are rarely larger than the original.
            if repo.store().stored_size(&entry.id)? > MAX_SCANNED_LEN as u64 {
                scan.too_large += 1;
                continue;
            }
            let contents = repo.read_blob(&entry.id)?;
            if contents.len() > MAX_SCANNED_LEN {
                scan.too_large += 1;
                continue;
            }
            let text = String::from_utf8_lossy(&contents);
            let mut rules: Vec<String> = repo
                .scanner()
                .scan(&text)
                .into_iter()
                .map(|finding| finding.rule)
                .collect();
            rules.sort();
            rules.dedup();
            if !rules.is_empty() {
                scan.leftovers.push(Leftover {
                    event: position as u64,
                    path: change.path,
                    object: entry.id,
                    rules,
                });
            }
        }
    }
    Ok(scan)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn statements_have_one_form() {
        let removal = Removal {
            object: ObjectId::from_bytes([0xab; 32]),
            reviewer_name: "Essam".to_owned(),
            time: 1_700_000_000_000,
        };
        let text = removal.encode();
        assert_eq!(
            text,
            format!(
                "butter removal v1\nobject {}\nreviewer Essam\ntime 1700000000000\n",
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
        crate::repo::create_private_dir_all(&removed_dir(&repo)).unwrap();
        fs::write(record_path(&repo, &blob), "record").unwrap();
        repo.store().remove(&blob).unwrap();

        let result = repo.transact("snapshot", None, |_| Ok(()));
        assert!(
            matches!(result, Err(Error::RemovedWhileRunning)),
            "{result:?}"
        );
        // The next try writes them again.
        repo.store().write_blob(b"secret").unwrap();
        repo.transact("snapshot", None, |_| Ok(())).unwrap();
        assert!(repo.store().contains(&blob));
    }
}
