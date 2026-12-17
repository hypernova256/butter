use std::io::Write;

use anyhow::Result;
use clap::Subcommand;

use crate::ui;

/// Inspect the operation log.
#[derive(clap::Args)]
pub struct Args {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Show the operation log, newest first.
    Log {
        /// Show at most this many operations.
        #[arg(short = 'n', long)]
        limit: Option<usize>,
    },
}

pub fn run(global: &ui::Global, args: Args) -> Result<()> {
    match args.command {
        Command::Log { limit } => log(global, limit),
    }
}

fn log(global: &ui::Global, limit: Option<usize>) -> Result<()> {
    let repo = ui::open_repo(global)?;
    let operations = butter_core::operation::log(&repo)?;
    let mut out = ui::stdout();
    for (index, (id, operation)) in operations
        .iter()
        .take(limit.unwrap_or(usize::MAX))
        .enumerate()
    {
        let marker = if index == 0 { '@' } else { '○' };
        writeln!(
            out,
            "{marker}  {} {}@{} {}",
            ui::short_commit_id(id),
            ui::printable(&operation.user),
            ui::printable(&operation.host),
            ui::format_time(&operation.time),
        )?;
        writeln!(out, "│  {}", ui::printable(&operation.description))?;
    }
    out.flush()?;
    Ok(())
}
