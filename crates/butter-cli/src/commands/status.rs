use std::io::Write;

use anyhow::Result;
use butter_core::diff::diff_trees;

use crate::ui;

/// Show the working copy's changes and its parent commits.
#[derive(clap::Args)]
pub struct Args {}

pub fn run(global: &ui::Global, _args: Args) -> Result<()> {
    let repo = ui::open_repo_to_read(global)?;
    let commit_id = repo.working_copy_commit_id()?;
    let commit = repo.read_commit(&commit_id)?;
    let parent = repo.read_commit(&commit.parents[0])?;
    let changes = diff_trees(repo.store(), &parent.tree, &commit.tree)?;

    let mut out = ui::stdout();
    if changes.is_empty() {
        writeln!(out, "The working copy has no changes.")?;
    } else {
        writeln!(out, "Working copy changes:")?;
        for change in &changes {
            let path = ui::printable_path(&change.path);
            writeln!(out, "{} {path}", change.status_letter())?;
        }
    }
    writeln!(
        out,
        "Working copy  (@) : {}",
        ui::commit_line(&repo, &commit_id)?
    )?;
    for parent_id in &commit.parents {
        writeln!(
            out,
            "Parent commit (@-): {}",
            ui::commit_line(&repo, parent_id)?
        )?;
    }
    out.flush()?;
    Ok(())
}
