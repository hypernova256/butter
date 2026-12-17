mod common;

use butter_core::redaction;
use butter_core::review::test_support::SoftwareSecurityKey;
use butter_store::EventKind;
use common::TestRepo;
use serde_json::{Value, json};

fn prompt(repo: &TestRepo, text: &str) {
    let payload = json!({
        "cwd": repo.root.to_str().unwrap(), "hook_event_name": "UserPromptSubmit", "prompt": text
    });
    let (ok, stderr) = repo.hook(&["claude-code"], &payload.to_string());
    assert!(ok && stderr.is_empty(), "{stderr}");
}

fn timeline(repo: &TestRepo) -> Vec<Value> {
    serde_json::from_str(&repo.butter(&["timeline", "--json"])).unwrap()
}

fn change(repo: &TestRepo) -> butter_store::ChangeId {
    let core = repo.open();
    core.read_commit(&core.working_copy_commit_id().unwrap())
        .unwrap()
        .change_id
}

/// The index of the first prompt event.
fn prompt_index(repo: &TestRepo) -> u64 {
    timeline(repo)
        .iter()
        .position(|event| event["kind"] == "prompt")
        .unwrap() as u64
}

#[test]
fn redacting_removes_the_text_from_the_journal_and_says_who() {
    let repo = TestRepo::new();
    let key = repo.add_review_key();
    prompt(&repo, "here is the customer's home address: 12 Elm St");
    let index = prompt_index(&repo);

    // A damaged copy kept for recovery also holds the text.
    let dir = repo.root.join(".butter/timelines");
    let letters = change(&repo).to_letters();
    std::fs::copy(
        dir.join(&letters),
        dir.join(format!("{letters}.damaged-abc")),
    )
    .unwrap();

    let core = repo.open();
    let statement = redaction::redaction(&core, &change(&repo), index).unwrap();
    let signature = key.sign_in(
        redaction::REDACT_NAMESPACE,
        statement.encode().as_bytes(),
        true,
    );
    redaction::redact(&core, &statement, &signature).unwrap();

    let journal = repo
        .root
        .join(".butter/timelines")
        .join(change(&repo).to_letters());
    let raw = std::fs::read(&journal).unwrap();
    let copies = std::fs::read_dir(journal.parent().unwrap())
        .unwrap()
        .filter(|entry| {
            let name = entry.as_ref().unwrap().file_name();
            name.to_string_lossy().contains(".damaged-")
        })
        .count();
    assert_eq!(copies, 0);
    assert!(!String::from_utf8_lossy(&raw).contains("Elm St"));
    let human = repo.butter(&["timeline"]);
    assert!(human.contains("redacted: removed by Test User"), "{human}");
    assert!(
        human.contains(&format!("redaction: event #{index} removed by Test User")),
        "{human}"
    );
    assert!(!human.contains("doesn't check out"), "{human}");
}

#[test]
fn unredacting_shows_a_finding_that_isnt_a_secret() {
    let repo = TestRepo::new();
    let key = repo.add_review_key();
    let token = ["ghp_8xZq2Lm4Rt7Vw1Ny5K", "b9Pc3Hd6Fj0Sg2Ue4A"].concat();
    prompt(&repo, &format!("the docs example token is {token}"));
    let index = prompt_index(&repo);
    assert!(!repo.butter(&["timeline"]).contains(&token));

    let core = repo.open();
    let statement =
        redaction::unredaction(&core, &change(&repo), index, "github-pat", &token).unwrap();
    // A signature from someone who isn't a reviewer doesn't count.
    let agent = SoftwareSecurityKey::new(9);
    let forged = agent.sign_in(
        redaction::UNREDACT_NAMESPACE,
        statement.encode().as_bytes(),
        true,
    );
    assert!(redaction::unredact(&core, &statement, &forged).is_err());
    assert!(!repo.butter(&["timeline"]).contains(&token));

    let signature = key.sign_in(
        redaction::UNREDACT_NAMESPACE,
        statement.encode().as_bytes(),
        true,
    );
    redaction::unredact(&core, &statement, &signature).unwrap();
    assert!(repo.butter(&["timeline"]).contains(&token));

    // Swapping another secret into the same place doesn't show it.
    let other = ["ghp_Q1w2E3r4T5y6U7i8O9", "p0A1s2D3f4G5h6J7k8"].concat();
    assert_eq!(other.len(), token.len());
    butter_core::timeline::rewrite(&core, &change(&repo), |events| {
        let event = &mut events[index as usize];
        event.kind = event
            .kind
            .clone()
            .without_text(&format!("the docs example token is {other}"));
        event.findings.clear();
        Ok(())
    })
    .unwrap();
    let human = repo.butter(&["timeline"]);
    assert!(!human.contains(&other), "{human}");
}

#[test]
fn forged_redactions_in_the_journal_are_flagged_and_ignored() {
    let repo = TestRepo::new();
    repo.add_review_key();
    let token = ["ghp_8xZq2Lm4Rt7Vw1Ny5K", "b9Pc3Hd6Fj0Sg2Ue4A"].concat();
    prompt(&repo, &format!("use {token}"));
    let index = prompt_index(&repo);
    let core = repo.open();
    let statement =
        redaction::unredaction(&core, &change(&repo), index, "github-pat", &token).unwrap();
    let forged = SoftwareSecurityKey::new(9).sign_in(
        redaction::UNREDACT_NAMESPACE,
        statement.encode().as_bytes(),
        true,
    );
    // Written straight into the journal, as an agent could.
    let marker = butter_store::Event {
        time: butter_core::repo::now(),
        actor: butter_core::timeline::person(&core),
        kind: EventKind::Unredaction {
            event: index,
            statement: format!("{}{forged}", statement.encode()),
        },
        findings: Vec::new(),
    };
    butter_core::timeline::record(&core, &change(&repo), &[marker]).unwrap();
    let human = repo.butter(&["timeline"]);
    assert!(!human.contains(&token), "{human}");
    assert!(human.contains("doesn't check out"), "{human}");
}

#[test]
fn redacting_needs_a_way_to_sign() {
    let repo = TestRepo::new();
    prompt(&repo, "hello");
    let stderr = repo.butter_fails(&["redact", "1"]);
    assert!(stderr.contains("set up a way to sign first"), "{stderr}");
}
