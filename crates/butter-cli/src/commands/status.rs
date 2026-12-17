use anyhow::Result;
use butter_core::diff::diff_trees;

use crate::ui;

/// Show the working copy's changes and its parent commits.
#[derive(clap::Args)]
pub struct Args {}

pub fn run(_args: Args) -> Result<()> {
    let repo = ui::open_repo()?;
    let commit_id = repo.working_copy_commit_id()?;
    let commit = repo.read_commit(&commit_id)?;
    let parent = repo.read_commit(&commit.parents[0])?;

    let changes = diff_trees(repo.store(), &parent.tree, &commit.tree)?;
    if changes.is_empty() {
        println!("The working copy has no changes.");
    } else {
        println!("Working copy changes:");
        for change in &changes {
            println!(
                "{} {}",
                change.status_letter(),
                String::from_utf8_lossy(&change.path)
            );
        }
    }
    println!(
        "Working copy  (@) : {}",
        ui::commit_line(&repo, &commit_id)?
    );
    for parent_id in &commit.parents {
        println!("Parent commit (@-): {}", ui::commit_line(&repo, parent_id)?);
    }
    Ok(())
}
