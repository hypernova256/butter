//! Checking that the repository is complete and undamaged.

use std::collections::HashSet;

use butter_store::{Commit, EntryKind, ObjectId, Operation, Tree, View};
use rayon::prelude::*;

use crate::error::Result;
use crate::repo::Repo;

pub struct Report {
    /// How many stored objects were checked.
    pub objects: usize,
    /// Each problem found, in plain words.
    pub problems: Vec<String>,
}

/// Checks every stored object against its ID, then that everything the
/// operation log refers to, down to file contents, is present and readable.
pub fn verify(repo: &Repo) -> Result<Report> {
    let store = repo.store();
    let ids = store.list()?;
    let mut problems: Vec<String> = ids
        .par_iter()
        .filter_map(|id| store.check(id).err().map(|err| err.to_string()))
        .collect();

    let mut seen = HashSet::new();
    let mut pending_ops = vec![repo.op_id()];
    let mut pending_commits = Vec::new();
    while let Some(op_id) = pending_ops.pop() {
        if !seen.insert(op_id) {
            continue;
        }
        let operation: Operation = match store.read(&op_id) {
            Ok(operation) => operation,
            Err(err) => {
                problems.push(format!("operation log: {err}"));
                continue;
            }
        };
        pending_ops.extend(operation.parents);
        match store.read::<View>(&operation.view) {
            Ok(view) => {
                pending_commits.extend(view.heads);
                pending_commits.extend(view.workspaces.values().map(|ws| ws.commit));
            }
            Err(err) => problems.push(format!("view of operation {op_id}: {err}")),
        }
    }

    let mut pending_trees = Vec::new();
    while let Some(commit_id) = pending_commits.pop() {
        if commit_id == ObjectId::ROOT || !seen.insert(commit_id) {
            continue;
        }
        match store.read::<Commit>(&commit_id) {
            Ok(commit) => {
                pending_commits.extend(commit.parents);
                pending_trees.push(commit.tree);
            }
            Err(err) => problems.push(format!("commit: {err}")),
        }
    }

    while let Some(tree_id) = pending_trees.pop() {
        if !seen.insert(tree_id) {
            continue;
        }
        let tree: Tree = match store.read(&tree_id) {
            Ok(tree) => tree,
            Err(err) => {
                problems.push(format!("tree: {err}"));
                continue;
            }
        };
        for entry in tree.entries() {
            if entry.kind == EntryKind::Tree {
                pending_trees.push(entry.id);
            } else if seen.insert(entry.id)
                && !store.contains(&entry.id)
                && !removed_on_purpose(repo, &entry.id)?
            {
                problems.push(format!(
                    "file {} in tree {tree_id}: object {} is missing",
                    String::from_utf8_lossy(&entry.name),
                    entry.id
                ));
            }
        }
    }

    problems.sort();
    problems.dedup();
    Ok(Report {
        objects: ids.len(),
        problems,
    })
}

/// Whether a reviewer removed `id`, and no visible commit needs it, which
/// a record can't excuse.
fn removed_on_purpose(repo: &Repo, id: &ObjectId) -> Result<bool> {
    Ok(crate::removal::removed(repo, id)?.is_some() && !crate::removal::visible(repo, id)?)
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

    #[test]
    fn finds_corrupt_and_missing_objects() {
        let dir = tempfile::tempdir().unwrap();
        let mut repo = Repo::init(dir.path(), None).unwrap();
        fs::write(dir.path().join("file"), "contents").unwrap();
        crate::working_copy::snapshot(&mut repo).unwrap();

        let report = verify(&repo).unwrap();
        assert!(report.objects > 5);
        assert_eq!(report.problems, Vec::<String>::new());

        let blob = ObjectId::hash(butter_store::object::ObjectKind::Blob, b"contents");
        let hex = blob.to_hex();
        let path = dir
            .path()
            .join(".butter/store/objects")
            .join(&hex[..2])
            .join(&hex[2..]);
        fs::remove_file(&path).unwrap();
        let report = verify(&repo).unwrap();
        assert_eq!(report.problems.len(), 1, "{:?}", report.problems);
        assert!(report.problems[0].contains("is missing"));

        fs::write(&path, b"garbage").unwrap();
        let report = verify(&repo).unwrap();
        assert!(
            report.problems.iter().any(|p| p.contains("corrupt")),
            "{:?}",
            report.problems
        );
    }
}
