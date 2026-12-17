//! Pushing: sending bookmarks, and the commits, reviews, and timeline
//! segments that go with them, to a remote.

use std::collections::{BTreeMap, HashSet};
use std::fs::{self, File};
use std::io::{self, Seek};
use std::path::PathBuf;

use butter_store::durable::{random_name, write_atomic};
use butter_store::object::{EntryKind, ObjectKind, StoredObject};
use butter_store::pack::PackWriter;
use butter_store::{ChangeId, Commit, Event, EventKind, ObjectId, Tree};
use serde::{Deserialize, Serialize};
use serde_json::json;

use super::client::Client;
use super::fetch::remote_bookmarks;
use super::redact::{event_key, is_mark};
use crate::error::{Error, Result, io_error};
use crate::repo::Repo;
use crate::{redaction, review, timeline};

/// What a push did.
#[derive(Debug, Default)]
pub struct Pushed {
    /// Each bookmark sent: its name, where the remote had it, and where it
    /// points now.
    pub updates: Vec<(String, Option<ObjectId>, Option<ObjectId>)>,
    pub objects: usize,
    pub reviews: usize,
    pub segments: usize,
    /// Changes whose reviewed timelines were uploaded and dropped locally.
    pub dropped_timelines: usize,
    /// Events redacted locally after they were uploaded, which the host
    /// still has: (change, event).
    pub redacted_after_upload: Vec<(ChangeId, u64)>,
}

/// How much of each change's timeline has been uploaded to a remote.
#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(default)]
struct SyncState {
    /// The remote's URL. State for another URL is ignored, so a remote
    /// re-added with a new URL starts over.
    url: String,
    /// Events the host confirmed, by change ID letters.
    uploaded: BTreeMap<String, u64>,
    /// Events sent in a push whose answer may have been lost, by change.
    attempted: BTreeMap<String, u64>,
    /// Events redacted on the host with `butter redact --remote`, by change.
    host_redacted: BTreeMap<String, Vec<u64>>,
    /// Temporary upload bookmarks a split push made on the host and hasn't
    /// deleted yet, with the commits they point at.
    uploads: BTreeMap<String, String>,
}

/// What the temporary bookmarks of a split push are named under. Fetches
/// and pushes never record them as the remote's bookmarks.
pub const UPLOAD_PREFIX: &str = "butter-upload/";

/// Records that local event `event` of `change` was redacted on `remote`,
/// at `url`, so pushes stop warning about it.
pub fn record_host_redaction(
    repo: &Repo,
    remote: &str,
    url: &str,
    change: &ChangeId,
    event: u64,
) -> Result<()> {
    let mut state = load_state(repo, remote, url)?;
    let redacted = state.host_redacted.entry(change.to_letters()).or_default();
    if !redacted.contains(&event) {
        redacted.push(event);
    }
    save_state(repo, remote, &state)
}

fn state_path(repo: &Repo, remote: &str) -> PathBuf {
    repo.repo_dir().join("sync").join(format!("{remote}.json"))
}

fn load_state(repo: &Repo, remote: &str, url: &str) -> Result<SyncState> {
    let path = state_path(repo, remote);
    let state: SyncState = match fs::read(&path) {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .map_err(|err| Error::Sync(format!("{} isn't valid: {err}", path.display())))?,
        Err(err) if err.kind() == io::ErrorKind::NotFound => SyncState::default(),
        Err(err) => return Err(io_error(format!("reading {}", path.display()))(err)),
    };
    if state.url == url {
        Ok(state)
    } else {
        Ok(SyncState {
            url: url.to_owned(),
            ..SyncState::default()
        })
    }
}

/// Forgets what was uploaded to `remote`, such as when it's removed.
pub fn forget_remote(repo: &Repo, remote: &str) -> Result<()> {
    let path = state_path(repo, remote);
    match fs::remove_file(&path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(io_error(format!("removing {}", path.display()))(err)),
    }
}

