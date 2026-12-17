use anyhow::Result;
use butter_core::bookmark;
use butter_core::revision::resolve;

use crate::ui;

/// Name commits, to share or track a line of work.
#[derive(clap::Args)]
pub struct Args {
    #[command(subcommand)]
    command: Command,
}

#[derive(clap::Subcommand)]
enum Command {
    /// Point a bookmark at a commit, creating it if needed.
    Set {
        /// The bookmark's name, such as `main` or `feature/parser`.
        name: String,
        /// The commit to point it at.
        #[arg(short, long, default_value = "@")]
        revision: String,
    },
    /// Delete a bookmark.
    Delete {
        /// The bookmark's name.
        name: String,
    },
    /// List bookmarks, and each remote's bookmarks.
    List,
}

pub fn run(global: &ui::Global, args: Args) -> Result<()> {
    match args.command {
        Command::Set { name, revision } => {
            let mut repo = ui::open_repo(global)?;
            let target = resolve(&repo, &revision)?;
            let previous = bookmark::set(&mut repo, &name, target)?;
            let verb = match previous {
                None => "Created",
                Some(previous) if previous == target => "Kept",
                Some(_) => "Moved",
            };
            println!(
                "{verb} {} at {}",
                ui::printable(&name),
                ui::commit_line(&repo, &target)?
            );
        }
        Command::Delete { name } => {
            let mut repo = ui::open_repo(global)?;
            let target = bookmark::delete(&mut repo, &name)?;
            println!(
                "Deleted {}, which pointed at {}",
                ui::printable(&name),
                ui::commit_line(&repo, &target)?
            );
        }
        Command::List => {
            let repo = ui::open_repo_for_reading(global)?;
            let view = repo.view();
            for (name, target) in &view.bookmarks {
                println!(
                    "{}: {}",
                    ui::printable(name),
                    ui::commit_line(&repo, target)?
                );
            }
            for (remote, marks) in &view.remote_bookmarks {
                for (name, target) in marks {
                    println!(
                        "{}@{}: {}",
                        ui::printable(name),
                        ui::printable(remote),
                        ui::commit_line(&repo, target)?
                    );
                }
            }
        }
    }
    Ok(())
}
