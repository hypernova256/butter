//! The watcher process: records which paths change, and answers commands
//! asking what changed since their last snapshot.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant};

use notify::event::{AccessKind, AccessMode, EventKind};
use notify::{RecursiveMode, Watcher};

use super::protocol::{self, Request, Response};
use super::{Token, WATCH_DIR, socket_path, watch_dir};
use crate::error::{Error, Result, io_error};
use crate::repo::{REPO_DIR, create_private_dir_all, make_private, try_lock_file};

/// How long a question waits for its cookie's event before answering that
/// everything needs a scan.
const COOKIE_TIMEOUT: Duration = Duration::from_secs(2);

/// The most paths an answer lists; past this a full scan is about as fast.
const MAX_PATHS: usize = 50_000;

/// The most paths remembered between questions, so a watcher nobody asks
/// doesn't grow without bound.
const MAX_REMEMBERED: usize = 1_000_000;

/// How often the watcher checks whether to record edits, stop, or exit.
const TICK: Duration = Duration::from_millis(100);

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
    last_activity: Instant,
    last_change: Instant,
    /// When changes started that `on_settled` hasn't seen.
    unsettled_since: Option<Instant>,
    stop: bool,
}

impl Log {
    /// Forgets every change: tokens from before can't be answered.
    fn lose_track(&mut self) {
        self.seq += 1;
        self.valid_from = self.seq;
        self.changed.clear();
        self.mark_changed();
    }

    fn mark_changed(&mut self) {
        let now = Instant::now();
        self.last_activity = now;
        self.last_change = now;
        self.unsettled_since.get_or_insert(now);
    }
}

struct Shared {
    id: String,
    root: PathBuf,
    watch_dir: PathBuf,
    log: Mutex<Log>,
    wake: Condvar,
    next_cookie: AtomicU64,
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
            Err(_) => log.lose_track(),
            Ok(event) => {
                if event.need_rescan() {
                    log.lose_track();
                }
                // Reads change nothing, and a snapshot reading a file must
                // not count as a change to it.
                let read = matches!(
                    event.kind,
                    EventKind::Access(kind) if kind != AccessKind::Close(AccessMode::Write)
                );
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
                    if let Some(rest) = relative.strip_prefix(REPO_DIR.as_bytes())
                        && (rest.is_empty() || rest[0] == b'/')
                    {
                        if let Some(cookie) = cookie_number(rest) {
                            log.cookies.insert(cookie);
                        }
                        continue;
                    }
                    if read {
                        continue;
                    }
                    log.seq += 1;
                    let seq = log.seq;
                    log.changed.insert(relative.to_vec(), seq);
                    log.mark_changed();
                }
                if log.changed.len() > MAX_REMEMBERED {
                    log.lose_track();
                }
            }
        }
        self.wake.notify_all();
    }

    /// What changed since `since`. Waits for a cookie first, so every
    /// change made before the question is in the answer.
    fn changes(&self, since: Option<Token>) -> Response {
        let cookie = self.next_cookie.fetch_add(1, Ordering::Relaxed);
        let path = self.watch_dir.join(format!("cookie-{cookie}"));
        let made = fs::File::create(&path).is_ok();
        let _ = fs::remove_file(&path);

        let deadline = Instant::now() + COOKIE_TIMEOUT;
        let mut log = self.log();
        let mut seen = false;
        if made {
            loop {
                if log.cookies.remove(&cookie) {
                    seen = true;
                    break;
                }
                let left = deadline.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    break;
                }
                log = self
                    .wake
                    .wait_timeout(log, left)
                    .unwrap_or_else(|err| err.into_inner())
                    .0;
            }
        }
        log.last_activity = Instant::now();
        let token = self.token(&log);
        let since = match since {
            Some(since)
                if seen
                    && since.watcher == self.id
                    && since.seq >= log.valid_from
                    && since.seq <= log.seq =>
            {
                since.seq
            }
            _ => return Response::Rescan { token },
        };
        let mut paths = Vec::new();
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

    fn answer(&self, stream: &mut UnixStream) {
        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
        let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
        let Ok(message) = protocol::receive(stream) else {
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
        let _ = protocol::send(stream, &response.encode());
    }
}

/// The number in a cookie's path below `.butter`, such as
/// `/watch/cookie-12`.
fn cookie_number(below_repo_dir: &[u8]) -> Option<u64> {
    let prefix = format!("/{WATCH_DIR}/cookie-");
    let digits = below_repo_dir.strip_prefix(prefix.as_bytes())?;
    std::str::from_utf8(digits).ok()?.parse().ok()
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
    let socket = socket_path(&workspace_dir, true).ok_or_else(|| {
        Error::Watch(format!(
            "{} is too long a path for the watcher's socket, and there's no \
             private runtime directory to put it in",
            workspace_dir.display()
        ))
    })?;
    let Some(_lock) = try_lock_file(&dir.join("lock"))? else {
        return Ok(());
    };
    // A socket left by a watcher that crashed.
    let _ = fs::remove_file(&socket);
    let listener = UnixListener::bind(&socket)
        .map_err(io_error(format!("listening on {}", socket.display())))?;

    let now = Instant::now();
    let shared = Arc::new(Shared {
        id: butter_store::durable::random_name(),
        root: root.clone(),
        watch_dir: dir,
        log: Mutex::new(Log {
            seq: 0,
            valid_from: 0,
            changed: HashMap::new(),
            cookies: HashSet::new(),
            last_activity: now,
            last_change: now,
            unsettled_since: None,
            stop: false,
        }),
        wake: Condvar::new(),
        next_cookie: AtomicU64::new(0),
    });
    let recording = Arc::clone(&shared);
    let mut watcher = notify::recommended_watcher(move |event| recording.record(event))
        .map_err(|err| Error::Watch(format!("can't watch files: {err}")))?;
    watcher
        .watch(&root, RecursiveMode::Recursive)
        .map_err(|err| Error::Watch(format!("can't watch {}: {err}", root.display())))?;

    let answering = Arc::clone(&shared);
    let accepter = thread::spawn(move || accept(&listener, &answering));

    let result = run(&shared, &root, options);
    shared.log().stop = true;
    let _ = accepter.join();
    let _ = fs::remove_file(&socket);
    drop(watcher);
    result
}

/// Answers questions until the watcher stops. Waits for connections with a
/// timeout rather than blocking, so it notices the stop even when the socket
/// is gone, such as when the workspace was removed.
fn accept(listener: &UnixListener, shared: &Shared) {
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
        if let Ok((mut stream, _)) = listener.accept() {
            // Accepted sockets inherit nothing, but be sure answers block.
            let _ = stream.set_nonblocking(false);
            shared.answer(&mut stream);
        }
    }
}

/// Runs `on_settled` when changes pause, until it's time to exit.
fn run(shared: &Shared, root: &Path, mut options: Options) -> Result<()> {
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
        // A workspace removed or replaced has nothing left to watch.
        if identity.is_none() || workspace_identity(root) != identity {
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

/// The device and inode of a workspace's `.butter` directory.
fn workspace_identity(root: &Path) -> Option<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    let metadata = fs::symlink_metadata(root.join(REPO_DIR)).ok()?;
    metadata.is_dir().then(|| (metadata.dev(), metadata.ino()))
}