/// Removes `change` from every remote's upload state, once its local
/// timeline is gone, so a new timeline for it starts from its first event.
fn forget_change_everywhere(repo: &Repo, letters: &str) -> Result<()> {
    let dir = repo.repo_dir().join("sync");
    let Ok(entries) = fs::read_dir(&dir) else {
        return Ok(());
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(bytes) = fs::read(&path) else {
            continue;
        };
        let Ok(mut state) = serde_json::from_slice::<SyncState>(&bytes) else {
            continue;
        };
        let removed = state.uploaded.remove(letters).is_some()
            | state.attempted.remove(letters).is_some()
            | state.host_redacted.remove(letters).is_some();
        if removed {
            let bytes = serde_json::to_vec(&state).map_err(|err| Error::Sync(err.to_string()))?;
            write_atomic(&path, &bytes).map_err(io_error(format!("writing {}", path.display())))?;
        }
    }
    Ok(())
}

fn save_state(repo: &Repo, remote: &str, state: &SyncState) -> Result<()> {
    let path = state_path(repo, remote);
    let dir = path.parent().expect("has a parent");
    crate::repo::create_private_dir_all(dir)?;
    let bytes = serde_json::to_vec(state).map_err(|err| Error::Sync(err.to_string()))?;
    write_atomic(&path, &bytes).map_err(io_error(format!("writing {}", path.display())))
}

