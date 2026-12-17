use anyhow::Result;
use butter_core::operation::redo;

use crate::ui;

/// Redo the latest undo in this workspace.
#[derive(clap::Args)]
pub struct Args {}

pub fn run(global: &ui::Global, _args: Args) -> Result<()> {
    let mut repo = ui::open_repo(global)?;
    let undo_id = redo(&mut repo)?;
    let undo: butter_store::Operation = repo.store().read(&undo_id)?;
    println!(
        "Redid what operation {} undid: {}",
        ui::short_commit_id(&undo_id),
        ui::printable(&undo.description)
    );
    let commit_id = repo.working_copy_commit_id()?;
    println!(
        "Working copy  (@) : {}",
        ui::commit_line(&repo, &commit_id)?
    );
    Ok(())
}
