//! Reading the operation log, and undoing and redoing operations.
//!
//! Undo and redo work per workspace: undo reverses the latest operation made
//! in the current workspace, leaving other workspaces' work alone. It
//! reverses the operation's change on top of the latest view rather than
//! restoring an old view wholesale.

use std::collections::HashSet;
use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

use butter_store::{ObjectId, Operation, Revert, View};

use crate::error::{Error, Result};
use crate::repo::{Repo, directory_claims_workspace};
use crate::working_copy;

/// The operation log, newest first, following each operation's first
/// parent.
pub fn log(repo: &Repo) -> Result<Vec<(ObjectId, Operation)>> {
    let mut operations = vec![(repo.op_id(), repo.operation().clone())];
    while let Some(parent) = operations.last().and_then(|(_, op)| op.parents.first()) {
        let parent = *parent;
        let operation: Operation = repo.store().read(&parent)?;
        operations.push((parent, operation));
    }
    Ok(operations)
}

/// Undoes the latest operation in this workspace that isn't undone yet, and
/// updates the files on disk. Returns the operation that was undone.
pub fn undo(repo: &mut Repo) -> Result<ObjectId> {
    let log = log(repo)?;
    let stacks = Stacks::replay(&log, repo.workspace_name());
    let target_id = *stacks.undoable.last().ok_or(Error::NothingToUndo)?;
    let target: Operation = repo.store().read(&target_id)?;
    let parent_id = *target.parents.first().ok_or(Error::NothingToUndo)?;
    let parent: Operation = repo.store().read(&parent_id)?;

    let before: View = repo.store().read(&parent.view)?;
    let after: View = repo.store().read(&target.view)?;
    let short_id = short(&target_id);
    let repo_dir = repo.repo_dir().to_owned();
    repo.transact(
        format!("undo operation {short_id}"),
        Some(Revert::Undo(target_id)),
        |current| reverse(current, &after, &before, &target_id, &repo_dir),
    )?;
    working_copy::update_files(repo)?;
    Ok(target_id)
}

/// Redoes the latest undo in this workspace, if nothing else has happened in
/// the workspace since. Returns the undo operation that was reversed.
pub fn redo(repo: &mut Repo) -> Result<ObjectId> {
    let log = log(repo)?;
    let stacks = Stacks::replay(&log, repo.workspace_name());
    let undo_id = *stacks.redoable.last().ok_or(Error::NothingToRedo)?;
    let undo: Operation = repo.store().read(&undo_id)?;
    let parent_id = *undo.parents.first().ok_or(Error::NothingToRedo)?;
    let parent: Operation = repo.store().read(&parent_id)?;

    let before: View = repo.store().read(&parent.view)?;
    let after: View = repo.store().read(&undo.view)?;
    let short_id = short(&undo_id);
    let repo_dir = repo.repo_dir().to_owned();
    repo.transact(
        format!("redo operation {short_id}"),
        Some(Revert::Redo(undo_id)),
        |current| reverse(current, &after, &before, &undo_id, &repo_dir),
    )?;
    working_copy::update_files(repo)?;
    Ok(undo_id)
}

/// What undo and redo can act on in one workspace, like an editor's undo
/// and redo stacks.
struct Stacks {
    /// Operations whose effect is in place, newest last. A redo counts, and
    /// undoing it undoes what it redid.
    undoable: Vec<ObjectId>,
    /// Undo operations that can be redone, newest last.
    redoable: Vec<ObjectId>,
}

impl Stacks {
    /// Replays the workspace's operations from `log`, which is newest first.
    fn replay(log: &[(ObjectId, Operation)], workspace: &str) -> Self {
        let mut stacks = Stacks {
            undoable: Vec::new(),
            redoable: Vec::new(),
        };
        let mine = log
            .iter()
            .rev()
            .filter(|(_, op)| op.workspace == workspace && !op.parents.is_empty())
            .filter(|(_, op)| op.description != crate::working_copy::KEEP_EDITS_OPERATION);
        for (id, operation) in mine {
            match operation.revert {
                None => {
                    stacks.undoable.push(*id);
                    // New work ends what can be redone.
                    stacks.redoable.clear();
                }
                Some(Revert::Undo(undone)) => {
                    remove_last(&mut stacks.undoable, &undone);
                    stacks.redoable.push(*id);
                }
                Some(Revert::Redo(undo)) => {
                    remove_last(&mut stacks.redoable, &undo);
                    stacks.undoable.push(*id);
                }
            }
        }
        stacks
    }
}

