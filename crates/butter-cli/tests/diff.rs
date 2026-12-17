mod common;

use std::fs;
use std::os::unix::fs::PermissionsExt;

use common::TestRepo;

#[test]
fn shows_added_modified_and_deleted_files() {
    let repo = TestRepo::new();
    repo.write("keep.txt", "one\ntwo\nthree\n");
    repo.write("gone.txt", "bye\n");
    repo.butter(&["new"]);
    repo.write("keep.txt", "one\n2\nthree\n");
    fs::remove_file(repo.root.join("gone.txt")).unwrap();
    repo.write("new.txt", "hello\n");

    let diff = repo.butter(&["diff"]);
    assert_eq!(
        diff,
        "diff gone.txt\n\
         deleted file\n\
         --- a/gone.txt\n\
         +++ /dev/null\n\
         @@ -1 +0,0 @@\n\
         -bye\n\
         diff keep.txt\n\
         --- a/keep.txt\n\
         +++ b/keep.txt\n\
         @@ -1,3 +1,3 @@\n \
         one\n\
         -two\n\
         +2\n \
         three\n\
         diff new.txt\n\
         new file\n\
         --- /dev/null\n\
         +++ b/new.txt\n\
         @@ -0,0 +1 @@\n\
         +hello\n"
    );

    let summary = repo.butter(&["diff", "--summary"]);
    assert_eq!(summary, "D gone.txt\nM keep.txt\nA new.txt\n");

    let previous = repo.butter(&["diff", "-r", "@-", "--summary"]);
    assert_eq!(previous, "A gone.txt\nA keep.txt\n");
}

#[test]
fn shows_binary_files_and_mode_changes() {
    let repo = TestRepo::new();
    repo.write("script", "#!/bin/sh\n");
    fs::write(repo.root.join("image"), b"\x89PNG\0\x01").unwrap();
    repo.butter(&["new"]);
    fs::set_permissions(repo.root.join("script"), fs::Permissions::from_mode(0o755)).unwrap();
    fs::write(repo.root.join("image"), b"\x89PNG\0\x02").unwrap();

    let diff = repo.butter(&["diff"]);
    assert_eq!(
        diff,
        "diff image\nBinary file image differs\n\
         diff script\nchanged from file to executable file\n"
    );
}
