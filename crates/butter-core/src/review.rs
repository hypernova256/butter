//! Review attestations.
//!
//! A review is a short text payload naming a change and the exact changes it
//! makes, signed with an SSH security key. Butter only verifies signatures;
//! `ssh-keygen` makes them, so it talks to the security key.
//!
//! A review counts only if it's signed with a security key (`sk-ssh-ed25519`
//! or `sk-ecdsa-sha2-nistp256`), the signature says a person touched the key,
//! and the key is one of the reviewers in the global config. Any process
//! running as the user can sign with a plain SSH key, including an agent.
//!
//! Attestations are stored in `.butter/reviews/<changes>/<hash>`, where
//! `<changes>` is [`changes_id`] in hex and `<hash>` is the BLAKE3 hash of the
//! file, so each file is written once and never changes.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use butter_store::durable::{sync_dir, write_atomic};
use butter_store::{ChangeId, Commit, ObjectId};
use ssh_key::{Algorithm, PublicKey, SshSig};

use crate::diff::diff_trees;
use crate::error::{Error, Result, io_error};
use crate::repo::Repo;

/// The SSH signature namespace for reviews, so a review signature can't be
/// mistaken for any other kind of SSH signature, or the other way around.
pub const NAMESPACE: &str = "butter-review";

const PAYLOAD_HEADER: &str = "butter review v1";
const SIGNATURE_START: &str = "-----BEGIN SSH SIGNATURE-----";

/// The flag a security key sets in its signature when a person touched it.
const USER_PRESENT: u8 = 0x01;

/// The most read from an attestation file. Real ones are under 2 KiB.
const MAX_ATTESTATION_LEN: u64 = 64 << 10;

/// A person allowed to review, and the security key they sign with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reviewer {
    pub name: String,
    pub key: PublicKey,
}

/// What a person signs when they review a change.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Payload {
    pub change: ChangeId,
    /// The changes reviewed, from [`changes_id`].
    pub changes: [u8; 32],
    /// The commit the reviewer looked at. Informational: a rebase that keeps
    /// the changes keeps the review.
    pub commit: ObjectId,
    pub reviewer_name: String,
    pub reviewer_email: String,
    /// Milliseconds since the Unix epoch.
    pub time: i64,
}

impl Payload {
    pub fn encode(&self) -> String {
        format!(
            "{PAYLOAD_HEADER}\nchange {}\nchanges {}\ncommit {}\nreviewer {}\nemail {}\ntime {}\n",
            self.change.to_letters(),
            hex(&self.changes),
            self.commit.to_hex(),
            self.reviewer_name,
            self.reviewer_email,
            self.time,
        )
    }

    fn decode(text: &str) -> Option<Payload> {
        let mut lines = text.strip_suffix('\n')?.split('\n');
        if lines.next()? != PAYLOAD_HEADER {
            return None;
        }
        let mut field = |name: &str| lines.next()?.strip_prefix(name)?.strip_prefix(' ');
        let payload = Payload {
            change: ChangeId::from_letters(field("change")?)?,
            changes: from_hex(field("changes")?)?,
            commit: ObjectId::from_hex(field("commit")?)?,
            reviewer_name: field("reviewer")?.to_owned(),
            reviewer_email: field("email")?.to_owned(),
            time: field("time")?.parse().ok()?,
        };
        lines.next().is_none().then_some(payload)
    }
}

/// A review whose signature checked out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Review {
    pub payload: Payload,
    /// The reviewer whose key made the signature, from the config.
    pub reviewer: Reviewer,
}

/// Identifies the changes a commit makes to its first parent: each changed
/// path, with its kind and contents before and after. It doesn't depend on
/// the parent commit, so moving a commit onto a newer base keeps it, unless
/// the base changed one of the same files.
pub fn changes_id(repo: &Repo, commit: &Commit) -> Result<[u8; 32]> {
    let parent_tree = match commit.parents.first() {
        Some(parent) => repo.read_commit(parent)?.tree,
        None => crate::repo::empty_tree_id(),
    };
    let mut hasher = blake3::Hasher::new_derive_key("butter 2026 review changes v1");
    for change in diff_trees(repo.store(), &parent_tree, &commit.tree)? {
        hasher.update(&(change.path.len() as u64).to_be_bytes());
        hasher.update(&change.path);
        for side in [&change.before, &change.after] {
            match side {
                Some(entry) => {
                    hasher.update(&[1, entry.kind.tag()]);
                    hasher.update(entry.id.as_bytes());
                }
                None => {
                    hasher.update(&[0]);
                }
            }
        }
    }
    Ok(*hasher.finalize().as_bytes())
}

