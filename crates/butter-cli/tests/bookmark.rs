mod common;

use common::TestRepo;

#[test]
fn bookmarks_name_commits_and_follow_them() {
    let repo = TestRepo::new();
    repo.write("a", "one");
    let created = repo.butter(&["bookmark", "set", "main"]);
    assert!(created.starts_with("Created main at "), "{created}");
    let log = repo.butter(&["log", "-n", "1"]);
    assert!(log.lines().next().unwrap().ends_with(" main"), "{log}");

    // Snapshotting the working copy keeps the bookmark on it.
    repo.write("a", "two");
    repo.butter(&["status"]);
    let log = repo.butter(&["log", "-n", "1"]);
    assert!(log.lines().next().unwrap().ends_with(" main"), "{log}");
    assert_eq!(repo.butter(&["diff", "-r", "main", "--summary"]), "A a\n");

    repo.butter(&["new"]);
    assert!(repo.butter(&["bookmark", "list"]).starts_with("main: "));
    assert!(
        repo.butter(&["bookmark", "set", "main"])
            .starts_with("Moved main")
    );
    assert!(
        repo.butter(&["bookmark", "delete", "main"])
            .starts_with("Deleted main")
    );
    assert_eq!(repo.butter(&["bookmark", "list"]), "");

    let stderr = repo.butter_fails(&["bookmark", "set", "bad name"]);
    assert!(stderr.contains("isn't a valid bookmark name"), "{stderr}");
}
