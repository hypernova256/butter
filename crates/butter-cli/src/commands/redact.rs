use anyhow::Result;
use butter_core::redaction;
use butter_core::revision::resolve;

use crate::commands::review::Signer;
use crate::ui;

/// Remove an event's text from a change's timeline, as a reviewer.
///
/// The text is deleted from the local timeline, and a signed note of who
/// removed it takes its place. Event numbers are shown by `butter timeline`.
#[derive(clap::Args)]
pub struct RedactArgs {
    /// The commit whose change's timeline to change.
    #[arg(short, long, default_value = "@")]
    revision: String,

    /// The event's number.
    event: u64,
}

/// Show a finding butter redacted, because it isn't a secret.
///
/// Needs a reviewer's signature, so an agent can't use it to reveal a real
/// secret.
#[derive(clap::Args)]
pub struct UnredactArgs {
    /// The commit whose change's timeline to change.
    #[arg(short, long, default_value = "@")]
    revision: String,

    /// The event's number.
    event: u64,

    /// The rule named in `[auto-redacted: <rule>]`.
    rule: String,

    /// Which of the rule's findings in the event, counting from 1, when it
    /// found more than one.
    #[arg(long)]
    which: Option<usize>,
}

pub fn redact(global: &ui::Global, args: RedactArgs) -> Result<()> {
    let repo = ui::open_repo_for_reading(global)?;
    let change = repo
        .read_commit(&resolve(&repo, &args.revision)?)?
        .change_id;
    let signer = Signer::check(&repo)?;
    let statement = redaction::redaction(&repo, &change, args.event)?;
    eprintln!("{} the removal of event #{}.", signer.prompt(), args.event);
    let signature = signer.sign(
        redaction::REDACT_NAMESPACE,
        &[&change.to_letters(), &args.event.to_string()],
        statement.encode().as_bytes(),
    )?;
    let redacted = redaction::redact(&repo, &statement, &signature)?;
    println!(
        "Removed event #{} as {}",
        args.event,
        ui::printable(&redacted.reviewer.name)
    );
    if redacted.copies > 0 {
        println!(
            "Also deleted {} old copies of the timeline that still held it.",
            redacted.copies
        );
    }
    Ok(())
}

pub fn unredact(global: &ui::Global, args: UnredactArgs) -> Result<()> {
    let repo = ui::open_repo_for_reading(global)?;
    let change = repo
        .read_commit(&resolve(&repo, &args.revision)?)?
        .change_id;
    let signer = Signer::check(&repo)?;
    let found = redaction::matches(&repo, &change, args.event, &args.rule)?;
    let matched = match (found.as_slice(), args.which) {
        ([], _) => anyhow::bail!(
            "rule {} found nothing in event #{}",
            ui::printable(&args.rule),
            args.event
        ),
        ([only], None) => only.clone(),
        (_, Some(which)) if (1..=found.len()).contains(&which) => found[which - 1].clone(),
        _ => {
            let mut message = format!(
                "rule {} found {} things in event #{}; choose one with --which:",
                ui::printable(&args.rule),
                found.len(),
                args.event
            );
            for (index, text) in found.iter().enumerate() {
                message.push_str(&format!("\n  {}: {}", index + 1, ui::printable(text)));
            }
            anyhow::bail!(message)
        }
    };
    let statement = redaction::unredaction(&repo, &change, args.event, &args.rule, &matched)?;
    eprintln!(
        "{} that this {} finding in event #{} isn't a secret:\n  {}",
        signer.prompt(),
        ui::printable(&args.rule),
        args.event,
        ui::printable(&matched)
    );
    let signature = signer.sign(
        redaction::UNREDACT_NAMESPACE,
        &[&change.to_letters(), &args.event.to_string(), &args.rule],
        statement.encode().as_bytes(),
    )?;
    let reviewer = redaction::unredact(&repo, &statement, &signature)?;
    println!(
        "Showing the {} finding in event #{}, as {}",
        ui::printable(&args.rule),
        args.event,
        ui::printable(&reviewer.name)
    );
    Ok(())
}
