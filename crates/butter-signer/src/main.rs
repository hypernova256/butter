//! `butter-review-signer`: signs butter reviews and trust grants with a key
//! only root can read, for people without a security key.
//!
//! Butter runs it through `pkexec`, and its polkit action asks for the
//! person's own password every time (`auth_self`, never kept). Each user's
//! key is in `/var/lib/butter/review-keys/<uid>`, readable only by root, so
//! an agent running as the user can't sign without the password.
//!
//! Usage, as root through pkexec:
//!
//! - `butter-review-signer public-key` prints the caller's public key,
//!   making the key first if needed.
//! - `butter-review-signer sign <namespace>` signs standard input.
//!
//! It signs only butter's own statements, so it can't be used to sign
//! anything else, such as an SSH login or a Git commit.

use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use rustix::fs::{Mode, OFlags};
use ssh_key::private::{Ed25519Keypair, PrivateKey};
use ssh_key::{HashAlg, LineEnding, SshSig};

const STATE_DIR: &str = "/var/lib/butter/review-keys";

/// The longest statement it signs. Real ones are a few hundred bytes.
const MAX_MESSAGE_LEN: u64 = 4096;

/// The namespaces it signs in, and how each statement must start.
const STATEMENTS: [(&str, &str); 2] = [
    ("butter-review", "butter review v1\n"),
    ("butter-trust", "butter trust v1\n"),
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
    match args
        .iter()
        .map(String::as_str)
        .collect::<Vec<_>>()
        .as_slice()
    {
        ["public-key"] => {
            let key = load_or_create(dir, uid)?;
            let public = key
                .public_key()
                .to_openssh()
                .map_err(|err| err.to_string())?;
            println!("{public}");
            Ok(())
        }
        ["sign", namespace] => {
            let mut message = Vec::new();
            io::stdin()
                .take(MAX_MESSAGE_LEN + 1)
                .read_to_end(&mut message)
                .map_err(|err| format!("reading the statement: {err}"))?;
            check_statement(namespace, &message)?;
            let key = load(dir, uid)?
                .ok_or("you have no review key yet; run `butter review --setup` first")?;
            let signature = SshSig::sign(&key, namespace, HashAlg::Sha512, &message)
                .and_then(|sig| sig.to_pem(LineEnding::LF))
                .map_err(|err| format!("signing: {err}"))?;
            io::stdout()
                .write_all(signature.as_bytes())
                .map_err(|err| err.to_string())
        }
        _ => Err("usage: butter-review-signer public-key | sign <namespace>".to_owned()),
    }
}

/// Accepts only butter's own statements, in their namespaces.
fn check_statement(namespace: &str, message: &[u8]) -> Result<(), String> {
    let (_, header) = STATEMENTS
        .iter()
        .find(|(known, _)| *known == namespace)
        .ok_or_else(|| format!("won't sign in namespace {namespace:?}"))?;
    let text = std::str::from_utf8(message).map_err(|_| "the statement isn't text")?;
    let valid = message.len() as u64 <= MAX_MESSAGE_LEN
        && text.starts_with(header)
        && text.ends_with('\n')
        && !text.contains(['\0', '\r']);
    if valid {
        Ok(())
    } else {
        Err("that isn't a butter statement".to_owned())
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

/// Reads a user's key, making one first if they have none.
fn load_or_create(dir: &Path, uid: u32) -> Result<PrivateKey, String> {
    if let Some(key) = load(dir, uid)? {
        return Ok(key);
    }
    create_private_dir(dir)?;
    let mut seed = [0u8; 32];
    getrandom::fill(&mut seed).map_err(|err| format!("getting random bytes: {err}"))?;
    let path = key_path(dir, uid);
    let flags = OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let fd = rustix::fs::open(&path, flags, Mode::RUSR | Mode::WUSR)
        .map_err(|err| format!("creating {}: {err}", path.display()))?;
    let mut file = File::from(fd);
    file.write_all(&seed)
        .and_then(|()| file.sync_all())
        .map_err(|err| format!("writing {}: {err}", path.display()))?;
    Ok(PrivateKey::from(Ed25519Keypair::from_seed(&seed)))
}

/// Makes `dir` and its parent, readable only by root.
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

    #[test]
    fn signs_only_butter_statements() {
        assert!(check_statement("butter-review", b"butter review v1\nchange x\n").is_ok());
        assert!(check_statement("butter-trust", b"butter trust v1\nid x\n").is_ok());
        // The right text in the wrong namespace, or any other namespace.
        assert!(check_statement("butter-trust", b"butter review v1\n").is_err());
        assert!(check_statement("git", b"butter review v1\n").is_err());
        assert!(check_statement("file", b"butter review v1\n").is_err());
        assert!(check_statement("butter-review", b"tree abc\n").is_err());
        assert!(check_statement("butter-review", b"butter review v1\nx\0\n").is_err());
        let long = format!("butter review v1\n{}\n", "x".repeat(5000));
        assert!(check_statement("butter-review", long.as_bytes()).is_err());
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
