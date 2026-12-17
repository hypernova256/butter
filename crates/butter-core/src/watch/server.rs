//! The watcher process: records which paths change, and answers commands
//! asking what changed since their last snapshot.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

use butter_store::object::is_reserved_name;
use notify::event::EventKindMask;
use notify::{Config, EventKind, RecommendedWatcher, RecursiveMode, Watcher};

use super::protocol::{self, Request, Response};
use super::{SocketPath, Token, WATCH_DIR, is_private_dir, socket_path, watch_dir, write_private};
use crate::error::{Error, Result, io_error};
use crate::repo::{REPO_DIR, create_private_dir_all, make_private, try_lock_file};

/// How long a question waits for its cookie's event before answering that
/// everything needs a scan. Short, since every command waits on it.
const COOKIE_TIMEOUT: Duration = Duration::from_millis(500);

/// How long the watcher waits for a question once connected.
const READ_TIMEOUT: Duration = Duration::from_millis(500);

/// The most paths an answer lists; past this a full scan is about as fast.
const MAX_PATHS: usize = 50_000;

/// The most paths remembered between questions, so a watcher nobody asks
/// doesn't grow without bound.
const MAX_REMEMBERED: usize = 1_000_000;

/// How often the watcher checks whether to record edits, stop, or exit.
const TICK: Duration = Duration::from_millis(100);

/// How long a round trip through the watcher's event loop may take before
/// an answer says to scan everything.
const ROUND_TRIP_TIMEOUT: Duration = Duration::from_millis(300);

/// Giving up this soon after starting means the watcher can't work here,
/// so commands shouldn't start another for a while.
const STARTUP: Duration = Duration::from_secs(60);

/// The failure marker's text when the system's watch limit was reached.
pub(super) const WATCH_LIMIT: &str = "the system's limit on watched directories was reached";

/// How a watcher runs.
pub struct Options {
    /// The workspace's root.
    pub root: PathBuf,
    /// Exit after this long with no changes and no questions.
    pub idle: Duration,
    /// How long changes must pause before `on_settled` runs.
    pub settle: Duration,
    /// The longest `on_settled` waits while changes keep coming.
    pub settle_at_most: Duration,
    /// Runs once changes pause, such as to snapshot the workspace and record
    /// the edit. Returns `false` to be run again later, such as when a
    /// command is using the workspace.
    pub on_settled: Option<Box<dyn FnMut() -> bool>>,
}

/// What changed, as a stream of numbered changes.
struct Log {
    /// How many changes the watcher has recorded.
    seq: u64,
    /// The oldest token the log can answer for. Older ones get a rescan.
    valid_from: u64,
    /// Each changed path, relative to the root, and the number of its
    /// latest change.
    changed: HashMap<Vec<u8>, u64>,
    /// Cookies whose events arrived.
    cookies: HashSet<u64>,
    /// Paths the watcher can't watch, such as unreadable directories. Every
    /// answer lists them, so a scan always looks at them.
    unwatchable: HashSet<Vec<u8>>,
    started: Instant,
    last_activity: Instant,
    last_change: Instant,
    /// When changes started that `on_settled` hasn't seen.
    unsettled_since: Option<Instant>,
    /// Set once the watcher can't vouch for anything anymore, such as after
    /// lost events: it answers with rescans and exits.
    broken: bool,
    /// Why it broke, if a later watcher shouldn't be started for a while.
    lasting_failure: Option<String>,
    stop: bool,
}

impl Log {
    fn mark_changed(&mut self) {
        let now = Instant::now();
        self.last_activity = now;
        self.last_change = now;
        self.unsettled_since.get_or_insert(now);
    }

    /// Gives up after lost events or a failure: some directories may have
    /// no watch now, so only a new watcher can vouch for changes again.
    fn give_up(&mut self, lasting_failure: Option<String>) {
        self.broken = true;
        // Failing right away will fail again, so say why and wait before
        // the next try.
        let lasting_failure = lasting_failure.or_else(|| {
            (self.started.elapsed() < STARTUP)
                .then(|| "the watcher lost track of changes as it started".to_owned())
        });
        self.lasting_failure = self.lasting_failure.take().or(lasting_failure);
        self.stop = true;
    }
}

struct Shared {
    id: String,
    root: PathBuf,
    watch_dir: PathBuf,
    log: Mutex<Log>,
    wake: Condvar,
    next_cookie: AtomicU64,
    /// The watcher, once made, for a round trip through its event loop.
    watcher: OnceLock<Arc<Mutex<RecommendedWatcher>>>,
}

