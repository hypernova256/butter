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
    let workspace = repo.workspace_name();
    let mut undone = HashSet::new();
    let mut redone = HashSet::new();
    let mut target = None;
    for (id, operation) in &log {
        match operation.revert {
            Some(Revert::Redo(undo)) => {
                redone.insert(undo);
            }
            Some(Revert::Undo(undone_id)) => {
                if !redone.contains(id) {
                    undone.insert(undone_id);
                }
                continue;
            }
            None => {}
        }
        if operation.workspace == workspace && !undone.contains(id) {
            target = Some((*id, operation.clone()));
            break;
        }
    }
    let (target_id, target) = target.ok_or(Error::NothingToUndo)?;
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
    let workspace = repo.workspace_name();
    let mut redone = HashSet::new();
    let mut target = None;
    for (id, operation) in &log {
        if operation.workspace != workspace {
            continue;
        }
        match operation.revert {
            Some(Revert::Redo(undo)) => {
                redone.insert(undo);
            }
            Some(Revert::Undo(_)) if !redone.contains(id) => {
                target = Some((*id, operation.clone()));
                break;
            }
            Some(Revert::Undo(_)) => {}
            // Anything else done after the undos ends what can be redone.
            None => break,
        }
    }
    let (undo_id, undo) = target.ok_or(Error::NothingToRedo)?;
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
