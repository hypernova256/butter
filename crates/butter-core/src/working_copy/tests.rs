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
