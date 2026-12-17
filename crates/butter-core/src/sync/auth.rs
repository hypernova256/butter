//! Proving to a host which key is pushing: the client signs a statement
//! naming the host, the repository, and the host's challenge.

/// The SSH signature namespace for host authentication.
pub const NAMESPACE: &str = "butter-host-auth";

const HEADER: &str = "butter host auth v1";

/// What a client signs to start a session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Statement {
    /// The scheme, host, and port the client connected to, such as
    /// `https://toasty.sh`.
    pub origin: String,
    /// The repository's path on the host, such as `/essam/project`.
    pub repository: String,
    /// The host's challenge, as it sent it.
    pub challenge: String,
    /// The key's SHA-256 fingerprint, as OpenSSH prints it.
    pub key: String,
    /// Milliseconds since the Unix epoch.
    pub time: i64,
}

impl Statement {
    pub fn encode(&self) -> String {
        format!(
            "{HEADER}\nhost {}\nrepository {}\nchallenge {}\nkey {}\ntime {}\n",
            self.origin, self.repository, self.challenge, self.key, self.time
        )
    }
}
