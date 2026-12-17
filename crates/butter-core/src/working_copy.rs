//! The files on disk, and moving changes between them and commits.

mod checkout;
mod journal;
mod scan;
mod state;

use butter_store::{Commit, ObjectId, View};

pub(crate) use checkout::CHECKOUT_TMP_DIR;
pub use scan::{Skipped, write_tree};
pub use state::{FileState, State};

use self::checkout::Expect;
use self::journal::Journal;
use crate::error::Result;
use crate::repo::{DEFAULT_WORKSPACE, Repo};

pub struct Snapshot {
    /// The new operation, if the files changed.
    pub operation: Option<ObjectId>,
    /// Files and directories left out, and why.
    pub skipped: Vec<Skipped>,
}

/// Records the files on disk in the working-copy commit. Every command runs
/// this first, so changes are never lost.
pub fn snapshot(repo: &mut Repo) -> Result<Snapshot> {
    if let Some(journal) = Journal::load(repo.dir())? {
        // The files are partway between two trees. Finish moving them, so
        // the half-updated files are never recorded as edits.
        finish_checkout(repo, &journal, Expect::EitherTree)?;
    }
    let state = State::load(repo.dir())?;
    let previous_commit = state.commit_id;
    let previous_tree = state.tree_id;
    let scan = scan::scan(repo.store(), repo.root(), state)?;

    let commit_id = repo.working_copy_commit_id()?;
    if previous_commit != commit_id && scan.tree_id == previous_tree {
        // An operation changed the working-copy commit, but butter stopped
        // before updating the files. Finish updating them.
        State {
            commit_id: previous_commit,
            tree_id: scan.tree_id,
            snapshot_time_ns: scan.time_ns,
            files: scan.files,
        }
        .save(repo.dir())?;
        update_files(repo)?;
        return Ok(Snapshot {
            operation: None,
            skipped: scan.skipped,
        });
    }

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

    if scan.changed || new_commit_id != previous_commit {
        State {
            commit_id: new_commit_id,
            tree_id: scan.tree_id,
            snapshot_time_ns: scan.time_ns,
            files: scan.files,
        }
        .save(repo.dir())?;
    }

    Ok(Snapshot {
        operation,
        skipped: scan.skipped,
    })
}

/// Updates the files on disk to match the view's working-copy commit. Call
/// this after an operation that moves the working copy to another tree, once
/// the operation is recorded, so a crash can't lose track of the files.
pub fn update_files(repo: &Repo) -> Result<()> {
    let mut state = State::load(repo.dir())?;
    let commit_id = repo.working_copy_commit_id()?;
    let tree_id = repo.read_commit(&commit_id)?.tree;
    if state.tree_id == tree_id {
        state.commit_id = commit_id;
        return state.save(repo.dir());
    }
    let journal = Journal {
        from_tree: state.tree_id,
        to_tree: tree_id,
        commit_id,
    };
    journal.save(repo.dir())?;
    finish_checkout(repo, &journal, Expect::Tracked)
}

/// Checks out the journal's target tree, saves the new state, and removes
/// the journal.
fn finish_checkout(repo: &Repo, journal: &Journal, expect: Expect) -> Result<()> {
    let state = State::load(repo.dir())?;
    let files = checkout::checkout(
        repo.store(),
        repo.root(),
        repo.dir(),
        &journal.from_tree,
        &journal.to_tree,
        &state.files,
        expect,
    )?;
    State {
        commit_id: journal.commit_id,
        tree_id: journal.to_tree,
        snapshot_time_ns: state.snapshot_time_ns,
        files,
    }
    .save(repo.dir())?;
    Journal::remove(repo.dir())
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
