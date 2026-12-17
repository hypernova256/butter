//! `butter-review-signer`: signs butter reviews and trust grants with a key
//! only root can read, for people without a security key.
//!
//! Butter runs it through `pkexec`, and its polkit actions ask for the
//! person's own password every time (`auth_self`, never kept). Each user's
//! key is in `/var/lib/butter-review-keys/<uid>`, readable only by root, so
//! an agent running as the user can't sign without the password.
//!
//! Usage, as root through pkexec:
//!
//! - `public-key` prints the caller's public key, making the key if needed.
//! - `sign-review <change>`, `sign-trust <agent>`,
//!   `sign-redaction <change> <event>`, and
//!   `sign-unredaction <change> <event>` sign the statement on standard
//!   input.
//!
//! Each kind of statement has its own polkit action, and the arguments name
//! what's signed, so the password prompt shows them and the statement must
//! match them. A password typed to review one change can't sign a trust
//! grant or a review of another. It signs only butter's own statements, so
//! it can't sign anything else, such as an SSH login or a Git commit.

use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use rustix::fs::{Mode, OFlags};
use ssh_key::private::{Ed25519Keypair, PrivateKey};
use ssh_key::{HashAlg, LineEnding, SshSig};

const STATE_DIR: &str = "/var/lib/butter-review-keys";

/// The longest statement it signs. Real ones are a few hundred bytes.
const MAX_MESSAGE_LEN: u64 = 4096;

/// A kind of statement it signs.
struct Statement {
    /// The subcommand that signs it.
    command: &'static str,
    namespace: &'static str,
    header: &'static str,
    /// Its `key value` lines, in order.
    keys: &'static [&'static str],
    /// The keys whose values must equal the subcommand's arguments, in
    /// order, so the prompt shows what's signed.
    summary: &'static [&'static str],
}

const STATEMENTS: [Statement; 4] = [
    Statement {
        command: "sign-review",
        namespace: "butter-review",
        header: "butter review v1",
        keys: &[
            "change", "changes", "base", "commit", "reviewer", "email", "time",
        ],
        summary: &["change"],
    },
    Statement {
        command: "sign-trust",
        namespace: "butter-trust",
        header: "butter trust v1",
        keys: &["id", "agent", "issuer", "email", "time"],
        summary: &["agent"],
    },
    Statement {
        command: "sign-redaction",
        namespace: "butter-redact",
        header: "butter redaction v1",
        keys: &["change", "event", "reviewer", "time"],
        summary: &["change", "event"],
    },
    Statement {
        command: "sign-unredaction",
        namespace: "butter-unredact",
        header: "butter unredaction v1",
        keys: &[
            "change", "event", "rule", "start", "end", "reviewer", "time",
        ],
        summary: &["change", "event"],
    },
];

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("butter-review-signer: {message}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<(), String> {
    if !rustix::process::geteuid().is_root() {
        return Err("run me through pkexec".to_owned());
    }
    // pkexec sets this to the user who asked; nobody else can run this as
    // root without already being root.
    let uid: u32 = std::env::var("PKEXEC_UID")
        .ok()
        .and_then(|uid| uid.parse().ok())
        .ok_or("run me through pkexec")?;
    let args: Vec<String> = std::env::args().skip(1).collect();
    let dir = Path::new(STATE_DIR);
    let Some((command, summary)) = args.split_first() else {
        return Err(usage());
    };
    if command == "public-key" && summary.is_empty() {
        let key = load_or_create(dir, uid)?;
        let public = key
            .public_key()
            .to_openssh()
            .map_err(|err| err.to_string())?;
        println!("{public}");
        return Ok(());
    }
    let statement = STATEMENTS
        .iter()
        .find(|statement| statement.command == command)
        .ok_or_else(usage)?;
    let mut message = Vec::new();
    io::stdin()
        .take(MAX_MESSAGE_LEN + 1)
        .read_to_end(&mut message)
        .map_err(|err| format!("reading the statement: {err}"))?;
    check_statement(statement, summary, &message)?;
    let key =
        load(dir, uid)?.ok_or("you have no review key yet; run `butter review --setup` first")?;
    let signature = SshSig::sign(&key, statement.namespace, HashAlg::Sha512, &message)
        .and_then(|sig| sig.to_pem(LineEnding::LF))
        .map_err(|err| format!("signing: {err}"))?;
    io::stdout()
        .write_all(signature.as_bytes())
        .map_err(|err| err.to_string())
}

