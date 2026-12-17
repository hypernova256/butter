//! Remotes: names for hosts' repositories, kept in `.butter/remotes.toml`.
//!
//! Remotes are personal and never tracked: a shared file naming remotes
//! could send someone's pushes elsewhere.

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::net::ToSocketAddrs;
use std::path::PathBuf;

use butter_store::durable::write_atomic;
use butter_store::object::is_valid_workspace_name;
use serde::{Deserialize, Serialize};

use crate::error::{Error, Result, io_error};
use crate::repo::Repo;

const REMOTES_FILE: &str = "remotes.toml";

/// A repository on a host, as `docs/protocol.md` names it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BaseUrl {
    /// The whole URL, such as `https://toasty.sh/essam/project`.
    pub url: String,
    /// Its origin, as the WHATWG URL standard serializes it.
    pub origin: String,
    /// Its path, such as `/essam/project`, or empty for the host's root.
    pub path: String,
}

impl BaseUrl {
    /// Parses a base URL, refusing anything the protocol doesn't allow:
    /// plain HTTP except to this machine, user information, queries,
    /// fragments, and paths with `%`, empty, `.`, or `..` segments, or a
    /// trailing slash.
    pub fn parse(text: &str) -> Result<BaseUrl> {
        let invalid = |why: &str| Error::Sync(format!("{text:?} isn't a usable remote URL: {why}"));
        let url = url::Url::parse(text).map_err(|err| invalid(&err.to_string()))?;
        match url.scheme() {
            "https" => {}
            "http" if is_loopback(&url) => {}
            "http" => return Err(invalid("plain http is only allowed to this machine")),
            _ => return Err(invalid("it must start with https://")),
        }
        if !url.username().is_empty() || url.password().is_some() {
            return Err(invalid("it can't hold a user name or password"));
        }
        if url.query().is_some() || url.fragment().is_some() || text.contains(['?', '#']) {
            return Err(invalid("it can't have a query or fragment"));
        }
        // Checked on the text as written, since parsing normalizes dot
        // segments away.
        let after_scheme = text.split_once("://").map_or(text, |(_, rest)| rest);
        let raw_path = after_scheme.find('/').map_or("", |at| &after_scheme[at..]);
        if raw_path.contains('%') {
            return Err(invalid("its path can't contain %"));
        }
        if raw_path.ends_with('/') {
            return Err(invalid("its path can't end with /"));
        }
        if !raw_path.is_empty()
            && raw_path[1..]
                .split('/')
                .any(|segment| segment.is_empty() || segment == "." || segment == "..")
        {
            return Err(invalid("its path can't have empty, . or .. parts"));
        }
        let origin = url.origin().ascii_serialization();
        let path = url.path().trim_end_matches('/').to_owned();
        let canonical = format!("{origin}{path}");
        // One spelling per repository: parsing quietly rewrites things like
        // backslashes, spaces, and letter case, so the text must already be
        // in the form it parses to.
        if text != canonical {
            return Err(invalid(&format!("write it as {canonical}")));
        }
        Ok(BaseUrl {
            url: canonical,
            origin,
            path,
        })
    }

    /// The URL of an endpoint, such as `/butter/v1/info`.
    pub fn endpoint(&self, path: &str) -> String {
        format!("{}{path}", self.url)
    }
}

/// Whether `url`'s host is this machine: `localhost` or a loopback address,
/// with every address it resolves to a loopback address.
fn is_loopback(url: &url::Url) -> bool {
    let named = matches!(
        url.host(),
        Some(url::Host::Domain("localhost"))
            | Some(url::Host::Ipv4(std::net::Ipv4Addr::LOCALHOST))
            | Some(url::Host::Ipv6(std::net::Ipv6Addr::LOCALHOST))
    );
    if !named {
        return false;
    }
    let host = url.host_str().unwrap_or_default().trim_matches(['[', ']']);
    let port = url.port_or_known_default().unwrap_or(80);
    match (host, port).to_socket_addrs() {
        Ok(addresses) => {
            let addresses: Vec<_> = addresses.collect();
            !addresses.is_empty() && addresses.iter().all(|address| address.ip().is_loopback())
        }
        Err(_) => false,
    }
}

/// A remote's settings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteConfig {
    pub url: String,
    /// The SSH key to sign in with, if not the default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key: Option<PathBuf>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(default)]
struct RemotesFile {
    remotes: BTreeMap<String, RemoteConfig>,
}

fn remotes_path(repo: &Repo) -> PathBuf {
    repo.repo_dir().join(REMOTES_FILE)
}

/// Every remote, by name.
pub fn list(repo: &Repo) -> Result<BTreeMap<String, RemoteConfig>> {
    let path = remotes_path(repo);
    let text = match fs::read_to_string(&path) {
        Ok(text) => text,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(BTreeMap::new()),
        Err(err) => return Err(io_error(format!("reading {}", path.display()))(err)),
    };
    let file: RemotesFile = toml::from_str(&text)
        .map_err(|err| Error::Sync(format!("{} isn't valid: {err}", path.display())))?;
    Ok(file.remotes)
}

/// The remote named `name`.
pub fn get(repo: &Repo, name: &str) -> Result<RemoteConfig> {
    list(repo)?.remove(name).ok_or_else(|| {
        Error::Sync(format!(
            "there's no remote named {name:?}; add one with `butter remote add`"
        ))
    })
}