/// Pushes the bookmarks named `names` to `remote`. A name with no local
/// bookmark deletes the remote's.
pub fn push(repo: &mut Repo, remote: &str, client: &Client, names: &[String]) -> Result<Pushed> {
    let remote_marks = remote_bookmarks(repo, remote);
    let mut updates = Vec::new();
    for name in names {
        let new = repo.view().bookmarks.get(name).copied();
        let old = remote_marks.get(name).copied();
        if new.is_none() && old.is_none() {
            return Err(Error::UnknownBookmark(name.clone()));
        }
        updates.push((name.clone(), old, new));
    }
    if updates.is_empty() {
        return Err(Error::Sync("name at least one bookmark to push".to_owned()));
    }
    let limits = client.info()?;

    // Commits and objects the remote has published, as last fetched.
    let known_commits = ancestors(repo, remote_marks.values())?;
    let mut known_objects = HashSet::new();
    for target in remote_marks.values() {
        if repo.store().contains(target) {
            let tree = repo.read_commit(target)?.tree;
            collect_tree(repo, &tree, &mut known_objects)?;
        }
    }

    let new_targets: Vec<ObjectId> = updates.iter().filter_map(|(_, _, new)| *new).collect();
    let commits = commits_to_send(repo, &new_targets, &known_commits)?;
    let url = client.base.url.clone();
    remove_stale_packs(repo);
    delete_leftover_uploads(repo, remote, &url, client);

    // A push that won't fit the host's limit goes in parts. Earlier parts
    // are held by temporary upload bookmarks, so the real bookmarks move
    // once, to the whole history.
    let parts = plan_parts(repo, &commits, &known_objects)?;
    let budget = limits.max_push_bytes / 10 * 9;
    let total: u64 = parts.iter().map(|part| part.size).sum();
    let mut groups = if total > budget {
        split(&parts, budget, limits.max_push_bytes)?
    } else {
        vec![(0..parts.len()).collect()]
    };
    let last = groups.pop().unwrap_or_default();
    let mut uploads: Vec<(String, Option<ObjectId>, Option<ObjectId>)> = Vec::new();
    if !groups.is_empty() {
        let upload = random_name();
        for (number, group) in groups.iter().enumerate() {
            let part_updates: Vec<(String, Option<ObjectId>, Option<ObjectId>)> =
                tips(&parts, group)
                    .into_iter()
                    .enumerate()
                    .map(|(tip, id)| {
                        (
                            format!("{UPLOAD_PREFIX}{upload}/{number}-{tip}"),
                            None,
                            Some(id),
                        )
                    })
                    .collect();
            // Remembered before sending, so an interrupted push's leftovers
            // are deleted next time.
            let mut state = load_state(repo, remote, &url)?;
            for (name, _, new) in &part_updates {
                state.uploads.insert(
                    name.clone(),
                    new.expect("uploads point at commits").to_hex(),
                );
            }
            save_state(repo, remote, &state)?;
            let selected: Vec<&Part> = group.iter().map(|index| &parts[*index]).collect();
            send_objects(
                repo,
                client,
                &part_updates,
                &selected,
                limits.max_push_bytes,
            )?;
            uploads.extend(part_updates);
        }
    }
    let final_parts: Vec<&Part> = last.iter().map(|index| &parts[*index]).collect();

    let pack_path = repo.repo_dir().join(format!("push-{}.pack", random_name()));
    let written = write_pack(
        repo,
        remote,
        &url,
        &pack_path,
        &final_parts,
        &commits,
        &new_targets,
    );
    let (summary, mut state) = match written {
        Ok(result) => result,
        Err(err) => {
            let _ = fs::remove_file(&pack_path);
            return Err(err);
        }
    };
    let result = (|| {
        let size = fs::metadata(&pack_path)
            .map_err(io_error("reading the push pack"))?
            .len();
        if size > limits.max_push_bytes {
            return Err(Error::Sync(format!(
                "the last part of this push, with its reviews and timelines, is {size} bytes, \
                 more than the host accepts ({})",
                limits.max_push_bytes
            )));
        }
        // Before sending: if the answer is lost, the next push knows these
        // events may already be on the host.
        let mut attempted = load_state(repo, remote, &url)?;
        for (letters, total) in &state.uploaded {
            attempted.attempted.insert(letters.clone(), *total);
        }
        save_state(repo, remote, &attempted)?;
        let mut file = File::open(&pack_path).map_err(io_error("reading the push pack"))?;
        file.rewind().map_err(io_error("reading the push pack"))?;
        client.push(&header(&updates), Box::new(file))
    })();
    let _ = fs::remove_file(&pack_path);
    let mut answered = result?;
    // The host must show every pushed bookmark where it was sent. Only
    // bookmarks on stored commits are recorded, so a host can't leave the
    // repository pointing at something it can't read.
    for (name, _, new) in &updates {
        if answered.get(name) != new.as_ref() {
            return Err(Error::Sync(format!(
                "the host's answer doesn't show {name} where it was pushed; fetch to see what it has"
            )));
        }
    }
    // The upload bookmarks are deleted in a push of their own: deleting
    // them with the real update could leave the host checking objects
    // they no longer publish.
    if !uploads.is_empty() {
        let deletes: Vec<_> = uploads
            .iter()
            .map(|(name, _, tip)| (name.clone(), *tip, None))
            .collect();
        if let Ok(after_delete) = push_without_objects(client, &deletes) {
            // The latest list, if it still shows what was pushed.
            let consistent = updates
                .iter()
                .all(|(name, _, new)| after_delete.get(name) == new.as_ref());
            if consistent {
                answered = after_delete;
            }
            let mut latest = load_state(repo, remote, &url)?;
            for (name, _, _) in &deletes {
                latest.uploads.remove(name);
            }
            save_state(repo, remote, &latest)?;
        }
    }
    let after: BTreeMap<String, ObjectId> = answered
        .into_iter()
        .filter(|(name, _)| !name.starts_with(UPLOAD_PREFIX))
        .filter(|(_, target)| matches!(repo.store().kind(target), Ok(ObjectKind::Commit)))
        .collect();
    state.attempted.clear();
    // Uploads still undeleted stay recorded for the next push.
    state.uploads = load_state(repo, remote, &url)?.uploads;

    repo.transact(format!("push to {remote}"), None, |view| {
        if after.is_empty() {
            view.remote_bookmarks.remove(remote);
        } else {
            view.remote_bookmarks
                .insert(remote.to_owned(), after.clone());
        }
        Ok(())
    })?;
    save_state(repo, remote, &state)?;
    // A change with an event that still needs redacting on the host keeps
    // its timeline, which `butter redact --remote` needs to find the event.
    let keep: Vec<ChangeId> = summary
        .redacted_after_upload
        .iter()
        .map(|(change, _)| *change)
        .collect();
    let droppable: Vec<ChangeId> = summary
        .changes
        .iter()
        .filter(|change| !keep.contains(change))
        .copied()
        .collect();
    let dropped = drop_reviewed_timelines(repo, remote, client, &droppable)?;
    Ok(Pushed {
        updates,
        objects: summary.objects,
        reviews: summary.reviews,
        segments: summary.segments,
        dropped_timelines: dropped,
        redacted_after_upload: summary.redacted_after_upload,
    })
}