/// Whether `key` is a security key, which needs a touch to sign.
pub fn is_security_key(key: &PublicKey) -> bool {
    matches!(
        key.algorithm(),
        Algorithm::SkEd25519 | Algorithm::SkEcdsaSha2NistP256
    )
}

/// Builds the payload for reviewing `commit_id` now.
pub fn payload(repo: &Repo, commit_id: &ObjectId) -> Result<Payload> {
    if *commit_id == ObjectId::ROOT {
        return Err(Error::RootCommit);
    }
    let commit = repo.read_commit(commit_id)?;
    let me = repo.signature();
    for field in [&me.name, &me.email] {
        if field.contains(['\n', '\r']) {
            return Err(Error::Review(
                "your name and email can't contain line breaks".to_owned(),
            ));
        }
    }
    Ok(Payload {
        change: commit.change_id,
        changes: changes_id(repo, &commit)?,
        commit: *commit_id,
        reviewer_name: me.name,
        reviewer_email: me.email,
        time: me.timestamp.millis,
    })
}

/// Checks a signature over `payload`, made by `ssh-keygen -Y sign`, and
/// stores the attestation. Returns the review it records.
pub fn record(repo: &Repo, payload: &Payload, signature: &str) -> Result<Review> {
    let text = payload.encode();
    let review = verify(&text, signature, &reviewers(repo)?)?;
    let mut file = text.into_bytes();
    file.extend_from_slice(signature.trim_end().as_bytes());
    file.push(b'\n');

    let dir = reviews_dir(repo).join(hex(&payload.changes));
    let context = || format!("recording a review in {}", dir.display());
    let created = !dir.exists();
    fs::DirBuilder::new()
        .recursive(true)
        .create(&dir)
        .map_err(io_error(context()))?;
    if created {
        sync_dir(dir.parent().expect("has a parent")).map_err(io_error(context()))?;
    }
    let name = blake3::hash(&file).to_hex().to_string();
    write_atomic(&dir.join(name), &file).map_err(io_error(context()))?;
    Ok(review)
}

/// The reviews that cover `commit` and verify against the configured
/// reviewers, oldest first. Attestations that don't verify are skipped:
/// anyone who can write to the repository can add a file.
pub fn reviews(repo: &Repo, commit: &Commit) -> Result<Vec<Review>> {
    // Skips comparing trees in repositories without any reviews.
    if !reviews_dir(repo).exists() {
        return Ok(Vec::new());
    }
    let changes = changes_id(repo, commit)?;
    let dir = reviews_dir(repo).join(hex(&changes));
    let entries = match fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => return Err(io_error(format!("reading {}", dir.display()))(err)),
    };
    let reviewers = reviewers(repo)?;
    let mut found = Vec::new();
    for entry in entries {
        let entry = entry.map_err(io_error(format!("reading {}", dir.display())))?;
        let Some(file) = read_attestation(&entry.path()) else {
            continue;
        };
        let Some((text, signature)) = split_attestation(&file) else {
            continue;
        };
        let Ok(review) = verify(text, signature, &reviewers) else {
            continue;
        };
        if review.payload.changes == changes && review.payload.change == commit.change_id {
            found.push(review);
        }
    }
    found.sort_by_key(|review| review.payload.time);
    Ok(found)
}

fn read_attestation(path: &Path) -> Option<String> {
    use std::io::Read;
    let file = fs::File::open(path).ok()?;
    let mut text = String::new();
    file.take(MAX_ATTESTATION_LEN)
        .read_to_string(&mut text)
        .ok()?;
    Some(text)
}

/// Splits an attestation file into the payload and the armored signature.
/// Payload lines all start with a field name, so none can be the
/// signature's first line.
fn split_attestation(file: &str) -> Option<(&str, &str)> {
    let start = file.find(&format!("\n{SIGNATURE_START}"))? + 1;
    Some(file.split_at(start))
}

