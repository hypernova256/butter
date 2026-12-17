mod common;

use common::TestRepo;

#[test]
fn new_and_describe_build_history() {
    let repo = TestRepo::new();
    repo.write("a.txt", "a");
    repo.butter(&["describe", "-m", "Add a"]);
    repo.butter(&["new", "-m", "Add b"]);
    repo.write("b.txt", "b");

    let log = repo.butter(&["log"]);
    let titles: Vec<&str> = log
        .lines()
        .filter_map(|line| line.strip_prefix("│  "))
        .collect();
    assert_eq!(titles, ["Add b", "Add a"], "{log}");

    let status = repo.butter(&["status"]);
    assert!(
        status.starts_with("Working copy changes:\nA b.txt\n"),
        "{status}"
    );
    assert!(status.contains("Parent commit (@-): "), "{status}");
    assert!(status.contains("Add a"), "{status}");
}

#[test]
fn describing_an_ancestor_keeps_the_working_copy_on_top() {
    let repo = TestRepo::new();
    repo.write("a.txt", "a");
    repo.butter(&["new"]);
    repo.butter(&["describe", "@-", "-m", "Renamed"]);

    let status = repo.butter(&["status"]);
    assert!(
        status.contains("The working copy has no changes."),
        "{status}"
    );
    assert!(status.contains("Renamed"), "{status}");

    let output = repo.butter(&["describe", "@-", "-m", "Renamed"]);
    assert_eq!(output, "Nothing changed.\n");
}

#[test]
fn describe_rejects_bad_revisions() {
    let repo = TestRepo::new();
    let error = repo.butter_fails(&["describe", "root", "-m", "x"]);
    assert!(error.contains("root commit can't be changed"), "{error}");
    let error = repo.butter_fails(&["describe", "@--", "-m", "x"]);
    assert!(error.contains("no parent"), "{error}");
}
