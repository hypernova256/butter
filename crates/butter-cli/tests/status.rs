mod common;

use common::TestRepo;

#[test]
fn init_creates_a_repository_with_an_empty_working_copy() {
    let repo = TestRepo::empty();
    let output = repo.butter(&["init"]);
    assert!(output.starts_with("Created a butter repository in "));
    assert!(repo.exists(".butter/op_head"));

    let status = repo.butter(&["status"]);
    assert!(
        status.contains("The working copy has no changes."),
        "{status}"
    );
    assert!(status.contains("(empty) (no description)"), "{status}");
    assert!(status.contains("Parent commit (@-): zzzzzzzz 00000000 root"));
}

#[test]
fn init_refuses_an_existing_repository() {
    let repo = TestRepo::new();
    let error = repo.butter_fails(&["init"]);
    assert!(error.contains("already a butter repository"), "{error}");
}

#[test]
fn status_lists_changed_files() {
    let repo = TestRepo::new();
    repo.write("a.txt", "a");
    repo.write("dir/b.txt", "b");
    let status = repo.butter(&["status"]);
    assert!(
        status.starts_with("Working copy changes:\nA a.txt\nA dir/b.txt\n"),
        "{status}"
    );
    assert!(!status.contains("(empty)"), "{status}");
}

#[test]
fn commands_outside_a_repository_fail() {
    let repo = TestRepo::empty();
    let error = repo.butter_fails(&["status"]);
    assert!(error.contains("no butter repository"), "{error}");
}

#[test]
fn repository_option_selects_another_directory() {
    let repo = TestRepo::empty();
    let elsewhere = repo.root.parent().unwrap().join("other");
    std::fs::create_dir(&elsewhere).unwrap();
    let other = elsewhere.to_str().unwrap();

    repo.butter(&["-R", other, "init"]);
    std::fs::write(elsewhere.join("file"), "x").unwrap();
    let status = repo.butter(&["status", "-R", other]);
    assert!(
        status.starts_with("Working copy changes:\nA file\n"),
        "{status}"
    );
    assert!(!repo.exists(".butter"));
}

#[test]
fn verify_reports_an_intact_repository() {
    let repo = TestRepo::new();
    repo.write("file", "x");
    repo.butter(&["new"]);
    let output = repo.butter(&["verify"]);
    assert!(output.starts_with("Checked "), "{output}");
    assert!(output.ends_with("everything is intact.\n"), "{output}");
}
