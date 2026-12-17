use std::io::Write;

use anyhow::Result;
use butter_core::review;
use butter_core::revision::visible_commits;
use butter_store::ObjectId;

use crate::ui;

/// Show the commit history, newest first.
#[derive(clap::Args)]
pub struct Args {
    /// Show at most this many commits.
    #[arg(short = 'n', long)]
    limit: Option<usize>,
}

pub fn run(global: &ui::Global, args: Args) -> Result<()> {
    let repo = ui::open_repo(global)?;
    let working_copy = repo.working_copy_commit_id()?;
    let commits = visible_commits(&repo)?;
    let limit = args.limit.unwrap_or(usize::MAX);
    let mut out = ui::stdout();

    for (id, commit) in commits.iter().take(limit) {
        let marker = if *id == working_copy { '@' } else { '○' };
        writeln!(
            out,
            "{marker}  {} {} {} {}",
            ui::short_change_id(commit),
            ui::short_commit_id(id),
            ui::author(&commit.author),
            ui::format_time(&commit.committer.timestamp),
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
        let reviewed = if reviewers.is_empty() {
            String::new()
        } else {
            format!(" (reviewed by {})", reviewers.join(", "))
        };
        writeln!(out, "│  {empty}{}{reviewed}", ui::title(commit))?;
    }
    if commits.len() < limit {
        writeln!(out, "◆  {}", ui::commit_line(&repo, &ObjectId::ROOT)?)?;
    }
    out.flush()?;
    Ok(())
}
