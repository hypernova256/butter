mod common;

use common::TestRepo;

#[test]
fn undo_steps_back_through_operations() {
    let repo = TestRepo::new();
    repo.write("file", "first");
    repo.butter(&["describe", "-m", "First"]);
    repo.butter(&["new"]);
    repo.write("file", "second");

    // The snapshot of "second" is the latest operation.
    let output = repo.butter(&["undo"]);
    assert!(output.starts_with("Undid operation "), "{output}");
    assert!(output.contains("snapshot working copy"), "{output}");
    assert_eq!(repo.read("file"), "first");

    let output = repo.butter(&["undo"]);
    assert!(output.contains("new empty commit"), "{output}");
    let log = repo.butter(&["log"]);
    assert!(log.contains("│  First"), "{log}");
    assert_eq!(log.lines().count(), 3, "{log}");

    let output = repo.butter(&["undo"]);
    assert!(output.contains("describe commit"), "{output}");
    let log = repo.butter(&["log"]);
    assert!(!log.contains("First"), "{log}");
}

#[test]
fn undo_with_nothing_to_undo_fails() {
    let repo = TestRepo::new();
    let error = repo.butter_fails(&["undo"]);
    assert!(error.contains("no earlier operation"), "{error}");
}

#[test]
fn op_log_lists_operations_newest_first() {
    let repo = TestRepo::new();
    repo.butter(&["new", "-m", "x"]);
    let log = repo.butter(&["op", "log"]);
    let descriptions: Vec<&str> = log
        .lines()
        .filter_map(|line| line.strip_prefix("│  "))
        .collect();
    assert_eq!(descriptions, ["new empty commit", "initialize repository"]);
    assert!(log.starts_with("@  "), "{log}");
    assert!(log.contains("test@example.com@"), "{log}");

    let limited = repo.butter(&["op", "log", "-n", "1"]);
    assert_eq!(limited.lines().count(), 2, "{limited}");
}
