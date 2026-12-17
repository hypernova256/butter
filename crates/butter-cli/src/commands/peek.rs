use std::io::Write;

use anyhow::Result;
use butter_core::diff::diff_trees;
use butter_core::working_copy::snapshot;
use butter_core::workspace;

use super::diff::write_changes;
use crate::ui;

/// Show what another workspace is changing, without moving into it.
#[derive(clap::Args)]
pub struct Args {
    /// The workspace to look at.
    workspace: String,

    /// Show the full diff instead of listing changed files.
    #[arg(short, long)]
    diff: bool,
}

pub fn run(global: &ui::Global, args: Args) -> Result<()> {
    let mut repo = ui::open_repo(global)?;
    let path = workspace::path(&repo, &args.workspace)?;

    // Record the workspace's latest files, unless a command is using it.
    let mut stale = false;
    if args.workspace != repo.workspace_name() {
        match repo.try_open_other(&path)? {
            Some(mut other) => {
                snapshot(&mut other)?;
                drop(other);
                repo.reload()?;
            }
            None => stale = true,
        }
    }

    let commit_id = repo.workspace_commit(&args.workspace)?;
    let commit = repo.read_commit(&commit_id)?;
    let parent_tree = match commit.parents.first() {
        Some(parent) => repo.read_commit(parent)?.tree,
        None => commit.tree,
    };
    let changes = diff_trees(repo.store(), &parent_tree, &commit.tree)?;

    let mut out = ui::stdout();
    writeln!(
        out,
        "Workspace {}: {}",
        args.workspace,
        ui::commit_line(&repo, &commit_id)?
    )?;
    if let Some(agent) = &repo.view().workspaces[&args.workspace].agent {
        writeln!(out, "Agent: {}", ui::agent(agent))?;
    }
    if stale {
        writeln!(
            out,
            "A command is running there, so this shows its last recorded state."
        )?;
    }
    if changes.is_empty() {
        writeln!(out, "No changes.")?;
    } else {
        write_changes(&mut out, &repo, &changes, !args.diff)?;
    }
    out.flush()?;
    Ok(())
}