fn usage() -> String {
    let commands: Vec<String> = STATEMENTS
        .iter()
        .map(|statement| format!("{} {}", statement.command, statement.summary.join(" ")))
        .collect();
    format!(
        "usage: butter-review-signer public-key | {}",
        commands.join(" | ")
    )
}

/// Accepts only a complete statement of the expected kind, whose summary
/// fields are exactly `summary`.
fn check_statement(
    statement: &Statement,
    summary: &[String],
    message: &[u8],
) -> Result<(), String> {
    let invalid = || "that isn't the butter statement the prompt named".to_owned();
    if message.len() as u64 > MAX_MESSAGE_LEN || summary.len() != statement.summary.len() {
        return Err(invalid());
    }
    let text = std::str::from_utf8(message).map_err(|_| invalid())?;
    if text.contains(['\0', '\r']) {
        return Err(invalid());
    }
    let mut lines = text.strip_suffix('\n').ok_or_else(invalid)?.split('\n');
    if lines.next() != Some(statement.header) {
        return Err(invalid());
    }
    for key in statement.keys {
        let line = lines.next().ok_or_else(invalid)?;
        let value = line
            .strip_prefix(key)
            .and_then(|rest| rest.strip_prefix(' '))
            .ok_or_else(invalid)?;
        if let Some(at) = statement.summary.iter().position(|wanted| wanted == key)
            && summary[at] != value
        {
            return Err(invalid());
        }
    }
    match lines.next() {
        None => Ok(()),
        Some(_) => Err(invalid()),
    }
}

fn key_path(dir: &Path, uid: u32) -> PathBuf {
    dir.join(uid.to_string())
}

/// Reads a user's key, if they have one. The file must be a regular file
/// owned by this process's user, root when run through pkexec, and readable
/// by nobody else.
fn load(dir: &Path, uid: u32) -> Result<Option<PrivateKey>, String> {
    use std::os::unix::fs::MetadataExt;

    let path = key_path(dir, uid);
    let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let mut file = match rustix::fs::open(&path, flags, Mode::empty()) {
        Ok(fd) => File::from(fd),
        Err(rustix::io::Errno::NOENT) => return Ok(None),
        Err(err) => return Err(format!("opening {}: {err}", path.display())),
    };
    let metadata = file.metadata().map_err(|err| err.to_string())?;
    let owner = rustix::process::geteuid().as_raw();
    if !metadata.is_file() || metadata.uid() != owner || metadata.mode() & 0o077 != 0 {
        return Err(format!(
            "{} must be a file only root can read",
            path.display()
        ));
    }
    let mut seed = [0u8; 32];
    file.read_exact(&mut seed)
        .map_err(|err| format!("reading {}: {err}", path.display()))?;
    Ok(Some(PrivateKey::from(Ed25519Keypair::from_seed(&seed))))
}