impl Shared {
    fn log(&self) -> MutexGuard<'_, Log> {
        self.log.lock().unwrap_or_else(|err| err.into_inner())
    }

    fn token(&self, log: &Log) -> Token {
        Token {
            watcher: self.id.clone(),
            seq: log.seq,
        }
    }

    /// Records a filesystem event.
    fn record(&self, event: notify::Result<notify::Event>) {
        let mut log = self.log();
        match event {
            Err(err) => {
                let denied = matches!(
                    &err.kind,
                    notify::ErrorKind::Io(io) if io.kind() == std::io::ErrorKind::PermissionDenied
                );
                let unwatchable: Vec<Vec<u8>> = err
                    .paths
                    .iter()
                    .filter_map(|path| path.strip_prefix(&self.root).ok())
                    .map(|relative| relative.as_os_str().as_bytes().to_vec())
                    .filter(|relative| !relative.is_empty())
                    .collect();
                if denied && !unwatchable.is_empty() {
                    // Not watching one unreadable directory needn't stop the
                    // rest: every answer lists it instead.
                    log.unwatchable.extend(unwatchable);
                } else {
                    let limit = matches!(err.kind, notify::ErrorKind::MaxFilesWatch)
                        || matches!(&err.kind, notify::ErrorKind::Io(io) if io.raw_os_error() == Some(28));
                    log.give_up(limit.then(|| WATCH_LIMIT.to_owned()));
                }
            }
            Ok(event) => {
                if event.need_rescan() {
                    log.give_up(None);
                }
                let cookie_prefix = format!("{REPO_DIR}/{WATCH_DIR}/cookie-{}-", self.id);
                for path in &event.paths {
                    let Ok(relative) = path.strip_prefix(&self.root) else {
                        continue;
                    };
                    let relative = relative.as_os_str().as_bytes();
                    if relative.is_empty() {
                        if matches!(event.kind, EventKind::Remove(_)) {
                            log.stop = true;
                        }
                        continue;
                    }
                    if let Some(number) = relative.strip_prefix(cookie_prefix.as_bytes()) {
                        if let Some(cookie) = std::str::from_utf8(number)
                            .ok()
                            .and_then(|number| number.parse().ok())
                        {
                            log.cookies.insert(cookie);
                        }
                        continue;
                    }
                    // Butter's, Git's, and jj's own directories, at any
                    // depth, are never part of a workspace's files.
                    if relative.split(|&byte| byte == b'/').any(is_reserved_name) {
                        continue;
                    }
                    log.seq += 1;
                    let seq = log.seq;
                    log.changed.insert(relative.to_vec(), seq);
                    log.mark_changed();
                }
                if log.changed.len() > MAX_REMEMBERED {
                    log.seq += 1;
                    log.valid_from = log.seq;
                    log.changed.clear();
                }
            }
        }
        self.wake.notify_all();
    }

    /// Waits for an event on a new cookie file, so every change made before
    /// now has been recorded. Returns whether it arrived in time.
    fn sync(&self) -> bool {
        let cookie = self.next_cookie.fetch_add(1, Ordering::Relaxed);
        let path = self.watch_dir.join(format!("cookie-{}-{cookie}", self.id));
        // A new file only: never one planted in its place, or a symlink.
        let made = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
            .is_ok();
        let _ = fs::remove_file(&path);
        if !made {
            return false;
        }
        let deadline = Instant::now() + COOKIE_TIMEOUT;
        let mut log = self.log();
        let arrived = loop {
            if log.cookies.contains(&cookie) {
                break true;
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() || log.broken {
                break false;
            }
            log = self
                .wake
                .wait_timeout(log, left)
                .unwrap_or_else(|err| err.into_inner())
                .0;
        };
        // Earlier cookies are done with, including ones that came too late.
        log.cookies.retain(|seen| *seen > cookie);
        drop(log);
        arrived && self.round_trip()
    }

    /// Waits, briefly, for the watcher's event loop to get through what it
    /// was doing. A cookie's event can arrive before the loop adds watches
    /// for directories created in the same batch.
    fn round_trip(&self) -> bool {
        let Some(watcher) = self.watcher.get() else {
            return false;
        };
        let watcher = Arc::clone(watcher);
        let (done, wait) = std::sync::mpsc::channel();
        thread::spawn(move || {
            let answered = watcher
                .lock()
                .unwrap_or_else(|err| err.into_inner())
                .watched_paths()
                .is_ok();
            let _ = done.send(answered);
        });
        wait.recv_timeout(ROUND_TRIP_TIMEOUT).unwrap_or(false)
    }

    /// What changed since `since`.
    fn changes(&self, since: Option<Token>) -> Response {
        let synced = self.sync();
        let mut log = self.log();
        log.last_activity = Instant::now();
        let token = self.token(&log);
        let since = match since {
            Some(since)
                if synced
                    && !log.broken
                    && since.watcher == self.id
                    && since.seq >= log.valid_from
                    && since.seq <= log.seq =>
            {
                since.seq
            }
            _ => return Response::Rescan { token },
        };
        let mut paths: Vec<Vec<u8>> = log.unwatchable.iter().cloned().collect();
        let mut bytes = 0;
        for (path, seq) in &log.changed {
            if *seq > since {
                bytes += path.len() + 8;
                paths.push(path.clone());
            }
        }
        if paths.len() > MAX_PATHS || bytes > protocol::MAX_MESSAGE / 2 {
            return Response::Rescan { token };
        }
        // The asker saves the new token once it has scanned. Until then it
        // may ask with `since` again, so only older changes are forgotten.
        log.changed.retain(|_, seq| *seq > since);
        log.valid_from = log.valid_from.max(since);
        Response::Changes { token, paths }
    }

    fn answer(&self, mut stream: UnixStream) {
        let _ = stream.set_read_timeout(Some(READ_TIMEOUT));
        let _ = stream.set_write_timeout(Some(READ_TIMEOUT));
        let Ok(message) = protocol::receive(&mut stream) else {
            return;
        };
        let response = match Request::decode(&message) {
            Ok(Request::Changes { since }) => self.changes(since),
            Ok(Request::Status) => Response::Status {
                pid: std::process::id(),
                token: self.token(&self.log()),
            },
            Ok(Request::Stop) => {
                self.log().stop = true;
                self.wake.notify_all();
                Response::Stopping
            }
            Err(_) => return,
        };
        let _ = protocol::send(&mut stream, &response.encode());
    }
}

