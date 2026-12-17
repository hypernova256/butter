//! The filesystem watcher: a process per workspace that listens for file
//! changes, so a snapshot only looks at the paths that changed instead of
//! every file.
//!
//! A snapshot asks the watcher what changed since the token it saved last
//! time. The watcher answers with the paths and a new token, or says a full
//! scan is needed: when it started after that token, lost events, or saw
//! too much change to list. Before answering, it creates a cookie file in
//! the workspace and waits for the event, so every change made before the
//! question is in the answer.
//!
//! The watcher talks over a Unix socket in the workspace's private
//! `.butter/watch` directory, so only its owner can reach it. A workspace
//! too deep for a socket path uses a private directory in the user's
//! runtime directory instead.

mod client;
mod protocol;
mod server;

use std::path::{Path, PathBuf};

pub use client::{Answer, Status, query, status, stop};
pub use server::{Options, serve};

use crate::repo::Repo;
use crate::working_copy::{Recording, snapshot_with};

/// The watcher's directory inside a workspace's `.butter` directory.
const WATCH_DIR: &str = "watch";

/// The longest socket path every platform accepts.
const MAX_SOCKET_PATH: usize = 100;

/// Where the watcher stands in its stream of changes. A snapshot saves the
/// token it was answered with, and asks what changed since.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Token {
    /// The watcher process's random ID. A token from another process means
    /// a full scan.
    pub watcher: String,
    /// How many changes the watcher had seen.
    pub seq: u64,
}

fn watch_dir(workspace_dir: &Path) -> PathBuf {
    workspace_dir.join(WATCH_DIR)
}

/// The watcher's socket: in the workspace if its path is short enough for
/// a socket, or else named for the workspace in a private `butter`
/// directory in the user's runtime directory. `create` makes that
/// directory, for the watcher; commands only look.
fn socket_path(workspace_dir: &Path, create: bool) -> Option<PathBuf> {
    let path = watch_dir(workspace_dir).join("sock");
    if path.as_os_str().len() <= MAX_SOCKET_PATH {
        return Some(path);
    }
    let runtime = std::env::var_os("XDG_RUNTIME_DIR")
        .or_else(|| std::env::var_os("TMPDIR"))
        .map(PathBuf::from)?;
    let dir = runtime.join("butter");
    if create {
        let _ = crate::repo::create_private_dir_all(&dir);
    }
    if !is_private_dir(&dir) {
        return None;
    }
    let real = std::fs::canonicalize(workspace_dir).ok()?;
    let hash = blake3::hash(real.as_os_str().as_encoded_bytes()).to_hex();
    let path = dir.join(format!("{}.sock", &hash[..32]));
    (path.as_os_str().len() <= MAX_SOCKET_PATH).then_some(path)
}

/// Whether `dir` is a directory, not a symlink, that only this user can
/// reach, so nobody else can put a socket there.
fn is_private_dir(dir: &Path) -> bool {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    std::fs::symlink_metadata(dir).is_ok_and(|metadata| {
        metadata.is_dir()
            && metadata.uid() == rustix::process::geteuid().as_raw()
            && metadata.permissions().mode() & 0o077 == 0
    })
}

/// Snapshots the workspace at `root` once changes pause, recording the edit
/// as the workspace's agent's, or as the person's in a workspace without
/// one: with no hook to say who edited, that's the likeliest editor.
/// Returns `false` if a command is using the workspace, to try again later.
pub fn snapshot_settled(root: &Path, global_config: Option<&Path>) -> bool {
    let mut repo = match Repo::try_open(root, global_config) {
        Ok(Some(repo)) => repo,
        Ok(None) => return false,
        Err(_) => return true,
    };
    let editor = likely_editor(&repo);
    let _ = snapshot_with(&mut repo, Recording::edits_by(editor));
    true
}

/// Who most likely made edits no hook recorded: the workspace's agent, or
/// else the person.
pub fn likely_editor(repo: &Repo) -> butter_store::Actor {
    match repo
        .view()
        .workspaces
        .get(repo.workspace_name())
        .and_then(|workspace| workspace.agent.clone())
    {
        Some(agent) => butter_store::Actor::Agent(agent),
        None => crate::timeline::person(repo),
    }
}

/// Records that a watcher couldn't start in the workspace, so commands
/// don't keep starting one.
pub fn record_failure(workspace_dir: &Path, reason: &str) {
    let dir = watch_dir(workspace_dir);
    if crate::repo::create_private_dir_all(&dir).is_ok() {
        let _ = std::fs::write(dir.join("failed"), reason);
    }
}

/// Whether a watcher failed to start in the workspace within `within`.
pub fn failed_recently(workspace_dir: &Path, within: std::time::Duration) -> bool {
    std::fs::metadata(watch_dir(workspace_dir).join("failed"))
        .and_then(|metadata| metadata.modified())
        .ok()
        .and_then(|modified| modified.elapsed().ok())
        .is_some_and(|age| age < within)
}

#[cfg(test)]
mod tests;
