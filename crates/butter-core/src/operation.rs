//! Reading and undoing operations.

use butter_store::{ObjectId, Operation, Revert, View};

use crate::error::{Error, Result};
use crate::repo::Repo;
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

/// Restores the repository to how it was before the latest operation, and
/// updates the files on disk to match. Undoing repeatedly steps further
/// back. Returns the operation that was undone.
pub fn undo(repo: &mut Repo) -> Result<ObjectId> {
    // After an undo, the repository looks like the undone operation's
    // parent, so the next undo starts from there.
    let mut target_id = repo.op_id();
    let mut target = repo.operation().clone();
    while let Some(Revert::Undo(undone)) = target.revert {
        let undone: Operation = repo.store().read(&undone)?;
        target_id = *undone.parents.first().ok_or(Error::NothingToUndo)?;
        target = repo.store().read(&target_id)?;
    }
    let parent_id = target.parents.first().ok_or(Error::NothingToUndo)?;
    let parent: Operation = repo.store().read(parent_id)?;
    let view: View = repo.store().read(&parent.view)?;

    let short_id: String = target_id.to_hex().chars().take(8).collect();
    repo.transact(
        format!("undo operation {short_id}"),
        Some(Revert::Undo(target_id)),
        |current| {
            *current = view;
            Ok(())
        },
    )?;
    working_copy::update_files(repo)?;
    Ok(target_id)
}