/// Watches the workspace at `options.root` until told to stop, until it's
/// idle for `options.idle`, or until the workspace is gone. Returns at once
/// if another watcher is watching it.
pub fn serve(options: Options) -> Result<()> {
    let root = fs::canonicalize(&options.root)
        .map_err(io_error(format!("reading {}", options.root.display())))?;
    let workspace_dir = root.join(REPO_DIR);
    let dir = watch_dir(&workspace_dir);
    create_private_dir_all(&dir)?;
    make_private(&dir)?;
    if !is_private_dir(&dir) {
        return Err(Error::Watch(format!(
            "{} isn't a private directory",
            dir.display()
        )));
    }
    let Some(_lock) = try_lock_file(&dir.join("lock"))? else {
        return Ok(());
    };

    let now = Instant::now();
    let shared = Arc::new(Shared {
        id: butter_store::durable::random_name(),
        root: root.clone(),
        watch_dir: dir.clone(),
        log: Mutex::new(Log {
            seq: 0,
            valid_from: 0,
            changed: HashMap::new(),
            cookies: HashSet::new(),
            unwatchable: HashSet::new(),
            started: now,
            last_activity: now,
            last_change: now,
            unsettled_since: None,
            broken: false,
            lasting_failure: None,
            stop: false,
        }),
        wake: Condvar::new(),
        next_cookie: AtomicU64::new(0),
        watcher: OnceLock::new(),
    });

    // Changes, but not reads: a scan opens every directory, and counting
    // that would overflow the kernel's queue on every snapshot. Symlinks
    // aren't followed, so a link can't send the watcher outside the
    // workspace.
    let config = Config::default()
        .with_event_kinds(EventKindMask::CORE | EventKindMask::ACCESS_CLOSE)
        .with_follow_symlinks(false);
    let recording = Arc::clone(&shared);
    let mut watcher = RecommendedWatcher::new(move |event| recording.record(event), config)
        .map_err(|err| Error::Watch(format!("can't watch files: {err}")))?;
    let watched = watcher.watch(&root, RecursiveMode::Recursive);
    if let Err(err) = watched {
        let limit = matches!(err.kind, notify::ErrorKind::MaxFilesWatch)
            || matches!(&err.kind, notify::ErrorKind::Io(io) if io.raw_os_error() == Some(28));
        let reason = if limit {
            WATCH_LIMIT.to_owned()
        } else {
            format!("can't watch {}: {err}", root.display())
        };
        return Err(Error::Watch(reason));
    }
    let _ = shared.watcher.set(Arc::new(Mutex::new(watcher)));

    // Listening only once everything is watched, so no command waits on a
    // watcher still setting up.
    let socket = socket_path(&workspace_dir, true).ok_or_else(|| {
        Error::Watch(format!(
            "{} is too long a path for the watcher's socket",
            workspace_dir.display()
        ))
    })?;
    // A socket left by a watcher that crashed; this one holds the lock.
    let _ = fs::remove_file(&socket.path);
    let listener = UnixListener::bind(&socket.path)
        .map_err(io_error(format!("listening on {}", socket.path.display())))?;
    let socket_inode = socket_identity(&socket.path);
    // Up and answering: whatever kept an earlier watcher from working is
    // past.
    for marker in ["failed", super::UNRESPONSIVE] {
        let _ = fs::remove_file(dir.join(marker));
    }

    let answering = Arc::clone(&shared);
    let accepter = thread::spawn(move || accept(&listener, &answering));
    let result = run(&shared, &root, &socket, socket_inode, options);
    shared.log().stop = true;
    let _ = accepter.join();
    // Only its own socket: one in its place belongs to a newer watcher.
    if socket_inode.is_some() && socket_identity(&socket.path) == socket_inode {
        let _ = fs::remove_file(&socket.path);
    }
    if let Some(reason) = shared.log().lasting_failure.clone() {
        write_private(&dir, "failed", reason.as_bytes());
    }
    result
}

