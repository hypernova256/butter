use std::io::Write;

use anyhow::Result;
use butter_core::review;
use butter_core::revision::visible_commits;
use butter_core::{Repo, timeline, trust};
use butter_store::Commit;
use butter_store::ObjectId;

use crate::ui;

/// Show the commit history, newest first.
#[derive(clap::Args)]
pub struct Args {
    /// Show at most this many commits.
    #[arg(short = 'n', long)]
    limit: Option<usize>,
}

/// The bookmarks pointing at `id`, local ones first, as ` main main@origin`.
fn bookmarks_at(repo: &Repo, id: &ObjectId) -> String {
    let view = repo.view();
    let local = view
        .bookmarks
        .iter()
        .filter(|(_, target)| *target == id)
        .map(|(name, _)| ui::printable(name));
    let remote = view.remote_bookmarks.iter().flat_map(|(remote, marks)| {
        marks
            .iter()
            .filter(|(_, target)| *target == id)
            .map(move |(name, _)| format!("{}@{}", ui::printable(name), ui::printable(remote)))
    });
    local.chain(remote).map(|name| format!(" {name}")).collect()
}

/// The trusted agents who made every edit in `commit`, if they all are.
fn trusted_agents(
    repo: &Repo,
    commit: &Commit,
    grants: &[trust::TrustedGrant],
) -> Result<Option<Vec<String>>> {
    if grants.is_empty() {
        return Ok(None);
    }
    let events = timeline::events(repo, &commit.change_id)?;
    Ok(trust::trusted_agents(&events, grants, &commit.tree)
        .map(|agents| agents.iter().map(|agent| ui::printable(agent)).collect()))
}

pub fn run(global: &ui::Global, args: Args) -> Result<()> {
    let repo = ui::open_repo_to_read(global)?;
    let working_copy = repo.working_copy_commit_id()?;
    let commits = visible_commits(&repo)?;
    let limit = args.limit.unwrap_or(usize::MAX);
    let grants = trust::grants(&repo, &trust::default_dir()?)?;
    let mut out = ui::stdout();
    let mut marked = false;

    for (id, commit) in commits.iter().take(limit) {
        let marker = if *id == working_copy { '@' } else { '○' };
        writeln!(
            out,
            "{marker}  {} {} {} {}{}",
            ui::short_change_id(commit),
            ui::short_commit_id(id),
            ui::author(&commit.author),
            ui::format_time(&commit.committer.timestamp),
            bookmarks_at(&repo, id),
        )?;
        let empty = if ui::is_empty(&repo, commit)? {
            "(empty) "
        } else {
            ""
        };
        let mut reviewers: Vec<String> = Vec::new();
        for review in review::reviews(&repo, commit)? {
            let mut name = ui::printable(&review.reviewer.name);
            if review.moved {
                name.push_str(" before a rebase");
            }
            if !reviewers.contains(&name) {
                reviewers.push(name);
            }
        }
        let reviewed = if !reviewers.is_empty() {
            format!(" (reviewed by {})", reviewers.join(", "))
        } else if let Some(agents) = trusted_agents(&repo, commit, &grants)? {
            format!(" (trusted: {})", agents.join(", "))
        } else {
            String::new()
        };
        marked |= !reviewed.is_empty();
        writeln!(out, "│  {empty}{}{reviewed}", ui::title(commit))?;
    }
    if commits.len() < limit {
        writeln!(out, "◆  {}", ui::commit_line(&repo, &ObjectId::ROOT)?)?;
    }
    out.flush()?;
    match review::trust_root() {
        review::TrustRoot::Insecure(why) => {
            eprintln!("warning: no reviews or grants count: {why}");
        }
        review::TrustRoot::User if marked => eprintln!(
            "warning: reviews and grants are checked against reviewers in your own config, \
             which agents running as you can change; list them in {}",
            review::SYSTEM_CONFIG
        ),
        _ => {}
    }
    Ok(())
}
