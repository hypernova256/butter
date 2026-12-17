use anyhow::Result;
use butter_core::revision::resolve;
use butter_core::rewrite::describe;

use crate::ui;

/// Set a commit's description.
#[derive(clap::Args)]
pub struct Args {
    /// The commit to describe.
    #[arg(default_value = "@")]
    revision: String,

    /// The new description.
    #[arg(short, long)]
    message: String,
}

pub fn run(global: &ui::Global, args: Args) -> Result<()> {
    let mut repo = ui::open_repo(global)?;
    let id = resolve(&repo, &args.revision)?;
    let new_id = describe(&mut repo, id, args.message)?;
    if new_id == id {
        println!("Nothing changed.");
    } else {
        println!("Described {}", ui::commit_line(&repo, &new_id)?);
    }
    Ok(())
}