/// Whether `on_host` holds every event of `local`, in order, by what a host
/// can't change: time, author, kind, and an edit's trees. A host may redact
/// more text, which still matches. Redactions and unredactions are left
/// out, since some stay local.
fn host_has_all(local: &[Event], on_host: &[Event]) -> bool {
    let mut host = on_host
        .iter()
        .filter(|event| !is_mark(event))
        .map(event_key);
    local
        .iter()
        .filter(|event| !is_mark(event))
        .map(event_key)
        .all(|wanted| host.any(|found| found == wanted))
}

/// A push header for `updates`.
fn header(updates: &[(String, Option<ObjectId>, Option<ObjectId>)]) -> serde_json::Value {
    json!({
        "bookmarks": updates.iter().map(|(name, old, new)| json!({
            "name": name,
            "old": old.map(|id| id.to_hex()),
            "new": new.map(|id| id.to_hex()),
        })).collect::<Vec<_>>()
    })
}

/// Pushes `updates` with an empty pack, such as to delete bookmarks.
fn push_without_objects(
    client: &Client,
    updates: &[(String, Option<ObjectId>, Option<ObjectId>)],
) -> Result<BTreeMap<String, ObjectId>> {
    let pack = PackWriter::new(Vec::new())
        .and_then(PackWriter::finish)
        .map_err(|err| Error::Sync(format!("writing the push pack: {err}")))?;
    client.push(&header(updates), Box::new(io::Cursor::new(pack)))
}

/// Deletes upload bookmarks an interrupted split push left on the host.
/// Best effort: a failure leaves them for next time.
fn delete_leftover_uploads(repo: &Repo, remote: &str, url: &str, client: &Client) {
    let Ok(mut state) = load_state(repo, remote, url) else {
        return;
    };
    if state.uploads.is_empty() {
        return;
    }
    let Ok(on_host) = client.bookmarks() else {
        return;
    };
    let deletes: Vec<_> = state
        .uploads
        .keys()
        .filter_map(|name| {
            on_host
                .get(name)
                .map(|target| (name.clone(), Some(*target), None))
        })
        .collect();
    if !deletes.is_empty() && push_without_objects(client, &deletes).is_err() {
        return;
    }
    state.uploads.clear();
    let _ = save_state(repo, remote, &state);
}

/// Sends one part of a split push: `parts`' objects, held by `updates`.
fn send_objects(
    repo: &Repo,
    client: &Client,
    updates: &[(String, Option<ObjectId>, Option<ObjectId>)],
    parts: &[&Part],
    limit: u64,
) -> Result<()> {
    let path = repo.repo_dir().join(format!("push-{}.pack", random_name()));
    let result = (|| {
        let mut writer = PackWriter::new(create_pack_file(&path)?)
            .map_err(|err| Error::Sync(format!("writing the push pack: {err}")))?;
        write_objects(repo, &mut writer, parts)?;
        writer
            .finish()
            .and_then(|file| file.sync_all())
            .map_err(|err| Error::Sync(format!("writing the push pack: {err}")))?;
        let size = fs::metadata(&path)
            .map_err(io_error("reading the push pack"))?
            .len();
        if size > limit {
            return Err(Error::Sync(format!(
                "a part of this push came to {size} bytes, more than the host accepts ({limit})"
            )));
        }
        let file = File::open(&path).map_err(io_error("reading the push pack"))?;
        let answered = client.push(&header(updates), Box::new(file))?;
        for (name, _, new) in updates {
            if answered.get(name) != new.as_ref() {
                return Err(Error::Sync(format!(
                    "the host's answer doesn't show {name} where it was pushed"
                )));
            }
        }
        Ok(())
    })();
    let _ = fs::remove_file(&path);
    result
}

/// One commit to send: the objects it adds, in the order they go, and
/// their size in the store, which is close to their size in a pack.
struct Part {
    id: ObjectId,
    parents: Vec<ObjectId>,
    objects: Vec<(ObjectId, ObjectKind)>,
    size: u64,
}

