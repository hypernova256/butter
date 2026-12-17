mod commands;
mod ui;

use std::process::ExitCode;

use clap::{Parser, Subcommand};

/// Version control for people and AI agents working together.
#[derive(Parser)]
#[command(name = "butter", version)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    Describe(commands::describe::Args),
    Diff(commands::diff::Args),
    Init(commands::init::Args),
    Log(commands::log::Args),
    New(commands::new::Args),
    Status(commands::status::Args),
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let result = match cli.command {
        Command::Describe(args) => commands::describe::run(args),
        Command::Diff(args) => commands::diff::run(args),
        Command::Init(args) => commands::init::run(args),
        Command::Log(args) => commands::log::run(args),
        Command::New(args) => commands::new::run(args),
        Command::Status(args) => commands::status::run(args),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("error: {err:#}");
            ExitCode::FAILURE
        }
    }
}