/// Answers questions until the watcher stops, each on its own thread so a
/// slow asker can't hold up others. Waits for connections with a timeout
/// rather than blocking, so it notices the stop even when the socket is
/// gone, such as when the workspace was removed.
fn accept(listener: &UnixListener, shared: &Arc<Shared>) {
    use rustix::event::{PollFd, PollFlags, Timespec, poll};
    let timeout = Timespec {
        tv_sec: 0,
        tv_nsec: TICK.as_nanos() as i64,
    };
    while !shared.log().stop {
        let mut fds = [PollFd::new(listener, PollFlags::IN)];
        if !matches!(poll(&mut fds, Some(&timeout)), Ok(ready) if ready > 0) {
            continue;
        }
        if let Ok((stream, _)) = listener.accept() {
            let _ = stream.set_nonblocking(false);
            let shared = Arc::clone(shared);
            thread::spawn(move || shared.answer(stream));
        }
    }
}

/// Runs `on_settled` when changes pause, until it's time to exit.
fn run(
    shared: &Shared,
    root: &Path,
    socket: &SocketPath,
    socket_inode: Option<(u64, u64, i64)>,
    mut options: Options,
) -> Result<()> {
    let identity = workspace_identity(root);
    loop {
        let settled = {
            let log = shared.log();
            let mut log = shared
                .wake
                .wait_timeout(log, TICK)
                .unwrap_or_else(|err| err.into_inner())
                .0;
            if log.stop || log.last_activity.elapsed() > options.idle {
                return Ok(());
            }
            let settled = log.unsettled_since.is_some_and(|since| {
                log.last_change.elapsed() >= options.settle
                    || since.elapsed() >= options.settle_at_most
            });
            if settled {
                log.unsettled_since = None;
            }
            settled
        };
        // A workspace removed or replaced has nothing left to watch, and a
        // watcher whose socket is gone can't be asked anything.
        if identity.is_none()
            || workspace_identity(root) != identity
            || socket_identity(&socket.path) != socket_inode
        {
            return Ok(());
        }
        if settled
            && let Some(on_settled) = options.on_settled.as_mut()
            && !on_settled()
        {
            // Try again once the same pause has passed.
            let mut log = shared.log();
            log.unsettled_since.get_or_insert_with(Instant::now);
            log.last_change = Instant::now();
        }
    }
}

/// A socket file's device, inode, and change time: inode numbers alone get
/// reused.
fn socket_identity(path: &Path) -> Option<(u64, u64, i64)> {
    let metadata = fs::symlink_metadata(path).ok()?;
    let changed = metadata
        .ctime()
        .saturating_mul(1_000_000_000)
        .saturating_add(metadata.ctime_nsec());
    Some((metadata.dev(), metadata.ino(), changed))
}

/// The device and inode of a workspace's `.butter` directory.
fn workspace_identity(root: &Path) -> Option<(u64, u64)> {
    let metadata = fs::symlink_metadata(root.join(REPO_DIR)).ok()?;
    metadata.is_dir().then(|| (metadata.dev(), metadata.ino()))
}
