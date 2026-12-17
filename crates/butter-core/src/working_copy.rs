//! The files on disk, and moving changes between them and commits.

mod scan;
mod state;

use std::path::PathBuf;

use butter_store::{Commit, ObjectId, View};

pub use scan::write_tree;
pub use state::{FileState, State};

use crate::error::Result;
use crate::repo::{DEFAULT_WORKSPACE, Repo};

pub struct Snapshot {
    /// The new operation, if the files changed.
    pub operation: Option<ObjectId>,
    /// Files and directories left out because their names can't be stored.
    pub skipped: Vec<PathBuf>,
}

/// Records the files on disk in the working-copy commit. Every command runs
/// this first, so changes are never lost.
pub fn snapshot(repo: &mut Repo) -> Result<Snapshot> {
    let state = State::load(repo.dir())?;
    let scan = scan::scan(
        repo.store(),
        repo.root(),
        &state.files,
        state.snapshot_time_ns,
    )?;

    let commit_id = repo.working_copy_commit_id()?;
    let commit = repo.read_commit(&commit_id)?;
    let mut new_commit_id = commit_id;
    let mut operation = None;
    if scan.tree_id != commit.tree {
        let rewritten = Commit {
            tree: scan.tree_id,
            committer: repo.signature(),
            ..commit
        };
        new_commit_id = repo.store().write(&rewritten)?;
        let mut view = repo.view().clone();
        replace_commit(&mut view, commit_id, new_commit_id);
        operation = Some(repo.commit_operation(view, "snapshot working copy", None)?);
    }

    State {
        commit_id: new_commit_id,
        tree_id: scan.tree_id,
        snapshot_time_ns: scan.time_ns,
        files: scan.files,
    }
    .save(repo.dir())?;

    Ok(Snapshot {
        operation,
        skipped: scan.skipped,
    })
}

/// Records that the working copy now belongs to the view's working-copy
/// commit, after an operation that changed the commit but not its tree.
pub(crate) fn record_unchanged_tree(repo: &Repo) -> Result<()> {
    let mut state = State::load(repo.dir())?;
    let commit_id = repo.working_copy_commit_id()?;
    debug_assert_eq!(repo.read_commit(&commit_id)?.tree, state.tree_id);
    state.commit_id = commit_id;
    state.save(repo.dir())
}

/// Points everything in `view` that referred to `old` at `new` instead.
pub(crate) fn replace_commit(view: &mut View, old: ObjectId, new: ObjectId) {
    if view.heads.remove(&old) {
        view.heads.insert(new);
    }
    for commit in view.working_copies.values_mut() {
        if *commit == old {
            *commit = new;
        }
    }
    debug_assert!(view.working_copies.contains_key(DEFAULT_WORKSPACE));
}

#[cfg(test)]
mod tests;
