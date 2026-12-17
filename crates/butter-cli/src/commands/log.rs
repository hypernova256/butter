use anyhow::Result;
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

pub fn run(args: Args) -> Result<()> {
    let repo = ui::open_repo()?;
    let working_copy = repo.working_copy_commit_id()?;
    let commits = visible_commits(&repo)?;
    let limit = args.limit.unwrap_or(usize::MAX);

    for (id, commit) in commits.iter().take(limit) {
        let marker = if *id == working_copy { '@' } else { '○' };
        println!(
            "{marker}  {} {} {} {}",
            ui::short_change_id(commit),
            ui::short_commit_id(id),
            ui::author(&commit.author),
            ui::format_time(&commit.committer.timestamp),
        );
        let empty = if ui::is_empty(&repo, commit)? {
            "(empty) "
        } else {
            ""
        };
        println!("│  {empty}{}", ui::title(commit));
    }
    if commits.len() < limit {
        println!("◆  {}", ui::commit_line(&repo, &ObjectId::ROOT)?);
    }
    Ok(())
}