/// Checks that `signature` is a valid review signature over `text` by one of
/// `reviewers`, made with a security key a person touched.
pub fn verify(text: &str, signature: &str, reviewers: &[Reviewer]) -> Result<Review> {
    let invalid = |why: &str| Error::Review(format!("the review signature {why}"));
    let payload = Payload::decode(text).ok_or_else(|| invalid("covers an unknown payload"))?;
    let sig = SshSig::from_pem(signature.trim()).map_err(|_| invalid("isn't an SSH signature"))?;
    if sig.namespace() != NAMESPACE {
        return Err(invalid("isn't for butter reviews"));
    }
    let reviewer = reviewers
        .iter()
        .find(|reviewer| reviewer.key.key_data() == sig.public_key())
        .ok_or_else(|| invalid("was made with a key that isn't a reviewer's in your config"))?;
    if !is_security_key(&reviewer.key) {
        return Err(invalid("wasn't made with a security key"));
    }
    reviewer
        .key
        .verify(NAMESPACE, text.as_bytes(), &sig)
        .map_err(|_| invalid("doesn't match the review"))?;
    // A security key signature ends with a flags byte and a 4-byte counter.
    let bytes = sig.signature_bytes();
    let flags = bytes
        .len()
        .checked_sub(5)
        .map(|at| bytes[at])
        .ok_or_else(|| invalid("is too short"))?;
    if flags & USER_PRESENT == 0 {
        return Err(invalid("was made without touching the security key"));
    }
    Ok(Review {
        payload,
        reviewer: reviewer.clone(),
    })
}

/// Your review key file from the global config, with a leading `~/`
/// expanded.
pub fn key_file(repo: &Repo) -> Option<PathBuf> {
    let path = repo.config().review.key.as_ref()?;
    match (path.strip_prefix("~"), std::env::home_dir()) {
        (Ok(rest), Some(home)) => Some(home.join(rest)),
        _ => Some(path.clone()),
    }
}

/// The reviewers from the global config: yours first, then the others.
pub fn reviewers(repo: &Repo) -> Result<Vec<Reviewer>> {
    let review = &repo.config().review;
    let mut reviewers = Vec::new();
    if let Some(path) = key_file(repo) {
        let name = repo.config().user.name.clone().unwrap_or_default();
        reviewers.push(Reviewer {
            name,
            key: read_public_key(&path)?,
        });
    }
    for reviewer in &review.reviewers {
        let key = PublicKey::from_openssh(&reviewer.key).map_err(|err| {
            Error::Review(format!(
                "reviewer {:?}'s key isn't valid: {err}",
                reviewer.name
            ))
        })?;
        reviewers.push(Reviewer {
            name: reviewer.name.clone(),
            key,
        });
    }
    Ok(reviewers)
}

/// Reads the public key for `path`, which names either a public key file or
/// a private key file with a `.pub` file beside it.
pub fn read_public_key(path: &Path) -> Result<PublicKey> {
    let public = public_key_path(path);
    let text = fs::read_to_string(&public).map_err(io_error(format!(
        "reading your review key {}",
        public.display()
    )))?;
    PublicKey::from_openssh(text.trim()).map_err(|err| {
        Error::Review(format!(
            "{} isn't an SSH public key: {err}",
            public.display()
        ))
    })
}

fn public_key_path(path: &Path) -> PathBuf {
    if path.extension().is_some_and(|ext| ext == "pub") {
        path.to_owned()
    } else {
        let mut public = path.as_os_str().to_owned();
        public.push(".pub");
        PathBuf::from(public)
    }
}

fn reviews_dir(repo: &Repo) -> PathBuf {
    repo.repo_dir().join("reviews")
}

fn hex(bytes: &[u8; 32]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn from_hex(text: &str) -> Option<[u8; 32]> {
    if text.len() != 64 || !text.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
        return None;
    }
    let mut bytes = [0; 32];
    for (index, byte) in bytes.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&text[index * 2..index * 2 + 2], 16).ok()?;
    }
    Some(bytes)
}

/// A security key made in software, for tests. Its signatures verify like a
/// real key's, which is why butter only trusts the reviewer keys you list.
#[cfg(any(test, feature = "test-support"))]
pub mod test_support {
    use ed25519_dalek::Signer;
    use ssh_key::public::{Ed25519PublicKey, KeyData, SkEd25519};
    use ssh_key::{Algorithm, HashAlg, LineEnding, PublicKey, Signature, SshSig};

