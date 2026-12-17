use anyhow::Result;
use butter_core::trust;

use crate::commands::review::Signer;
use crate::ui;

/// Trust an agent's work so it doesn't need review.
///
/// A grant names an agent and applies in every repository. Commits whose
/// edits were all made by trusted agents show as trusted, not reviewed.
/// Agent names aren't proof of who did the work: any program running as you
/// can record events under a trusted name.
#[derive(clap::Args)]
pub struct Args {
    #[command(subcommand)]
    command: Command,
}

#[derive(clap::Subcommand)]
enum Command {
    /// Sign a grant trusting an agent, with your security key.
    Add {
        /// The agent's name, as `butter timeline` shows it.
        agent: String,
    },
    /// List the agents you trust.
    List,
    /// Stop trusting an agent.
    Remove {
        /// The agent's name.
        agent: String,
    },
}

pub fn run(global: &ui::Global, args: Args) -> Result<()> {
    let dir = trust::default_dir()?;
    match args.command {
        Command::Add { agent } => {
            let repo = ui::open_repo_for_reading(global)?;
            let signer = Signer::check(&repo)?;
            let grant = trust::grant(&repo, &agent)?;
            eprintln!(
                "{} a grant trusting {} in every repository.",
                signer.prompt(),
                ui::printable(&agent)
            );
            let signature =
                signer.sign(trust::NAMESPACE, &[&grant.agent], grant.encode().as_bytes())?;
            trust::record(&repo, &dir, &grant, &signature)?;
            println!("Trusted {}", ui::printable(&agent));
        }
        Command::List => {
            let repo = ui::open_repo_for_reading(global)?;
            let grants = trust::grants(&repo, &dir)?;
            if grants.is_empty() {
                println!("You don't trust any agents.");
            }
            for grant in grants {
                println!(
                    "{}  trusted by {} {}",
                    ui::printable(&grant.grant.agent),
                    ui::printable(&grant.issuer.name),
                    ui::format_time(&butter_store::Timestamp {
                        millis: grant.grant.time,
                        tz_offset_minutes: 0,
                    })
                );
            }
        }
        Command::Remove { agent } => {
            let count = trust::revoke(&dir, &agent)?;
            if count == 0 {
                println!("{} wasn't trusted.", ui::printable(&agent));
            } else {
                println!("Stopped trusting {}", ui::printable(&agent));
            }
        }
    }
    Ok(())
}
