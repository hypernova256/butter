mod common;

use std::fs;
use std::path::PathBuf;

use common::TestRepo;

#[test]
fn agents_is_off_unless_enabled_globally() {
    let repo = TestRepo::new();
    let error = repo.butter_fails(&["agents"]);
    assert!(error.contains("experimental"), "{error}");

    // A project's config can't turn it on.
    repo.write(".butter.toml", "[experimental]\nagent_index = true\n");
    repo.butter_fails(&["agents"]);
}

#[test]
fn agents_lists_each_workspaces_changed_lines() {
    let repo = TestRepo::new();
    repo.add_global_config("\n[experimental]\nagent_index = true\n");
    repo.write("lib.rs", "one\ntwo\nthree\n");
    repo.butter(&[
        "workspace",
        "add",
        "agent1",
        "--agent",
        "Builder",
        "--session",
        "ses_1",
    ]);
    let path = PathBuf::from(repo.butter(&["w", "path", "agent1"]).trim_end());
    fs::write(path.join("lib.rs"), "one\n2\nthree\n").unwrap();

    let output = repo.butter(&["agents", "--json"]);
    let workspaces: serde_json::Value = serde_json::from_str(&output).unwrap();
    let agent = workspaces
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["name"] == "agent1")
        .unwrap();
    assert_eq!(agent["agent"]["name"], "Builder");
    assert_eq!(agent["agent"]["session"], "ses_1");
    assert_eq!(agent["current"], false);
    assert_eq!(agent["stale"], false);
    assert_eq!(agent["files"][0]["path"], "lib.rs");
    assert_eq!(agent["files"][0]["status"], "modified");
    assert_eq!(
        agent["files"][0]["hunks"],
        serde_json::json!([{"old_start": 2, "old_lines": 1, "new_start": 2, "new_lines": 1}])
    );

    let text = repo.butter(&["agents"]);
    assert!(text.contains("  agent1: "), "{text}");
    assert!(text.contains("    modified lib.rs +2,1"), "{text}");
}

#[test]
fn agents_reports_a_broken_workspace_without_failing() {
    let repo = TestRepo::new();
    repo.add_global_config("\n[experimental]\nagent_index = true\n");
    repo.butter(&["workspace", "add", "gone"]);
    let path = PathBuf::from(repo.butter(&["w", "path", "gone"]).trim_end());
    fs::remove_dir_all(&path).unwrap();

    let output = repo.butter(&["agents", "--json"]);
    let workspaces: serde_json::Value = serde_json::from_str(&output).unwrap();
    let gone = workspaces
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["name"] == "gone")
        .unwrap();
    assert_eq!(gone["stale"], true);
    assert!(gone["problem"].is_string(), "{gone}");
}
