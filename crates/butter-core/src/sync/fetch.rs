//! Fetching: bringing a remote's bookmarks, and the commits and reviews
//! that go with them, into the local repository.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::Read;

use butter_store::ObjectId;
use butter_store::object::{EntryKind, ObjectKind, StoredObject};
use butter_store::pack::{self, Entry, PackError};
use butter_store::{Commit, Tree};

use super::client::Client;
use crate::error::{Error, Result};
use crate::repo::Repo;
use crate::review;

/// The most objects accepted in one fetch.
const MAX_FETCH_OBJECTS: u64 = 100_000_000;

/// The most commit IDs sent as `wants` or `haves`, and change IDs as
/// `reviews_for`, in one request.
const MAX_WANTS: usize = 1000;
const MAX_HAVES: usize = 256;
const MAX_REVIEWS_FOR: usize = 10_000;

/// The most reviews kept for one change from a fetch.
const MAX_REVIEWS_PER_CHANGE: usize = 100;

/// What a fetch did.
#[derive(Debug, Default)]
pub struct Fetched {
    /// Each remote bookmark that changed: its name, where it was, and where
    /// it is now.
    pub moved: Vec<Moved>,
    pub objects: usize,
    pub reviews: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Moved {
    pub name: String,
    pub old: Option<ObjectId>,
    pub new: Option<ObjectId>,
    /// Whether the new commit doesn't descend from the old one, meaning the
    /// host rewrote or replaced history.
    pub forced: bool,
}

/// The pack's limits for a fetch: no total, since a repository can be
/// large, but limits on each part.
fn fetch_limits() -> pack::Limits {
    pack::Limits {
        max_pack_bytes: u64::MAX,
        max_object_bytes: 64 << 20,
        max_pack_objects: MAX_FETCH_OBJECTS,
        max_timeline_bytes: 16 << 20,
    }
}

/// Fetches every bookmark of `remote`, recording them as its bookmarks.
/// Local bookmarks and working copies never move.
pub fn fetch(repo: &mut Repo, remote: &str, client: &Client) -> Result<Fetched> {
    let bookmarks = client.bookmarks()?;
    let view = repo.view();
    let before = view
        .remote_bookmarks
        .get(remote)
        .cloned()
        .unwrap_or_default();

    let mut wants: Vec<ObjectId> = bookmarks
        .values()
        .copied()
        .filter(|id| !repo.store().contains(id))
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    wants.sort();
    let haves: Vec<ObjectId> = before
        .values()
        .chain(view.bookmarks.values())
        .copied()
        .filter(|id| repo.store().contains(id))
        .collect::<HashSet<_>>()
        .into_iter()
        .take(MAX_HAVES)
        .collect();
    let reviews_for = reviews_wanted(repo)?;

    let mut fetched = Fetched::default();
    // An empty want list still asks for reviews made since the last fetch.
    let batches: Vec<&[ObjectId]> = if wants.is_empty() {
        vec![&[]]
    } else {
        wants.chunks(MAX_WANTS).collect()
    };
    for batch in batches {
        let pack = client.fetch(batch, &haves, &reviews_for)?;
        let received = receive(repo, pack, batch).inspect_err(|_| repo.store().discard_staged())?;
        fetched.objects += received.objects;
        fetched.reviews += received.reviews;
    }
    for want in &wants {
        if !repo.store().contains(want) {
            return Err(Error::Sync(format!(
                "the host didn't send commit {}, which a bookmark points to",
                want.to_hex()
            )));
        }
    }

    for (name, new) in &bookmarks {
        let old = before.get(name).copied();
        if old != Some(*new) {
            let forced = match old {
                Some(old) => !is_ancestor(repo, &old, new)?,
                None => false,
            };
            fetched.moved.push(Moved {
                name: name.clone(),
                old,
                new: Some(*new),
                forced,
            });
        }
    }
    for (name, old) in &before {
        if !bookmarks.contains_key(name) {
            fetched.moved.push(Moved {
                name: name.clone(),
                old: Some(*old),
                new: None,
                forced: false,
            });
        }
    }
    if !fetched.moved.is_empty() {
        repo.transact(format!("fetch from {remote}"), None, |view| {
            if bookmarks.is_empty() {
                view.remote_bookmarks.remove(remote);
            } else {
                view.remote_bookmarks
                    .insert(remote.to_owned(), bookmarks.clone());
            }
            Ok(())
        })?;
    } else {
        repo.store().flush()?;
    }
    Ok(fetched)
}

/// The changes whose reviews to ask for: those of visible commits, newest
/// first, so reviews made after a commit was pushed come back.
fn reviews_wanted(repo: &Repo) -> Result<Vec<String>> {
    let mut changes = Vec::new();
    let mut seen = HashSet::new();
    for (_, commit) in crate::revision::visible_commits(repo)? {
        if changes.len() == MAX_REVIEWS_FOR {
            break;
        }
        if seen.insert(commit.change_id) {
            changes.push(commit.change_id.to_letters());
        }
    }
    Ok(changes)
}

/// What [`receive`] stored.
#[derive(Debug, Default)]
pub(crate) struct Received {
    pub objects: usize,
    pub reviews: usize,
}

/// The objects an object refers to, with the kind each must have.
pub(crate) fn references(kind: ObjectKind, body: &[u8]) -> Result<Vec<(ObjectId, ObjectKind)>> {
    let damaged = |err: butter_store::DecodeError| {
        Error::Sync(format!("a received object is invalid: {err}"))
    };
    Ok(match kind {
        ObjectKind::Tree => Tree::decode(body)
            .map_err(damaged)?
            .entries()
            .iter()
            .map(|entry| {
                let kind = match entry.kind {
                    EntryKind::Tree => ObjectKind::Tree,
                    _ => ObjectKind::Blob,
                };
                (entry.id, kind)
            })
            .collect(),
        ObjectKind::Commit => {
            let commit = Commit::decode(body).map_err(damaged)?;
            std::iter::once((commit.tree, ObjectKind::Tree))
                .chain(
                    commit
                        .parents
                        .iter()
                        .filter(|parent| **parent != ObjectId::ROOT)
                        .map(|parent| (*parent, ObjectKind::Commit)),
                )
                .collect()
        }
        _ => Vec::new(),
    })
}

/// Reads a fetch pack, checks it as `docs/protocol.md` requires, and stages
/// its objects and stores its reviews. Every object must refer only to
/// objects earlier in the pack or already stored, with the right kinds, and
/// must be reachable from `wants`. Nothing is flushed here; on an error the
/// caller discards what was staged.
pub(crate) fn receive(repo: &Repo, pack: impl Read, wants: &[ObjectId]) -> Result<Received> {
    let mut objects: HashMap<ObjectId, (ObjectKind, Vec<ObjectId>)> = HashMap::new();
    // Objects the client already had. A host may send them again; they
    // don't need to be reachable through the pack.
    let mut already_had: HashSet<ObjectId> = HashSet::new();
    let mut reviews: Vec<String> = Vec::new();
    let mut reviews_per_change: HashMap<String, usize> = HashMap::new();
    let store = repo.store();
    let result = pack::read(pack, &fetch_limits(), |entry| {
        match entry {
            Entry::Object { id, kind, body } => {
                let refs =
                    references(kind, &body).map_err(|err| PackError::Invalid(err.to_string()))?;
                for (target, expected) in &refs {
                    let ok = match objects.get(target) {
                        Some((found, _)) => found == expected,
                        // Objects already stored were checked when written.
                        None => store.contains(target),
                    };
                    if !ok {
                        return Err(PackError::Invalid(format!(
                            "{} refers to {}, which isn't earlier in the pack or stored, or is the wrong kind",
                            id.to_hex(),
                            target.to_hex()
                        )));
                    }
                }
                if store.contains(&id) {
                    already_had.insert(id);
                }
                store
                    .write_received(kind, &body)
                    .map_err(|err| PackError::Invalid(err.to_string()))?;
                objects.insert(id, (kind, refs.into_iter().map(|(id, _)| id).collect()));
            }
            Entry::Review(file) => {
                // Kept per change up to the limit; the rest are dropped.
                let change = file.lines().nth(1).unwrap_or_default().to_owned();
                let count = reviews_per_change.entry(change).or_default();
                if *count < MAX_REVIEWS_PER_CHANGE {
                    *count += 1;
                    reviews.push(file);
                }
            }
            Entry::Timeline { .. } => {
                return Err(PackError::Invalid(
                    "a fetch pack can't hold timeline segments".to_owned(),
                ));
            }
        }
        Ok(())
    });
    result.map_err(|err| Error::Sync(format!("the host sent a bad pack: {err}")))?;

    // Every object must be reachable from what was asked for.
    let mut reachable: HashSet<ObjectId> = HashSet::new();
    let mut pending: Vec<ObjectId> = wants.to_vec();
    while let Some(id) = pending.pop() {
        if let Some((_, refs)) = objects.get(&id)
            && reachable.insert(id)
        {
            pending.extend(refs.iter().copied());
        }
    }
    if objects
        .keys()
        .any(|id| !reachable.contains(id) && !already_had.contains(id))
    {
        return Err(Error::Sync(
            "the host sent objects that weren't asked for".to_owned(),
        ));
    }

    let mut stored_reviews = 0;
    for file in &reviews {
        if review::import(repo, file)? {
            stored_reviews += 1;
        }
    }
    Ok(Received {
        objects: objects.len(),
        reviews: stored_reviews,
    })
}

/// Whether `ancestor` is `descendant` or one of its ancestors.
pub fn is_ancestor(repo: &Repo, ancestor: &ObjectId, descendant: &ObjectId) -> Result<bool> {
    let mut pending = vec![*descendant];
    let mut seen = HashSet::new();
    while let Some(id) = pending.pop() {
        if id == *ancestor {
            return Ok(true);
        }
        if id == ObjectId::ROOT || !seen.insert(id) {
            continue;
        }
        pending.extend(repo.read_commit(&id)?.parents);
    }
    Ok(false)
}

/// The remote bookmarks of `remote`, as last fetched or pushed.
pub fn remote_bookmarks(repo: &Repo, remote: &str) -> BTreeMap<String, ObjectId> {
    repo.view()
        .remote_bookmarks
        .get(remote)
        .cloned()
        .unwrap_or_default()
}
