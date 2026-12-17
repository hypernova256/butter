use std::io::Write;
use std::process::{Command, Stdio};

use anyhow::{Context, Result, bail};
use butter_core::review::{self, NAMESPACE};
use butter_core::revision::resolve;

use crate::ui;

/// Sign a review of a commit with your security key.
///
/// The review covers the commit's exact changes, so editing them later makes
/// the commit unreviewed again. Set your key in the global config:
///
///     [review]
///     key = "~/.ssh/id_ed25519_sk"
#[derive(clap::Args)]
pub struct Args {
    /// The commit to review.
    #[arg(default_value = "@")]
    revision: String,
}

pub fn run(global: &ui::Global, args: Args) -> Result<()> {
    let repo = ui::open_repo(global)?;
    let id = resolve(&repo, &args.revision)?;
    let Some(key_file) = review::key_file(&repo) else {
        bail!(
            "set your security key first: add `[review]` with \
             `key = \"~/.ssh/id_ed25519_sk\"` to {}",
            butter_core::config::global_config_path()
                .map(|path| path.display().to_string())
                .unwrap_or_else(|| "your global config".to_owned())
        );
    };
    let key = review::read_public_key(&key_file)?;
    if !review::is_security_key(&key) {
        bail!(
            "{} isn't a security key; reviews need an ed25519-sk or ecdsa-sk key, \
             made with `ssh-keygen -t ed25519-sk`",
            key_file.display()
        );
    }
    let payload = review::payload(&repo, &id)?;
    let line = ui::commit_line(&repo, &id)?;
    // Don't hold the workspace while waiting for a touch.
    drop(repo);

    eprintln!("Reviewing {line}");
    eprintln!("Touch your security key to sign.");
    let signature = sign(&key_file, payload.encode().as_bytes())?;

    let repo = ui::open_repo_for_reading(global)?;
    let review = review::record(&repo, &payload, &signature)?;
    println!(
        "Reviewed {line} as {}",
        ui::printable(&review.reviewer.name)
    );
    Ok(())
}

/// Signs `message` with `ssh-keygen -Y sign`, which asks the security key.
fn sign(key_file: &std::path::Path, message: &[u8]) -> Result<String> {
    let mut child = Command::new("ssh-keygen")
        .args(["-q", "-Y", "sign", "-n", NAMESPACE, "-f"])
        .arg(key_file)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .context("running ssh-keygen; is OpenSSH installed?")?;
    child
        .stdin
        .take()
        .expect("stdin is piped")
        .write_all(message)
        .context("sending the review to ssh-keygen")?;
    let output = child.wait_with_output().context("running ssh-keygen")?;
    if !output.status.success() {
        bail!("ssh-keygen couldn't sign the review");
    }
    String::from_utf8(output.stdout).context("ssh-keygen's signature isn't text")
}
