mod common;

use std::fs;

use butter_core::review::test_support::SoftwareSecurityKey;
use butter_core::trust;
use common::TestRepo;
use serde_json::json;

fn trust_dir(repo: &TestRepo) -> std::path::PathBuf {
    repo.home.join(".butter/trust")
}

/// Signs a grant the way `butter trust add` does, but with the software key.
fn grant(repo: &TestRepo, key: &SoftwareSecurityKey, agent: &str) -> trust::Grant {
    let core = repo.open();
    let grant = trust::grant(&core, agent).unwrap();
    let signature = key.sign_in(trust::NAMESPACE, grant.encode().as_bytes(), true);
    trust::record(&core, &trust_dir(repo), &grant, &signature).unwrap();
    grant
}

/// Writes a file as the agent named `agent`.
fn agent_writes(repo: &TestRepo, agent: &str, path: &str) {
    repo.write(path, agent);
    let event = json!({
        "event": "tool", "tool": "Write", "harness": "opencode", "agent": agent,
        "cwd": repo.root.to_str().unwrap(), "input": {"filePath": path}
    });
    let (ok, stderr) = repo.hook(&["event"], &event.to_string());
    assert!(ok && stderr.is_empty(), "{stderr}");
}

fn log_line(repo: &TestRepo) -> String {
    repo.butter(&["log", "-n", "1"])
        .lines()
        .nth(1)
        .unwrap()
        .to_owned()
}

#[test]
fn work_by_trusted_agents_shows_as_trusted_until_someone_else_edits() {
    let repo = TestRepo::new();
    let key = repo.add_review_key();
    agent_writes(&repo, "Docs bot", "README");
    assert!(!log_line(&repo).contains("trusted"));

    grant(&repo, &key, "Docs bot");
    assert!(
        log_line(&repo).ends_with("(trusted: Docs bot)"),
        "{}",
        log_line(&repo)
    );
    assert!(
        repo.butter(&["trust", "list"])
            .starts_with("Docs bot  trusted by Test User")
    );

    agent_writes(&repo, "Other bot", "notes");
    assert!(!log_line(&repo).contains("trusted"));
}

#[test]
fn removing_a_grant_stops_trusting_the_agent() {
    let repo = TestRepo::new();
    let key = repo.add_review_key();
    agent_writes(&repo, "Docs bot", "README");
    grant(&repo, &key, "Docs bot");
    assert_eq!(
        repo.butter(&["trust", "remove", "Docs bot"]),
        "Stopped trusting Docs bot\n"
    );
    assert!(!log_line(&repo).contains("trusted"));
    assert_eq!(
        repo.butter(&["trust", "list"]),
        "You don't trust any agents.\n"
    );
}

#[test]
fn grants_count_only_when_a_trusted_reviewer_signed_them_as_grants() {
    let repo = TestRepo::new();
    let key = repo.add_review_key();
    agent_writes(&repo, "Docs bot", "README");
    let core = repo.open();
    let dir = trust_dir(&repo);

    let attempt = trust::grant(&core, "Docs bot").unwrap();
    let text = attempt.encode();
    for (signature, why) in [
        (
            SoftwareSecurityKey::new(9).sign_in(trust::NAMESPACE, text.as_bytes(), true),
            "isn't a trusted reviewer's",
        ),
        // A review signature can't be used as a grant.
        (key.sign(text.as_bytes(), true), "is for something else"),
        (
            key.sign_in(trust::NAMESPACE, text.as_bytes(), false),
            "without touching",
        ),
    ] {
        let err = trust::record(&core, &dir, &attempt, &signature).unwrap_err();
        assert!(err.to_string().contains(why), "{err}");
    }
    assert!(!log_line(&repo).contains("trusted"));

    // A valid grant copied under another name is ignored, so removing a
    // grant by its ID removes it.
    let valid = grant(&repo, &key, "Docs bot");
    fs::rename(dir.join(&valid.id), dir.join("copy")).unwrap();
    assert!(!log_line(&repo).contains("trusted"));
}

#[test]
fn trusting_needs_a_trusted_security_key() {
    let repo = TestRepo::new();
    let stderr = repo.butter_fails(&["trust", "add", "Docs bot"]);
    assert!(stderr.contains("set your security key first"), "{stderr}");
}

#[test]
fn only_reviewers_allowed_to_grant_can_trust_agents() {
    let repo = TestRepo::new();
    let key = repo.add_review_key();
    // Essam is a trusted reviewer, but his grants don't count here.
    let essam = SoftwareSecurityKey::new(6);
    repo.add_global_config(&format!(
        "[[review.reviewers]]\nname = \"Essam\"\nkey = {:?}\n",
        essam.public_key().to_openssh().unwrap()
    ));
    agent_writes(&repo, "Docs bot", "README");
    let core = repo.open();
    let attempt = trust::grant(&core, "Docs bot").unwrap();
    let signature = essam.sign_in(trust::NAMESPACE, attempt.encode().as_bytes(), true);
    let err = trust::record(&core, &trust_dir(&repo), &attempt, &signature).unwrap_err();
    assert!(err.to_string().contains("can't grant trust"), "{err}");

    // A copy of his grant placed by hand is ignored too.
    let dir = trust_dir(&repo);
    fs::create_dir_all(&dir).unwrap();
    fs::write(
        dir.join(&attempt.id),
        format!("{}{signature}", attempt.encode()),
    )
    .unwrap();
    assert!(!log_line(&repo).contains("trusted"));

    grant(&repo, &key, "Docs bot");
    assert!(log_line(&repo).contains("(trusted: Docs bot)"));
}

#[test]
fn files_changed_after_the_last_agent_edit_arent_trusted() {
    let repo = TestRepo::new();
    let key = repo.add_review_key();
    agent_writes(&repo, "Docs bot", "README");
    grant(&repo, &key, "Docs bot");
    assert!(log_line(&repo).contains("(trusted: Docs bot)"));

    // Remove the person's edit from the journal, as an agent could.
    repo.write("other", "person's work");
    repo.butter(&["status"]);
    let journals = repo.root.join(".butter/timelines");
    for entry in fs::read_dir(&journals).unwrap() {
        let path = entry.unwrap().path();
        let core = repo.open();
        let change = core
            .read_commit(&core.working_copy_commit_id().unwrap())
            .unwrap()
            .change_id;
        if path.file_name().unwrap().to_str() == Some(&change.to_letters()) {
            let events = butter_core::timeline::events(&core, &change).unwrap();
            let kept: Vec<_> = events
                .into_iter()
                .filter(|event| matches!(event.actor, butter_store::Actor::Agent(_)))
                .collect();
            fs::remove_file(&path).unwrap();
            butter_core::timeline::record(&core, &change, &kept).unwrap();
        }
    }
    assert!(!log_line(&repo).contains("trusted"), "{}", log_line(&repo));
}
