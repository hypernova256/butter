mod common;

use common::TestRepo;

#[test]
fn log_shows_the_working_copy_and_root() {
    let repo = TestRepo::new();
    repo.write("file", "contents");
    let log = repo.butter(&["log"]);
    let lines: Vec<&str> = log.lines().collect();
    assert_eq!(lines.len(), 3, "{log}");
    assert!(lines[0].starts_with("@  "), "{log}");
    assert!(lines[0].contains("Test User <test@example.com>"), "{log}");
    assert_eq!(lines[1], "│  (no description)");
    assert!(lines[2].starts_with("◆  zzzzzzzz 00000000 root"), "{log}");
}