/// The objects each commit adds, parents first: blobs and trees before the
/// trees holding them, then the commit, skipping what the remote has or an
/// earlier commit sends.
fn plan_parts(
    repo: &Repo,
    commits: &[(ObjectId, Commit)],
    known: &HashSet<ObjectId>,
) -> Result<Vec<Part>> {
    let mut sent = known.clone();
    let mut parts = Vec::new();
    for (id, commit) in commits {
        let mut objects = Vec::new();
        let mut stack: Vec<(ObjectId, bool)> = vec![(commit.tree, false)];
        while let Some((tree_id, expanded)) = stack.pop() {
            if sent.contains(&tree_id) {
                continue;
            }
            if expanded {
                objects.push((tree_id, ObjectKind::Tree));
                sent.insert(tree_id);
                continue;
            }
            let tree: Tree = repo.store().read(&tree_id)?;
            stack.push((tree_id, true));
            for entry in tree.entries() {
                if entry.kind == EntryKind::Tree {
                    stack.push((entry.id, false));
                } else if sent.insert(entry.id) {
                    objects.push((entry.id, ObjectKind::Blob));
                }
            }
        }
        objects.push((*id, ObjectKind::Commit));
        sent.insert(*id);
        let mut size = 0;
        for (object, _) in &objects {
            size += repo.store().stored_size(object)?;
        }
        parts.push(Part {
            id: *id,
            parents: commit.parents.clone(),
            objects,
            size,
        });
    }
    Ok(parts)
}

/// Splits `parts` into runs that each fit `budget`, in order, so every
/// run's commits have their parents in it or in earlier runs.
fn split(parts: &[Part], budget: u64, limit: u64) -> Result<Vec<Vec<usize>>> {
    let mut groups: Vec<Vec<usize>> = Vec::new();
    let mut current = Vec::new();
    let mut size = 0;
    for (index, part) in parts.iter().enumerate() {
        if part.size > budget {
            return Err(Error::Sync(format!(
                "commit {} alone adds {} bytes, more than the host accepts in one push ({limit})",
                part.id.to_hex(),
                part.size
            )));
        }
        if size + part.size > budget && !current.is_empty() {
            groups.push(std::mem::take(&mut current));
            size = 0;
        }
        current.push(index);
        size += part.size;
    }
    if !current.is_empty() {
        groups.push(current);
    }
    Ok(groups)
}

/// The commits in `group` that no other commit in it has as a parent: the
/// ones a bookmark must point at to publish the whole group.
fn tips(parts: &[Part], group: &[usize]) -> Vec<ObjectId> {
    let parents: HashSet<ObjectId> = group
        .iter()
        .flat_map(|index| parts[*index].parents.iter().copied())
        .collect();
    group
        .iter()
        .map(|index| parts[*index].id)
        .filter(|id| !parents.contains(id))
        .collect()
}

/// Writes the objects of `parts`, in order.
fn write_objects(repo: &Repo, writer: &mut PackWriter<File>, parts: &[&Part]) -> Result<usize> {
    let io = |err: io::Error| Error::Sync(format!("writing the push pack: {err}"));
    let mut written = 0;
    for part in parts {
        for (id, kind) in &part.objects {
            let body = match kind {
                ObjectKind::Blob => repo.store().read_blob(id)?,
                ObjectKind::Tree => repo.store().read::<Tree>(id)?.encode(),
                _ => repo.read_commit(id)?.encode(),
            };
            writer.object(*kind, &body).map_err(io)?;
            written += 1;
        }
    }
    Ok(written)
}

/// Creates a push pack file only you can read.
fn create_pack_file(path: &PathBuf) -> Result<File> {
    use std::os::unix::fs::OpenOptionsExt;
    fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .map_err(io_error(format!("writing {}", path.display())))
}

/// Removes push packs a crash left behind: ones over a day old, so a push
/// running in another workspace keeps its own.
fn remove_stale_packs(repo: &Repo) {
    let Ok(entries) = fs::read_dir(repo.repo_dir()) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        let old = entry
            .metadata()
            .and_then(|metadata| metadata.modified())
            .ok()
            .and_then(|modified| modified.elapsed().ok())
            .is_some_and(|age| age > std::time::Duration::from_secs(24 * 3600));
        if name.starts_with("push-") && name.ends_with(".pack") && old {
            let _ = fs::remove_file(entry.path());
        }
    }
}