fn save(repo: &Repo, remotes: BTreeMap<String, RemoteConfig>) -> Result<()> {
    let path = remotes_path(repo);
    let text = toml::to_string(&RemotesFile { remotes })
        .map_err(|err| Error::Sync(format!("writing remotes: {err}")))?;
    write_atomic(&path, text.as_bytes()).map_err(io_error(format!("writing {}", path.display())))
}

/// Adds a remote. Its name follows the rules for workspace names.
pub fn add(repo: &Repo, name: &str, url: &str) -> Result<BaseUrl> {
    if !is_valid_workspace_name(name) {
        return Err(Error::Sync(format!(
            "{name:?} isn't a valid remote name; use up to 64 letters, digits, `.`, `_`, and `-`"
        )));
    }
    let base = BaseUrl::parse(url)?;
    let mut remotes = list(repo)?;
    if remotes.contains_key(name) {
        return Err(Error::Sync(format!(
            "a remote named {name:?} already exists"
        )));
    }
    remotes.insert(
        name.to_owned(),
        RemoteConfig {
            url: base.url.clone(),
            key: None,
        },
    );
    save(repo, remotes)?;
    Ok(base)
}

/// Fails if remote `name` was removed, or now has another URL than `url`,
/// since a command started talking to it. Check under the remote's lock.
pub(crate) fn check_unchanged(repo: &Repo, name: &str, url: &str) -> Result<()> {
    let same = list(repo)?
        .get(name)
        .and_then(|config| BaseUrl::parse(&config.url).ok())
        .is_some_and(|base| base.url == url);
    if !same {
        return Err(Error::Sync(format!(
            "remote {name:?} was removed or changed while this ran; run it again"
        )));
    }
    Ok(())
}

/// Removes a remote and its bookmarks. Returns the upload bookmarks an
/// interrupted push left on it, which nothing will delete now.
pub fn remove(repo: &mut Repo, name: &str) -> Result<Vec<String>> {
    // Taking the remote's lock below while holding the workspace's could
    // deadlock with a push, which takes them the other way round.
    repo.while_unlocked(|repo| remove_unlocked(repo, name))
}

fn remove_unlocked(repo: &mut Repo, name: &str) -> Result<Vec<String>> {
    let mut remotes = list(repo)?;
    if remotes.remove(name).is_none() {
        return Err(Error::Sync(format!("there's no remote named {name:?}")));
    }
    save(repo, remotes)?;
    let leftover = super::push::forget_remote(repo, name)?;
    // A push or fetch may have recorded bookmarks for it while this waited.
    repo.reload()?;
    if repo.view().remote_bookmarks.contains_key(name) {
        repo.transact_relocking(format!("remove remote {name}"), None, |view| {
            view.remote_bookmarks.remove(name);
            Ok(())
        })?;
    }
    Ok(leftover)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base_urls_follow_the_protocol_rules() {
        let base = BaseUrl::parse("https://toasty.sh/essam/project").unwrap();
        assert_eq!(base.origin, "https://toasty.sh");
        assert_eq!(base.path, "/essam/project");
        assert_eq!(
            base.endpoint("/butter/v1/info"),
            "https://toasty.sh/essam/project/butter/v1/info"
        );
        assert_eq!(
            BaseUrl::parse("https://host.example:8443/r")
                .unwrap()
                .origin,
            "https://host.example:8443"
        );
        let err = BaseUrl::parse("https://Toasty.SH/essam/project").unwrap_err();
        assert!(
            err.to_string()
                .contains("write it as https://toasty.sh/essam/project"),
            "{err}"
        );
        assert!(BaseUrl::parse("http://localhost:8080/r").is_ok());
        assert!(BaseUrl::parse("http://127.0.0.1/r").is_ok());

        for bad in [
            "http://toasty.sh/r",
            "ftp://toasty.sh/r",
            "https://me:pw@toasty.sh/r",
            "https://toasty.sh/r?x=1",
            "https://toasty.sh/r#x",
            "https://toasty.sh/r/",
            "https://toasty.sh/a//b",
            "https://toasty.sh/a/./b",
            "https://toasty.sh/a/../b",
            "https://toasty.sh/a%2Fb",
            "toasty.sh/r",
            "https://host.example:443/r",
            "https://toasty.sh/a\\..\\b",
            "https://toasty.sh/a b",
            "https://toasty.sh\\@evil.example/x",
            "https://toasty.sh/a\tb",
        ] {
            assert!(BaseUrl::parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn remotes_are_kept_in_butters_directory() {
        let dir = tempfile::tempdir().unwrap();
        let mut repo = Repo::init(dir.path(), None).unwrap();
        add(&repo, "origin", "https://toasty.sh/essam/project").unwrap();
        assert!(add(&repo, "origin", "https://toasty.sh/x").is_err());
        assert!(add(&repo, "../evil", "https://toasty.sh/x").is_err());
        assert_eq!(
            get(&repo, "origin").unwrap().url,
            "https://toasty.sh/essam/project"
        );
        remove(&mut repo, "origin").unwrap();
        assert!(list(&repo).unwrap().is_empty());
    }
}
