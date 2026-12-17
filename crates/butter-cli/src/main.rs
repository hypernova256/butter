use std::process::ExitCode;

use clap::Parser;

/// Version control for people and AI agents working together.
#[derive(Parser)]
#[command(name = "butter", version)]
struct Cli {}

fn main() -> ExitCode {
    let _cli = Cli::parse();
    ExitCode::SUCCESS
}