/// Every commit reachable from `starts`, including them.
fn ancestors<'a>(
    repo: &Repo,
    starts: impl Iterator<Item = &'a ObjectId>,
) -> Result<HashSet<ObjectId>> {
    let mut seen = HashSet::new();
    let mut pending: Vec<ObjectId> = starts.copied().collect();
    while let Some(id) = pending.pop() {
        if id == ObjectId::ROOT || !repo.store().contains(&id) || !seen.insert(id) {
            continue;
        }
        pending.extend(repo.read_commit(&id)?.parents);
    }
    Ok(seen)
}

/// Every tree and blob in `tree`, added to `seen`.
fn collect_tree(repo: &Repo, tree: &ObjectId, seen: &mut HashSet<ObjectId>) -> Result<()> {
    let mut pending = vec![*tree];
    while let Some(id) = pending.pop() {
        if !seen.insert(id) {
            continue;
        }
        let tree: Tree = repo.store().read(&id)?;
        for entry in tree.entries() {
            if entry.kind == EntryKind::Tree {
                pending.push(entry.id);
            } else {
                seen.insert(entry.id);
            }
        }
    }
    Ok(())
}

/// The commits to send, parents before children: those reachable from
/// `targets` that the remote doesn't have.
fn commits_to_send(
    repo: &Repo,
    targets: &[ObjectId],
    known: &HashSet<ObjectId>,
) -> Result<Vec<(ObjectId, Commit)>> {
    let mut order = Vec::new();
    let mut done = HashSet::new();
    // An iterative post-order walk: a commit is emitted after its parents.
    let mut stack: Vec<(ObjectId, bool)> = targets.iter().map(|id| (*id, false)).collect();
    while let Some((id, expanded)) = stack.pop() {
        if id == ObjectId::ROOT || known.contains(&id) || done.contains(&id) {
            continue;
        }
        let commit = repo.read_commit(&id)?;
        if expanded {
            done.insert(id);
            order.push((id, commit));
        } else {
            stack.push((id, true));
            stack.extend(commit.parents.iter().map(|parent| (*parent, false)));
        }
    }
    Ok(order)
}

struct Summary {
    objects: usize,
    reviews: usize,
    segments: usize,
    changes: Vec<ChangeId>,
    redacted_after_upload: Vec<(ChangeId, u64)>,
}

/// Writes the push pack: objects in dependency order, then reviews, then
/// timeline segments. Returns what's in it and the upload state to save
/// once the push succeeds.
fn write_pack(
    repo: &Repo,
    remote: &str,
    url: &str,
    path: &PathBuf,
    parts: &[&Part],
    commits: &[(ObjectId, Commit)],
    targets: &[ObjectId],
) -> Result<(Summary, SyncState)> {
    let io = |err: io::Error| Error::Sync(format!("writing the push pack: {err}"));
    let mut writer = PackWriter::new(create_pack_file(path)?).map_err(io)?;
    let objects = write_objects(repo, &mut writer, parts)?;

    // Reviews and timelines for every pushed commit, and every bookmark
    // target, even one already pushed, so a push can deliver just those.
    let mut with_targets: Vec<(ObjectId, Commit)> = commits.to_vec();
    for target in targets {
        if !commits.iter().any(|(id, _)| id == target) {
            with_targets.push((*target, repo.read_commit(target)?));
        }
    }
    let mut reviews = 0;
    let mut seen_reviews = HashSet::new();
    for (_, commit) in &with_targets {
        for file in review::files(repo, commit)? {
            if seen_reviews.insert(file.clone()) {
                writer.review(&file).map_err(io)?;
                reviews += 1;
            }
        }
    }

    let mut state = load_state(repo, remote, url)?;
    let mut changes = Vec::new();
    let mut segments = 0;
    let mut redacted_after_upload = Vec::new();
    for (_, commit) in &with_targets {
        let change = commit.change_id;
        if changes.contains(&change) {
            continue;
        }
        changes.push(change);
        let letters = change.to_letters();
        let start = state.uploaded.get(&letters).copied().unwrap_or(0);
        let attempted = state.attempted.get(&letters).copied().unwrap_or(0);
        let (events, total, late) = segment(repo, &change, start, attempted)?;
        let done = state
            .host_redacted
            .get(&letters)
            .cloned()
            .unwrap_or_default();
        redacted_after_upload.extend(
            late.into_iter()
                .filter(|event| !done.contains(event))
                .map(|event| (change, event)),
        );
        if !events.is_empty() {
            writer.timeline(&change, &events).map_err(io)?;
            segments += 1;
        }
        if total > 0 {
            state.uploaded.insert(letters, total);
        }
    }
    writer.finish().map_err(io)?.sync_all().map_err(io)?;
    Ok((
        Summary {
            objects,
            reviews,
            segments,
            changes,
            redacted_after_upload,
        },
        state,
    ))
}

