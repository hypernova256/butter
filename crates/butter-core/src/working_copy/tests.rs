use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::Path;

use butter_store::EntryKind;

use super::*;
use crate::tree::flatten;

fn files(repo: &Repo) -> BTreeMap<String, (EntryKind, Vec<u8>)> {
    let commit = repo
        .read_commit(&repo.working_copy_commit_id().unwrap())
        .unwrap();
    flatten(repo.store(), &commit.tree)
        .unwrap()
        .into_iter()
        .map(|(path, file)| {
            let contents = repo.store().read_blob(&file.id).unwrap();
            (String::from_utf8(path).unwrap(), (file.kind, contents))
        })
        .collect()
}

fn write(root: &Path, path: &str, contents: &str) {
    let path = root.join(path);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, contents).unwrap();
}

fn file(contents: &str) -> (EntryKind, Vec<u8>) {
    (EntryKind::File, contents.as_bytes().to_vec())
}

#[test]
fn records_files_directories_executables_and_symlinks() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let mut repo = Repo::init(root, None).unwrap();

    write(root, "README.md", "hello");
    write(root, "src/lib.rs", "fn main() {}");
    write(root, "bin/run", "#!/bin/sh");
    fs::set_permissions(root.join("bin/run"), fs::Permissions::from_mode(0o755)).unwrap();
    symlink("README.md", root.join("link")).unwrap();
    fs::create_dir(root.join("empty")).unwrap();

    let snapshot = snapshot(&mut repo).unwrap();
    assert!(snapshot.operation.is_some());
    assert_eq!(
        files(&repo),
        BTreeMap::from([
            ("README.md".to_owned(), file("hello")),
            (
                "bin/run".to_owned(),
                (EntryKind::Executable, b"#!/bin/sh".to_vec())
            ),
            (
                "link".to_owned(),
                (EntryKind::Symlink, b"README.md".to_vec())
            ),
            ("src/lib.rs".to_owned(), file("fn main() {}")),
        ])
    );

    let again = super::snapshot(&mut repo).unwrap();
    assert!(again.operation.is_none(), "nothing changed");
}

#[test]
fn notices_edits_and_deletions() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let mut repo = Repo::init(root, None).unwrap();
    write(root, "a.txt", "one");
    write(root, "b.txt", "two");
    snapshot(&mut repo).unwrap();

    // Same size and likely the same mtime: only the racy check catches it.
    write(root, "a.txt", "ONE");
    fs::remove_file(root.join("b.txt")).unwrap();
    snapshot(&mut repo).unwrap();
    assert_eq!(
        files(&repo),
        BTreeMap::from([("a.txt".to_owned(), file("ONE"))])
    );
}

#[test]
fn respects_ignore_rules_but_keeps_tracked_files() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let mut repo = Repo::init(root, None).unwrap();
    write(root, "keep.log", "tracked");
    snapshot(&mut repo).unwrap();

    write(root, ".gitignore", "*.log\ntarget/\n");
    write(root, "new.log", "ignored");
    write(root, "target/out", "ignored");
    snapshot(&mut repo).unwrap();

    let paths: Vec<String> = files(&repo).into_keys().collect();
    assert_eq!(paths, [".gitignore", "keep.log"]);
}

#[test]
fn reads_butterignore_files_like_gitignore() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let mut repo = Repo::init(root, None).unwrap();
    write(root, ".butterignore", "*.tmp\n");
    write(root, "nested/.butterignore", "secret\n");
    write(root, ".gitignore", "*.log\n");
    write(root, "a.tmp", "x");
    write(root, "b.log", "x");
    write(root, "nested/secret", "x");
    write(root, "secret", "x");
    snapshot(&mut repo).unwrap();

    let paths: Vec<String> = files(&repo).into_keys().collect();
    assert_eq!(
        paths,
        [
            ".butterignore",
            ".gitignore",
            "nested/.butterignore",
            "secret"
        ]
    );
}

#[test]
fn leaves_out_metadata_and_personal_config() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let mut repo = Repo::init(root, None).unwrap();
    write(root, ".git/config", "x");
    write(root, "vendor/dep/.git/HEAD", "x");
    write(root, "vendor/dep/.JJ/repo", "x");
    write(root, "vendor/dep/file", "x");
    write(root, ".butter.override.toml", "[user]");
    write(root, ".butter.toml", "[experimental]");
    write(root, "sub/.butter.override.toml", "kept below the root");
    snapshot(&mut repo).unwrap();

    let paths: Vec<String> = files(&repo).into_keys().collect();
    assert_eq!(
        paths,
        [
            ".butter.toml",
            "sub/.butter.override.toml",
            "vendor/dep/file"
        ]
    );
}

