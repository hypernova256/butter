mod common;

use std::fs;
use std::path::PathBuf;
use std::process::Stdio;

use common::TestRepo;

fn add_agent_workspace(repo: &TestRepo) -> PathBuf {
    let output = repo.butter(&[
        "workspace",
        "add",
        "agent1",
        "--agent",
        "Builder",
        "--model",
        "claude-opus-5-5",
        "--harness",
        "OpenCode",
    ]);
    assert!(output.starts_with("Added workspace agent1 in "), "{output}");
    PathBuf::from(repo.butter(&["workspace", "path", "agent1"]).trim_end())
}

/// The change ID on a `butter log` commit line.
fn change_id(line: &str) -> String {
    line.split_whitespace().nth(1).unwrap().to_owned()
}

#[test]
fn add_checks_out_the_current_commit_in_a_new_directory() {
    let repo = TestRepo::new();
    repo.write("src/lib.rs", "unfinished work");

    let path = add_agent_workspace(&repo);
    assert!(
        path.starts_with(repo.home.join(".butter/workspaces")),
        "{path:?}"
    );
    assert!(
        path.parent()
            .unwrap()
            .file_name()
            .unwrap()
            .to_str()
            .unwrap()
            .starts_with("repo-")
    );
    assert_eq!(
        fs::read_to_string(path.join("src/lib.rs")).unwrap(),
        "unfinished work"
    );

    let list = repo.butter(&["workspace", "list"]);
    assert!(list.contains("  agent1: "), "{list}");
    assert!(
        list.contains("agent: Builder, claude-opus-5-5, OpenCode"),
        "{list}"
    );
    assert!(list.contains("@ default: "), "{list}");

    let status = repo.butter_in(&path, &["status"]);
    assert!(
        status.contains("The working copy has no changes."),
        "{status}"
    );
    let listed_there = repo.butter_in(&path, &["w", "ls"]);
    assert!(listed_there.contains("@ agent1: "), "{listed_there}");
}

#[test]
fn workspaces_keep_their_changes_apart() {
    let repo = TestRepo::new();
    repo.write("shared.txt", "base");
    let path = add_agent_workspace(&repo);

    fs::write(path.join("agent.txt"), "from the agent").unwrap();
    let agent_status = repo.butter_in(&path, &["status"]);
    assert!(
        agent_status.starts_with("Working copy changes:\nA agent.txt\n"),
        "{agent_status}"
    );

    repo.write("human.txt", "from the human");
    let human_diff = repo.butter(&["diff", "--summary"]);
    assert_eq!(human_diff, "A human.txt\nA shared.txt\n");
    assert!(!repo.exists("agent.txt"));
    assert!(!path.join("human.txt").exists());
}

#[test]
fn rewrites_leave_other_workspaces_on_the_old_version() {
    let repo = TestRepo::new();
    repo.write("a.txt", "a");
    let path = add_agent_workspace(&repo);

    repo.butter(&["describe", "-m", "Human's change"]);
    let agent_log = repo.butter_in(&path, &["log"]);
    // The agent's commit still sits on the old, undescribed version.
    assert!(agent_log.contains("│  (no description)"), "{agent_log}");
    assert!(agent_log.contains("│  Human's change"), "{agent_log}");

    let agent_change = change_id(
        agent_log
            .lines()
            .find(|line| line.starts_with("@  "))
            .unwrap(),
    );
    let error = repo.butter_fails(&["describe", &agent_change, "-m", "Hijack"]);
    assert!(
        error.contains("working copy of workspace \"agent1\""),
        "{error}"
    );
}

#[test]
fn forget_keeps_changed_work_and_can_delete_the_directory() {
    let repo = TestRepo::new();
    let path = add_agent_workspace(&repo);
    fs::write(path.join("result.txt"), "agent output").unwrap();

    let output = repo.butter(&["workspace", "forget", "agent1", "--delete"]);
    assert!(
        output.starts_with("Forgot workspace agent1 and deleted "),
        "{output}"
    );
    assert!(!path.exists());
    assert!(!repo.butter(&["workspace", "list"]).contains("agent1"));

    // The agent's unrecorded file was snapshotted before the delete.
    let log = repo.butter(&["log"]);
    let agent_change = log
        .lines()
        .find(|line| line.starts_with("○  "))
        .map(change_id)
        .expect("the agent's commit is still in the log");
    let diff = repo.butter(&["diff", "-r", &agent_change, "--summary"]);
    assert_eq!(diff, "A result.txt\n");
}

#[test]
fn rejects_bad_names_and_duplicates() {
    let repo = TestRepo::new();
    for name in ["../escape", ".hidden", "-flag", "a/b", ""] {
        let error = repo.butter_fails(&["workspace", "add", "--", name]);
        assert!(
            error.contains("isn't a valid workspace name"),
            "{name}: {error}"
        );
    }
    repo.butter(&["workspace", "add", "one"]);
    let error = repo.butter_fails(&["workspace", "add", "one"]);
    assert!(error.contains("already exists"), "{error}");
    let error = repo.butter_fails(&["workspace", "forget", "default"]);
    assert!(error.contains("can't be forgotten"), "{error}");
}

#[test]
fn cd_explains_shell_integration() {
    let repo = TestRepo::new();
    let error = repo.butter_fails(&["w", "cd", "default"]);
    assert!(error.contains("butter shell init"), "{error}");
}

#[test]
fn commands_in_different_workspaces_run_at_the_same_time() {
    let repo = TestRepo::new();
    let path = add_agent_workspace(&repo);

    for round in 0..10 {
        repo.write(&format!("human{round}.txt"), "h");
        fs::write(path.join(format!("agent{round}.txt")), "a").unwrap();
        let human = repo
            .std_command(&["status"])
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        let mut agent = repo.std_command(&["status"]);
        let agent = agent
            .current_dir(&path)
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        for mut child in [human, agent] {
            assert!(child.wait().unwrap().success());
        }
    }

    let human_diff = repo.butter(&["diff", "--summary"]);
    assert_eq!(human_diff.lines().count(), 10, "{human_diff}");
    assert!(human_diff.lines().all(|line| line.contains("human")));
    let agent_diff = repo.butter_in(&path, &["diff", "--summary"]);
    assert_eq!(agent_diff.lines().count(), 10, "{agent_diff}");
    assert!(agent_diff.lines().all(|line| line.contains("agent")));
}

#[test]
fn peek_shows_another_workspaces_live_changes() {
    let repo = TestRepo::new();
    let path = add_agent_workspace(&repo);
    fs::write(path.join("draft.txt"), "line one\n").unwrap();

    let summary = repo.butter(&["peek", "agent1"]);
    assert!(summary.starts_with("Workspace agent1: "), "{summary}");
    assert!(
        summary.contains("Agent: Builder, claude-opus-5-5, OpenCode\n"),
        "{summary}"
    );
    assert!(summary.ends_with("A draft.txt\n"), "{summary}");

    let diff = repo.butter(&["peek", "agent1", "--diff"]);
    assert!(diff.contains("+line one\n"), "{diff}");

    // Peeking never changes the agent's files.
    assert_eq!(
        fs::read_to_string(path.join("draft.txt")).unwrap(),
        "line one\n"
    );
}
