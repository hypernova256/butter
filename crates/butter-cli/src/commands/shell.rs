use anyhow::Result;
use clap::{Subcommand, ValueEnum};

/// Set up butter in your shell.
#[derive(clap::Args)]
pub struct Args {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Print shell code that lets `butter w cd NAME` change directory.
    ///
    /// For bash or zsh, add `eval "$(butter shell init zsh)"` to your shell's
    /// config. For fish, add `butter shell init fish | source`. For nushell,
    /// save the output to a file and `source` it from your config.
    Init { shell: Shell },
}

#[derive(Clone, Copy, ValueEnum)]
enum Shell {
    Bash,
    Zsh,
    Fish,
    Nu,
}

pub fn run(args: Args) -> Result<()> {
    let Command::Init { shell } = args.command;
    let script = match shell {
        Shell::Bash | Shell::Zsh => include_str!("shell/posix.sh"),
        Shell::Fish => include_str!("shell/butter.fish"),
        Shell::Nu => include_str!("shell/butter.nu"),
    };
    print!("{script}");
    Ok(())
}
