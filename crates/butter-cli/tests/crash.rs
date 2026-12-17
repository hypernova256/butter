mod common;

use std::process::Stdio;
use std::thread::sleep;
use std::time::Duration;

use common::TestRepo;

const FILE_COUNT: usize = 500;

fn path(index: usize) -> String {
    format!("dir{}/file{index}", index % 10)
}

/// Kills butter at many different points during snapshots, then checks that
/// the repository still opens, its history is readable, and the next
/// snapshot records exactly the files on disk.
#[test]
fn killing_butter_never_damages_the_repository() {
    let repo = TestRepo::new();
    for index in 0..FILE_COUNT {
        repo.write(&path(index), &"x".repeat(index));
    }

    let mut killed = 0;
    for round in 0..30u64 {
        for index in (round as usize % 5..FILE_COUNT).step_by(5) {
            repo.write(&path(index), &format!("round {round} file {index}"));
        }
        let mut child = repo
            .std_command(&["status"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        sleep(Duration::from_micros(round * 500));
        let _ = child.kill();
        if !child.wait().unwrap().success() {
            killed += 1;
        }
    }
    assert!(killed >= 10, "only {killed} runs were interrupted");

    eprintln!("interrupted {killed} of 30 runs");
    repo.butter(&["status"]);
    repo.butter(&["log"]);
    repo.butter(&["op", "log"]);
    let verified = repo.butter(&["verify"]);
    assert!(verified.ends_with("everything is intact.\n"), "{verified}");
    let summary = repo.butter(&["diff", "--summary"]);
    assert_eq!(summary.lines().count(), FILE_COUNT, "{summary}");

    // A fresh snapshot finds nothing new: the recorded tree matches disk.
    let before = repo.butter(&["op", "log", "-n", "1"]);
    repo.butter(&["status"]);
    assert_eq!(repo.butter(&["op", "log", "-n", "1"]), before);
}