/// The events of `change`'s timeline from `start` on, redacted for upload:
/// every finding replaced, except ones a reviewer unredacted, and no
/// findings left. Redaction and unredaction events point within the
/// segment; ones pointing at events uploaded earlier are left out and
/// returned as the third value, since the host needs its own redaction for
/// those. Also returns the timeline's length.
fn segment(
    repo: &Repo,
    change: &ChangeId,
    start: u64,
    attempted: u64,
) -> Result<(Vec<Event>, u64, Vec<u64>)> {
    let events = timeline::events(repo, change)?;
    let total = events.len() as u64;
    if start >= total {
        return Ok((Vec::new(), total, Vec::new()));
    }
    let marks = redaction::marks(repo, change, &events)?;
    let target_of = |event: &Event| match event.kind {
        EventKind::Redaction { event, .. } | EventKind::Unredaction { event, .. } => Some(event),
        _ => None,
    };
    // Markers aimed at events uploaded earlier stay behind; every other
    // event from `start` on goes, at a new position.
    let mut late = Vec::new();
    let mut positions = BTreeMap::new();
    for (index, event) in events.iter().enumerate().skip(start as usize) {
        match target_of(event) {
            Some(target) if target < start => {
                if matches!(event.kind, EventKind::Redaction { .. }) {
                    late.push(target);
                }
            }
            Some(target) => {
                // A push whose answer was lost may have delivered the
                // target already, unredacted.
                if target < attempted && matches!(event.kind, EventKind::Redaction { .. }) {
                    late.push(target);
                }
                positions.insert(index as u64, positions.len() as u64);
            }
            None => {
                positions.insert(index as u64, positions.len() as u64);
            }
        }
    }
    let mut segment = Vec::new();
    for &index in positions.keys() {
        let event = &events[index as usize];
        let unredacted: Vec<(String, String)> = marks
            .unredacted
            .get(&index)
            .into_iter()
            .flatten()
            .map(|(rule, hash, _)| (rule.clone(), hash.clone()))
            .collect();
        let (mut shown, _) = timeline::redact(repo.scanner(), event, &unredacted);
        if let EventKind::Redaction { event: target, .. }
        | EventKind::Unredaction { event: target, .. } = &mut shown.kind
        {
            match positions.get(target) {
                Some(position) => *target = *position,
                // It points at another marker or outside the timeline.
                None => continue,
            }
        }
        segment.push(shown);
    }
    Ok((segment, total, late))
}

/// Deletes the local timelines of `changes` that are reviewed and fully
/// uploaded to `remote`, once the host confirms it has every event. Returns
/// how many.
fn drop_reviewed_timelines(
    repo: &Repo,
    remote: &str,
    client: &Client,
    changes: &[ChangeId],
) -> Result<usize> {
    let state = load_state(repo, remote, &client.base.url)?;
    let commits = crate::revision::visible_commits(repo)?;
    let mut dropped = 0;
    for change in changes {
        let letters = change.to_letters();
        let total = timeline::events(repo, change)?.len() as u64;
        if total == 0 || state.uploaded.get(&letters) != Some(&total) {
            continue;
        }
        let reviewed = commits
            .iter()
            .filter(|(_, commit)| commit.change_id == *change)
            .any(|(_, commit)| {
                review::reviews(repo, commit).is_ok_and(|reviews| !reviews.is_empty())
            });
        if !reviewed {
            continue;
        }
        // A host's word that a push worked isn't enough to delete anything:
        // it must show every local event, in order. Failing to ask just
        // keeps the timeline.
        let Ok(on_host) = client.timeline_events_from_me(change) else {
            continue;
        };
        let local = timeline::events(repo, change)?;
        if !host_has_all(&local, &on_host) {
            continue;
        }
        if timeline::forget_if_length(repo, change, total)? {
            forget_change_everywhere(repo, &letters)?;
            dropped += 1;
        }
    }
    Ok(dropped)
}