fn remove_last(ids: &mut Vec<ObjectId>, id: &ObjectId) {
    if let Some(index) = ids.iter().rposition(|candidate| candidate == id) {
        ids.remove(index);
    }
}

fn short(id: &ObjectId) -> String {
    id.to_hex().chars().take(8).collect()
}

/// Reverses the change from `before` to `after` in `current`. Fails if a
/// later operation changed a workspace this one changed, since reversing it
/// would throw that later work away.
fn reverse(
    current: &mut View,
    after: &View,
    before: &View,
    operation: &ObjectId,
    repo_dir: &Path,
) -> Result<()> {
    let conflict =
        |reason: String| Error::CantRevert(format!("operation {}: {reason}", short(operation)));

    let names: HashSet<&String> = after
        .workspaces
        .keys()
        .chain(before.workspaces.keys())
        .collect();
    for name in names {
        let was = before.workspaces.get(name);
        let became = after.workspaces.get(name);
        if was == became {
            continue;
        }
        if current.workspaces.get(name) != became {
            return Err(conflict(format!(
                "workspace {name} has changed since; undo its later operations first"
            )));
        }
        match was {
            Some(workspace) => {
                let root = Path::new(OsStr::from_bytes(&workspace.path));
                if !workspace.path.is_empty() && !directory_claims_workspace(root, repo_dir, name) {
                    return Err(conflict(format!(
                        "workspace {name}'s directory is gone or no longer belongs to it"
                    )));
                }
                current.workspaces.insert(name.clone(), workspace.clone());
            }
            None => {
                return Err(conflict(format!(
                    "it added workspace {name}; use `butter workspace forget {name}` instead"
                )));
            }
        }
    }

    // Bookmarks go back to where they were, unless one has moved since.
    revert_bookmarks(&mut current.bookmarks, &before.bookmarks, &after.bookmarks).map_err(
        |name| {
            conflict(format!(
                "bookmark {name} has moved since; move it back first"
            ))
        },
    )?;
    let remotes: HashSet<&String> = after
        .remote_bookmarks
        .keys()
        .chain(before.remote_bookmarks.keys())
        .collect();
    let empty = std::collections::BTreeMap::new();
    for remote in remotes {
        let mut marks = current.remote_bookmarks.remove(remote).unwrap_or_default();
        revert_bookmarks(
            &mut marks,
            before.remote_bookmarks.get(remote).unwrap_or(&empty),
            after.remote_bookmarks.get(remote).unwrap_or(&empty),
        )
        .map_err(|name| conflict(format!("{name}@{remote} has changed since; fetch again")))?;
        if !marks.is_empty() {
            current.remote_bookmarks.insert(remote.clone(), marks);
        }
    }

    for head in after.heads.difference(&before.heads) {
        current.heads.remove(head);
    }
    current
        .heads
        .extend(before.heads.difference(&after.heads).copied());
    // A restored working-copy commit may have stopped being reachable from
    // any head, such as when a later operation rewrote it. Keep it visible.
    let workspace_commits: Vec<ObjectId> =
        current.workspaces.values().map(|ws| ws.commit).collect();
    current.heads.extend(workspace_commits);
    Ok(())
}

/// Sets each bookmark that changed from `before` to `after` back to its
/// value in `before`, or returns the name of one that has changed since.
fn revert_bookmarks(
    current: &mut std::collections::BTreeMap<String, ObjectId>,
    before: &std::collections::BTreeMap<String, ObjectId>,
    after: &std::collections::BTreeMap<String, ObjectId>,
) -> std::result::Result<(), String> {
    let names: HashSet<&String> = before.keys().chain(after.keys()).collect();
    for name in names {
        let was = before.get(name);
        let became = after.get(name);
        if was == became {
            continue;
        }
        if current.get(name) != became {
            return Err(name.clone());
        }
        match was {
            Some(target) => current.insert(name.clone(), *target),
            None => current.remove(name),
        };
    }
    Ok(())
}
