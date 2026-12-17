use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{Context, Result, bail};
use butter_core::Repo;
use butter_core::diff::diff_trees;
use butter_core::review::{self, NAMESPACE, TrustRoot};
use butter_core::revision::resolve;

use crate::ui;

/// Sign a review of a commit with your security key.
///
/// The review covers the commit's exact changes, which are listed before you
/// sign, so editing them later makes the commit unreviewed again. Set your
/// key in the global config, and list the people whose reviews count,
/// including you, in /etc/butter/butter.toml:
///
///     [review]
///     key = "~/.ssh/id_ed25519_sk"
///
///     [[review.reviewers]]
///     name = "Mohammad"
///     key = "sk-ssh-ed25519@openssh.com AAAA..."
///
/// On a Mac without a security key, the Secure Enclave works too: see
/// `docs/design.md` in butter's repository.
#[derive(clap::Args)]
pub struct Args {
    /// The commit to review.
    #[arg(default_value = "@")]
    revision: String,
}

pub fn run(global: &ui::Global, args: Args) -> Result<()> {
    let repo = ui::open_repo(global)?;
    let id = resolve(&repo, &args.revision)?;
    let signer = Signer::check(&repo)?;

    let payload = review::payload(&repo, &id)?;
    let commit = repo.read_commit(&id)?;
    let line = ui::commit_line(&repo, &id)?;
    eprintln!("Reviewing {line}");
    let changes = diff_trees(repo.store(), &payload.base, &commit.tree)?;
    if changes.is_empty() {
        eprintln!("  (no changes)");
    }
    for change in &changes {
        eprintln!(
            "  {} {}",
            change.status_letter(),
            ui::printable_path(&change.path)
        );
    }
    // Don't hold the workspace while waiting for a touch.
    drop(repo);

    eprintln!("Touch your security key to sign the review of exactly these changes.");
    let signature = signer.sign(NAMESPACE, payload.encode().as_bytes())?;

    let repo = ui::open_repo_for_reading(global)?;
    let review = review::record(&repo, &payload, &signature)?;
    println!(
        "Reviewed {line} as {}",
        ui::printable(&review.reviewer.name)
    );
    Ok(())
}

/// Your review key, checked to be a security key that a trusted reviewer
/// holds, ready to sign with.
pub struct Signer {
    key_file: PathBuf,
    provider: Option<PathBuf>,
}

impl Signer {
    pub fn check(repo: &Repo) -> Result<Signer> {
        let Some(key_file) = review::key_file(repo) else {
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
                 made with `ssh-keygen -t ed25519-sk` or by your platform's keychain",
                key_file.display()
            );
        }
        let (reviewers, root) = review::trusted_reviewers(repo)?;
        match &root {
            TrustRoot::System => {}
            TrustRoot::User => eprintln!(
                "warning: trusted reviewers come from your own config, which agents running \
                 as you can change; list them in {} instead",
                review::SYSTEM_CONFIG
            ),
            TrustRoot::Insecure(why) => bail!("no reviewer is trusted: {why}"),
        }
        if !reviewers
            .iter()
            .any(|reviewer| reviewer.key.key_data() == key.key_data())
        {
            bail!(
                "your key isn't a trusted reviewer's; add it to `[[review.reviewers]]` with \
                 key = \"{}\"",
                key.to_openssh().unwrap_or_default()
            );
        }
        Ok(Signer {
            key_file,
            provider: repo.config().review.provider.clone(),
        })
    }

    /// Signs `message` in `namespace` with `ssh-keygen -Y sign`, which asks
    /// the security key, or the keychain behind the configured provider.
    pub fn sign(&self, namespace: &str, message: &[u8]) -> Result<String> {
        sign(&self.key_file, self.provider.as_deref(), namespace, message)
    }
}

/// Signs `message` with `ssh-keygen -Y sign`, which asks the security key,
/// or the keychain behind `provider`.
fn sign(
    key_file: &Path,
    provider: Option<&Path>,
    namespace: &str,
    message: &[u8],
) -> Result<String> {
    let mut command = Command::new("ssh-keygen");
    command
        .args(["-q", "-Y", "sign", "-n", namespace, "-f"])
        .arg(key_file)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit());
    if let Some(provider) = provider {
        command.env("SSH_SK_PROVIDER", provider);
    }
    let mut child = command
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
        bail!("ssh-keygen couldn't sign");
    }
    String::from_utf8(output.stdout).context("ssh-keygen's signature isn't text")
}