    use super::NAMESPACE;

    pub struct SoftwareSecurityKey(ed25519_dalek::SigningKey);

    impl SoftwareSecurityKey {
        pub fn new(seed: u8) -> Self {
            Self(ed25519_dalek::SigningKey::from_bytes(&[seed; 32]))
        }

        pub fn public_key(&self) -> PublicKey {
            let key = Ed25519PublicKey::from(&self.0.verifying_key());
            PublicKey::new(KeyData::SkEd25519(SkEd25519::new(key, "ssh:")), "")
        }

        /// Signs `message` in the `butter-review` namespace, as
        /// `ssh-keygen -Y sign` does, with the user-presence flag set or not.
        pub fn sign(&self, message: &[u8], touched: bool) -> String {
            self.sign_in(NAMESPACE, message, touched)
        }

        pub fn sign_in(&self, namespace: &str, message: &[u8], touched: bool) -> String {
            use ssh_key::sha2::{Digest, Sha256};

            let signed = SshSig::signed_data(namespace, HashAlg::Sha512, message).unwrap();
            let flags_and_counter = [u8::from(touched), 0, 0, 0, 1];
            let mut data = Sha256::digest("ssh:").to_vec();
            data.extend(flags_and_counter);
            data.extend(Sha256::digest(&signed));
            let mut bytes = self.0.sign(&data).to_bytes().to_vec();
            bytes.extend(flags_and_counter);
            let signature = Signature::new(Algorithm::SkEd25519, bytes).unwrap();
            SshSig::new(
                self.public_key().key_data().clone(),
                namespace,
                HashAlg::Sha512,
                signature,
            )
            .unwrap()
            .to_pem(LineEnding::LF)
            .unwrap()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::SoftwareSecurityKey;
    use super::*;
    use crate::rewrite::{describe, new_commit};
    use crate::working_copy::snapshot;

    struct Setup {
        _dir: tempfile::TempDir,
        root: PathBuf,
        repo: Repo,
        key: SoftwareSecurityKey,
    }

    /// A repository whose global config makes `key` your review key.
    fn setup() -> Setup {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("repo");
        fs::create_dir(&root).unwrap();
        let key = SoftwareSecurityKey::new(7);
        let public = dir.path().join("id_ed25519_sk.pub");
        fs::write(&public, key.public_key().to_openssh().unwrap()).unwrap();
        let global = dir.path().join("butter.toml");
        fs::write(
            &global,
            format!(
                "[user]\nname = \"Mohammad\"\nemail = \"m@example.com\"\n\
                 [review]\nkey = {:?}\n",
                dir.path().join("id_ed25519_sk")
            ),
        )
        .unwrap();
        let repo = Repo::init(&root, Some(&global)).unwrap();
        Setup {
            _dir: dir,
            root,
            repo,
            key,
        }
    }

    fn edit(setup: &mut Setup, path: &str, contents: &str) -> ObjectId {
        fs::write(setup.root.join(path), contents).unwrap();
        snapshot(&mut setup.repo).unwrap();
        setup.repo.working_copy_commit_id().unwrap()
    }

    fn review(setup: &Setup, commit: &ObjectId) -> Result<Review> {
        let payload = payload(&setup.repo, commit)?;
        let signature = setup.key.sign(payload.encode().as_bytes(), true);
        record(&setup.repo, &payload, &signature)
    }

    fn reviewed_by(setup: &Setup, commit: &ObjectId) -> Vec<String> {
        let commit = setup.repo.read_commit(commit).unwrap();
        reviews(&setup.repo, &commit)
            .unwrap()
            .into_iter()
            .map(|review| review.reviewer.name)
            .collect()
    }

    #[test]
    fn a_signed_review_covers_its_commit() {
        let mut setup = setup();
        let commit = edit(&mut setup, "a", "one");
        assert!(reviewed_by(&setup, &commit).is_empty());
        let review = review(&setup, &commit).unwrap();
        assert_eq!(review.payload.reviewer_name, "Mohammad");
        assert_eq!(reviewed_by(&setup, &commit), ["Mohammad"]);
    }

    #[test]
    fn editing_a_reviewed_change_makes_it_unreviewed() {
        let mut setup = setup();
        let commit = edit(&mut setup, "a", "one");
        review(&setup, &commit).unwrap();
        let edited = edit(&mut setup, "a", "two");
        assert!(reviewed_by(&setup, &edited).is_empty());
    }

    #[test]
    fn rewriting_a_parent_keeps_the_review() {
        let mut setup = setup();
        let parent = setup.repo.working_copy_commit_id().unwrap();
        new_commit(&mut setup.repo, String::new()).unwrap();
        let child = edit(&mut setup, "a", "one");
        review(&setup, &child).unwrap();

        describe(&mut setup.repo, parent, "Parent".to_owned()).unwrap();
        let rebased = setup.repo.working_copy_commit_id().unwrap();
        assert_ne!(rebased, child);
        assert_eq!(reviewed_by(&setup, &rebased), ["Mohammad"]);
    }

    #[test]
    fn rejects_signatures_that_dont_prove_a_person_reviewed() {
        let mut setup = setup();
        let commit = edit(&mut setup, "a", "one");
        let payload = payload(&setup.repo, &commit).unwrap();
        let text = payload.encode();
        let rejects = |signature: &str, why: &str| {
            let err = record(&setup.repo, &payload, signature).unwrap_err();
            assert!(err.to_string().contains(why), "{err}");
        };

        rejects(
            &setup.key.sign(text.as_bytes(), false),
            "without touching the security key",
        );
        rejects(
            &SoftwareSecurityKey::new(8).sign(text.as_bytes(), true),
            "isn't a reviewer's",
        );
        rejects(
            &setup.key.sign_in("git", text.as_bytes(), true),
            "isn't for butter reviews",
        );
        let other = text.clone() + "x";
        rejects(&setup.key.sign(other.as_bytes(), true), "doesn't match");
        rejects("not a signature", "isn't an SSH signature");
        assert!(reviewed_by(&setup, &commit).is_empty());
    }

    #[test]
    fn rejects_reviewer_keys_that_arent_security_keys() {
        use ssh_key::private::{Ed25519Keypair, PrivateKey};

        let private = PrivateKey::from(Ed25519Keypair::from_seed(&[9; 32]));
        let reviewers = [Reviewer {
            name: "Essam".to_owned(),
            key: private.public_key().clone(),
        }];
        let text = Payload::sample().encode();
        let sig = SshSig::sign(
            &private,
            NAMESPACE,
            ssh_key::HashAlg::Sha512,
            text.as_bytes(),
        )
        .unwrap()
        .to_pem(ssh_key::LineEnding::LF)
        .unwrap();
        let err = verify(&text, &sig, &reviewers).unwrap_err();
        assert!(
            err.to_string().contains("wasn't made with a security key"),
            "{err}"
        );
    }

    #[test]
    fn ignores_attestations_that_dont_verify() {
        let mut setup = setup();
        let commit = edit(&mut setup, "a", "one");
        review(&setup, &commit).unwrap();
        let dir = reviews_dir(&setup.repo);
        let changes_dir = fs::read_dir(&dir).unwrap().next().unwrap().unwrap().path();
        let file = fs::read_dir(&changes_dir)
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        let forged = fs::read_to_string(&file)
            .unwrap()
            .replace("reviewer Mohammad", "reviewer Essam");
        fs::write(&file, forged).unwrap();
        fs::write(changes_dir.join("junk"), "junk").unwrap();
        assert!(reviewed_by(&setup, &commit).is_empty());
    }

    #[test]
    fn payloads_round_trip() {
        let payload = Payload::sample();
        assert_eq!(Payload::decode(&payload.encode()), Some(payload.clone()));
        let extra = payload.encode() + "extra line\n";
        assert_eq!(Payload::decode(&extra), None);
        let upper = payload.encode().replace("changes ab", "changes AB");
        assert_eq!(Payload::decode(&upper), None);
    }

    impl Payload {
        fn sample() -> Payload {
            Payload {
                change: ChangeId::random(),
                changes: [0xab; 32],
                commit: ObjectId::ROOT,
                reviewer_name: "Essam".to_owned(),
                reviewer_email: "e@example.com".to_owned(),
                time: 1_700_000_000_000,
            }
        }
    }
}
