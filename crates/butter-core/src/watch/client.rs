//! Asking a workspace's watcher what changed.

use std::io;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::Duration;

use super::protocol::{self, Request, Response};
use super::{Token, socket_path};

/// Longer than a watcher waits for its cookie, so it can answer a rescan
/// before this gives up.
const TIMEOUT: Duration = Duration::from_secs(5);

/// A watcher's answer to what changed.
#[derive(Debug, PartialEq, Eq)]
pub enum Answer {
    /// Only these paths, relative to the root, changed since the token
    /// asked about.
    Changes { token: Token, paths: Vec<Vec<u8>> },
    /// Anything may have changed: scan everything.
    Rescan { token: Token },
}

impl Answer {
    pub fn token(&self) -> &Token {
        match self {
            Answer::Changes { token, .. } | Answer::Rescan { token } => token,
        }
    }
}

/// A running watcher.
#[derive(Debug, PartialEq, Eq)]
pub struct Status {
    pub pid: u32,
    pub token: Token,
}

fn ask(workspace_dir: &Path, request: &Request) -> io::Result<Response> {
    let path = socket_path(workspace_dir, false)
        .ok_or_else(|| io::Error::other("the workspace's path is too long for a watcher"))?;
    let mut stream = UnixStream::connect(path)?;
    stream.set_read_timeout(Some(TIMEOUT))?;
    stream.set_write_timeout(Some(TIMEOUT))?;
    protocol::send(&mut stream, &request.encode())?;
    let answer = protocol::receive(&mut stream)?;
    Response::decode(&answer).map_err(|err| io::Error::other(err.0))
}

/// What changed in the workspace since `since`, or `None` if no watcher
/// answers. Without a token, the answer is always a rescan.
pub fn query(workspace_dir: &Path, since: Option<&Token>) -> Option<Answer> {
    let request = Request::Changes {
        since: since.cloned(),
    };
    match ask(workspace_dir, &request).ok()? {
        Response::Changes { token, paths } => Some(Answer::Changes { token, paths }),
        Response::Rescan { token } => Some(Answer::Rescan { token }),
        _ => None,
    }
}

/// The workspace's watcher, if one is running.
pub fn status(workspace_dir: &Path) -> Option<Status> {
    match ask(workspace_dir, &Request::Status).ok()? {
        Response::Status { pid, token } => Some(Status { pid, token }),
        _ => None,
    }
}

/// Asks the workspace's watcher to stop. Returns whether one was running.
pub fn stop(workspace_dir: &Path) -> bool {
    matches!(ask(workspace_dir, &Request::Stop), Ok(Response::Stopping))
}
