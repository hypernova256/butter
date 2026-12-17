//! Creating and rewriting commits.

use std::collections::HashMap;

use butter_store::{ChangeId, Commit, ObjectId};

use crate::error::{Error, Result};
use crate::repo::Repo;
use crate::revision::visible_commits;
use crate::working_copy::{self, replace_commit};

/// Starts a new, empty working-copy commit on top of the current one.
pub fn new_commit(repo: &mut Repo, description: String) -> Result<ObjectId> {
    let parent_id = repo.working_copy_commit_id()?;
    let parent = repo.read_commit(&parent_id)?;
    let signature = repo.signature();
    let commit = Commit {
        tree: parent.tree,
        parents: vec![parent_id],
        change_id: ChangeId::random(),
        author: signature.clone(),
        committer: signature,
        description,
    };
    let commit_id = repo.store().write(&commit)?;

    let mut view = repo.view().clone();
    view.heads.remove(&parent_id);
    view.heads.insert(commit_id);
    for working_copy in view.working_copies.values_mut() {
        if *working_copy == parent_id {
            *working_copy = commit_id;
        }
    }
    repo.commit_operation(view, "new empty commit", None)?;
    working_copy::record_unchanged_tree(repo)?;
    Ok(commit_id)
}

/// Changes a commit's description. Its descendants are rewritten onto the
/// new version with their trees unchanged.
pub fn describe(repo: &mut Repo, id: ObjectId, description: String) -> Result<ObjectId> {
    if id == ObjectId::ROOT {
        return Err(Error::RootCommit);
    }
    let commit = repo.read_commit(&id)?;
    if commit.description == description {
        return Ok(id);
    }
    let change = commit.change_id;
    let rewritten = Commit {
        description,
        committer: repo.signature(),
        ..commit
    };
    let new_id = repo.store().write(&rewritten)?;

    let mut replaced = HashMap::from([(id, new_id)]);
    rewrite_descendants(repo, &mut replaced)?;

    let mut view = repo.view().clone();
    for (old, new) in &replaced {
        replace_commit(&mut view, *old, *new);
    }
    let short_change: String = change.to_letters().chars().take(8).collect();
    repo.commit_operation(view, format!("describe commit {short_change}"), None)?;
    working_copy::record_unchanged_tree(repo)?;
    Ok(new_id)
}

/// Rewrites every visible descendant of the commits in `replaced` to point at
/// their new versions, adding each rewrite to `replaced`. This keeps each
/// descendant's tree, so it's only correct when the replaced commits' trees
/// didn't change.
fn rewrite_descendants(repo: &Repo, replaced: &mut HashMap<ObjectId, ObjectId>) -> Result<()> {
    let commits = visible_commits(repo)?;
    // Parents come after children in `commits`, so walk it backwards.
    for (id, commit) in commits.into_iter().rev() {
        if replaced.contains_key(&id) || !commit.parents.iter().any(|p| replaced.contains_key(p)) {
            continue;
        }
        let parents = commit
            .parents
            .iter()
            .map(|parent| replaced.get(parent).copied().unwrap_or(*parent))
            .collect();
        let rebased = Commit {
            parents,
            committer: repo.signature(),
            ..commit
        };
        replaced.insert(id, repo.store().write(&rebased)?);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn describing_a_parent_rewrites_its_children() {
        let dir = tempfile::tempdir().unwrap();
        let mut repo = Repo::init(dir.path(), None).unwrap();
        let first = repo.working_copy_commit_id().unwrap();
        let first_change = repo.read_commit(&first).unwrap().change_id;
        let second = new_commit(&mut repo, String::new()).unwrap();
        let second_change = repo.read_commit(&second).unwrap().change_id;
        assert_eq!(repo.view().heads.len(), 1);

        let new_first = describe(&mut repo, first, "First".to_owned()).unwrap();
        assert_ne!(new_first, first);

        let working_copy = repo.working_copy_commit_id().unwrap();
        let child = repo.read_commit(&working_copy).unwrap();
        assert_eq!(child.change_id, second_change);
        assert_eq!(child.parents, vec![new_first]);
        let parent = repo.read_commit(&new_first).unwrap();
        assert_eq!(parent.change_id, first_change);
        assert_eq!(parent.description, "First");
        assert_eq!(repo.view().heads, [working_copy].into());

        let unchanged = describe(&mut repo, new_first, "First".to_owned()).unwrap();
        assert_eq!(unchanged, new_first);
        assert!(matches!(
            describe(&mut repo, ObjectId::ROOT, "x".to_owned()),
            Err(Error::RootCommit)
        ));
    }
}