#[test]
fn never_reads_tracked_files_through_a_symlinked_directory() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("repo");
    let outside = dir.path().join("outside");
    fs::create_dir_all(&root).unwrap();
    write(&outside, "secret", "outside the repository");
    let mut repo = Repo::init(&root, None).unwrap();
    write(&root, "d/secret", "tracked");
    snapshot(&mut repo).unwrap();

    // Replace the tracked directory with an ignored symlink to elsewhere.
    fs::remove_dir_all(root.join("d")).unwrap();
    symlink(&outside, root.join("d")).unwrap();
    write(&root, ".gitignore", "/d\n");
    snapshot(&mut repo).unwrap();

    let paths: Vec<String> = files(&repo).into_keys().collect();
    assert_eq!(paths, [".gitignore"]);
}

#[test]
fn checkout_refuses_to_write_through_symlinks() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("repo");
    let outside = dir.path().join("outside");
    fs::create_dir_all(&root).unwrap();
    fs::create_dir_all(&outside).unwrap();
    let repo = Repo::init(&root, None).unwrap();

    let blob = repo.store().write_blob(b"payload").unwrap();
    let file = FileState {
        kind: EntryKind::File,
        size: 0,
        mtime_ns: 0,
        inode: 0,
        id: blob,
    };
    let tree = write_tree(repo.store(), &BTreeMap::from([(b"d/file".to_vec(), file)])).unwrap();
    symlink(&outside, root.join("d")).unwrap();

    let result = checkout::checkout(
        repo.store(),
        &root,
        &root.join(".butter"),
        &crate::repo::empty_tree_id(),
        &tree,
        &BTreeMap::new(),
    );
    assert!(
        matches!(result, Err(crate::Error::Checkout(_))),
        "{:?}",
        result.err()
    );
    assert!(!outside.join("file").exists());
}

#[test]
fn undo_restores_files_and_handles_file_directory_swaps() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let mut repo = Repo::init(root, None).unwrap();
    write(root, "x", "a file");
    write(root, "keep/y", "y");
    snapshot(&mut repo).unwrap();

    fs::remove_file(root.join("x")).unwrap();
    write(root, "x/inner", "now a directory");
    fs::remove_dir_all(root.join("keep")).unwrap();
    write(root, "new", "added");
    snapshot(&mut repo).unwrap();

    crate::operation::undo(&mut repo).unwrap();
    assert_eq!(fs::read_to_string(root.join("x")).unwrap(), "a file");
    assert_eq!(fs::read_to_string(root.join("keep/y")).unwrap(), "y");
    assert!(!root.join("new").exists());
    let again = super::snapshot(&mut repo).unwrap();
    assert!(again.operation.is_none(), "files match the restored commit");

    // Undoing again steps back to the empty repository.
    crate::operation::undo(&mut repo).unwrap();
    assert_eq!(
        fs::read_dir(root).unwrap().count(),
        1,
        "only .butter is left"
    );
    assert!(matches!(
        crate::operation::undo(&mut repo),
        Err(crate::Error::NothingToUndo)
    ));
}

#[test]
fn finishes_an_interrupted_undo() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let mut repo = Repo::init(root, None).unwrap();
    write(root, "file", "v1");
    snapshot(&mut repo).unwrap();
    let before = repo.view().clone();
    write(root, "file", "v2 is longer");
    snapshot(&mut repo).unwrap();

    // Record the undo, but "crash" before updating the files.
    repo.commit_operation(before, "undo", None).unwrap();
    assert_eq!(
        fs::read_to_string(root.join("file")).unwrap(),
        "v2 is longer"
    );

    let result = super::snapshot(&mut repo).unwrap();
    assert!(result.operation.is_none());
    assert_eq!(fs::read_to_string(root.join("file")).unwrap(), "v1");
}

#[test]
fn skips_paths_that_are_too_deep() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let mut repo = Repo::init(root, None).unwrap();
    let deep = vec!["d"; crate::tree::MAX_DEPTH].join("/");
    write(root, &format!("{deep}/file"), "too deep");
    write(root, "shallow", "fine");

    let snapshot = super::snapshot(&mut repo).unwrap();
    assert_eq!(snapshot.skipped.len(), 1, "{:?}", snapshot.skipped);
    let paths: Vec<String> = files(&repo).into_keys().collect();
    assert_eq!(paths, ["shallow"]);
}

#[test]
fn rejects_hostile_trees_that_are_too_deep() {
    let dir = tempfile::tempdir().unwrap();
    let repo = Repo::init(dir.path(), None).unwrap();
    let store = repo.store();
    let mut tree_id = crate::repo::empty_tree_id();
    for _ in 0..crate::tree::MAX_DEPTH + 5 {
        let tree = butter_store::Tree::new(vec![butter_store::TreeEntry {
            name: b"d".to_vec(),
            kind: EntryKind::Tree,
            id: tree_id,
        }])
        .unwrap();
        tree_id = store.write(&tree).unwrap();
    }
    assert!(matches!(
        crate::tree::flatten(store, &tree_id),
        Err(crate::Error::PathTooLong(_))
    ));
    assert!(matches!(
        crate::diff::diff_trees(store, &crate::repo::empty_tree_id(), &tree_id),
        Err(crate::Error::PathTooLong(_))
    ));
}
