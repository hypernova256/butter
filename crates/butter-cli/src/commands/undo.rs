use anyhow::Result;
use butter_core::operation::undo;

use crate::ui;

/// Undo the latest operation in this workspace. Run it again to undo the one
/// before.
#[derive(clap::Args)]
pub struct Args {}

pub fn run(global: &ui::Global, _args: Args) -> Result<()> {
    let mut repo = ui::open_repo(global)?;
    let undone = undo(&mut repo)?;
    let operation: butter_store::Operation = repo.store().read(&undone)?;
    println!(
        "Undid operation {}: {}",
        ui::short_commit_id(&undone),
        ui::printable(&operation.description)
    );
    let commit_id = repo.working_copy_commit_id()?;
    println!(
        "Working copy  (@) : {}",
        ui::commit_line(&repo, &commit_id)?
    );
    Ok(())
}