/// Reads a user's key, making one first if they have none. The key is
/// written to a temporary file and moved into place without replacing
/// anything, so a crash never leaves a partial key.
fn load_or_create(dir: &Path, uid: u32) -> Result<PrivateKey, String> {
    if let Some(key) = load(dir, uid)? {
        return Ok(key);
    }
    create_private_dir(dir)?;
    let mut seed = [0u8; 32];
    getrandom::fill(&mut seed).map_err(|err| format!("getting random bytes: {err}"))?;
    let path = key_path(dir, uid);
    let temp = dir.join(format!(".{uid}.tmp"));
    let _ = fs::remove_file(&temp);
    let flags = OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let fd = rustix::fs::open(&temp, flags, Mode::RUSR | Mode::WUSR)
        .map_err(|err| format!("creating {}: {err}", temp.display()))?;
    let mut file = File::from(fd);
    file.write_all(&seed)
        .and_then(|()| file.sync_all())
        .map_err(|err| format!("writing {}: {err}", temp.display()))?;
    let placed = rustix::fs::renameat_with(
        rustix::fs::CWD,
        &temp,
        rustix::fs::CWD,
        &path,
        rustix::fs::RenameFlags::NOREPLACE,
    );
    match placed {
        Ok(()) => {
            File::open(dir)
                .and_then(|dir| dir.sync_all())
                .map_err(|err| err.to_string())?;
            Ok(PrivateKey::from(Ed25519Keypair::from_seed(&seed)))
        }
        // Another run made it first; use that one.
        Err(rustix::io::Errno::EXIST) => {
            let _ = fs::remove_file(&temp);
            load(dir, uid)?.ok_or_else(|| "the key disappeared".to_owned())
        }
        Err(err) => Err(format!("placing {}: {err}", path.display())),
    }
}

/// Makes `dir`, readable only by root.
fn create_private_dir(dir: &Path) -> Result<(), String> {
    use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};

    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
        .map_err(|err| format!("creating {}: {err}", dir.display()))?;
    let metadata = fs::symlink_metadata(dir).map_err(|err| err.to_string())?;
    if !metadata.is_dir() || metadata.uid() != rustix::process::geteuid().as_raw() {
        return Err(format!("{} isn't a directory root owns", dir.display()));
    }
    fs::set_permissions(dir, fs::Permissions::from_mode(0o700)).map_err(|err| err.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn check(command: &str, summary: &[&str], text: &str) -> bool {
        let statement = STATEMENTS.iter().find(|s| s.command == command).unwrap();
        let summary: Vec<String> = summary.iter().map(|value| value.to_string()).collect();
        check_statement(statement, &summary, text.as_bytes()).is_ok()
    }

    #[test]
    fn signs_only_the_statement_the_prompt_names() {
        let review = "butter review v1\nchange kmzt\nchanges ab\nbase cd\ncommit ef\n\
                      reviewer M\nemail m@x\ntime 1\n";
        assert!(check("sign-review", &["kmzt"], review));
        // Another change than the prompt showed.
        assert!(!check("sign-review", &["zzzz"], review));
        // A review offered as a trust grant, or a grant for another agent.
        assert!(!check("sign-trust", &["kmzt"], review));
        let grant = "butter trust v1\nid 0\nagent Docs bot\nissuer M\nemail m@x\ntime 1\n";
        assert!(check("sign-trust", &["Docs bot"], grant));
        assert!(!check("sign-trust", &["Other"], grant));
        // Extra, missing, or reordered lines.
        assert!(!check(
            "sign-trust",
            &["Docs bot"],
            &format!("{grant}extra\n")
        ));
        assert!(!check(
            "sign-review",
            &["kmzt"],
            &review.replace("base cd\n", "")
        ));
        assert!(!check(
            "sign-review",
            &["kmzt"],
            &review.replace("\nchange kmzt", "\nchange kmzt\r")
        ));
        let redaction = "butter redaction v1\nchange kmzt\nevent 3\nreviewer M\ntime 1\n";
        assert!(check("sign-redaction", &["kmzt", "3"], redaction));
        assert!(!check("sign-redaction", &["kmzt", "4"], redaction));
        assert!(!check("sign-review", &[], review));
    }

    #[test]
    fn makes_a_key_once_and_keeps_it_private() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let keys = dir.path().join("review-keys");
        assert!(load(&keys, 1000).unwrap().is_none());
        let made = load_or_create(&keys, 1000).unwrap();
        let again = load_or_create(&keys, 1000).unwrap();
        assert_eq!(made.public_key(), again.public_key());
        assert_ne!(
            load_or_create(&keys, 1001).unwrap().public_key(),
            made.public_key()
        );
        let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&keys), 0o700);
        assert_eq!(mode(&keys.join("1000")), 0o600);
    }
}
