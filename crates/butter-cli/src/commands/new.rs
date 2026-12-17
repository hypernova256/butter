use anyhow::Result;
use butter_core::rewrite::new_commit;

use crate::ui;

/// Start a new, empty commit on top of the working-copy commit.
#[derive(clap::Args)]
pub struct Args {
    /// The new commit's description.
    #[arg(short, long, default_value = "")]
    message: String,
}

pub fn run(global: &ui::Global, args: Args) -> Result<()> {
    let mut repo = ui::open_repo(global)?;
    let commit_id = new_commit(&mut repo, args.message)?;
    println!(
        "Working copy  (@) : {}",
        ui::commit_line(&repo, &commit_id)?
    );
    Ok(())
}
