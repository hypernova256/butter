//! Opening repositories and recording operations.
//!
//! A repository's metadata lives in `.butter/` at the root of its working
//! copy:
//!
//! - `store/` holds every object, including operations and views.
//! - `op_head` names the latest operation. Replacing this file atomically is
//!   what commits an operation, so a crash leaves the repository at either the
//!   previous operation or the new one.
//! - `lock` is held by the process using the repository, so operations never
//!   run concurrently.
//! - `working_copy/` records what the files on disk were last snapshotted as.

use std::fs::{self, File, TryLockError};
use std::io;
use std::path::{Path, PathBuf};

use butter_store::durable::write_atomic;
use butter_store::{
    ChangeId, Commit, ObjectId, Operation, Signature, Store, Timestamp, Tree, View,
};

use crate::config::{self, Config};
use crate::error::{Error, Result, io_error};

pub const REPO_DIR: &str = ".butter";
pub const DEFAULT_WORKSPACE: &str = "default";
const OP_HEAD_FILE: &str = "op_head";
const LOCK_FILE: &str = "lock";

pub struct Repo {
    root: PathBuf,
    dir: PathBuf,
    store: Store,
    config: Config,
    op_id: ObjectId,
    operation: Operation,
    view: View,
    /// Held until the repository is dropped. Closing the file releases it.
    _lock: File,
}

/// The current time in the local time zone.
pub fn now() -> Timestamp {
    let zoned = jiff::ZonedDateTime::now();
    Timestamp {
        millis: zoned.timestamp().as_millisecond(),
        tz_offset_minutes: (zoned.offset().seconds() / 60) as i16,
    }
}

impl Repo {
    /// Creates a repository in `root` with an empty working-copy commit.
    pub fn init(root: &Path, global_config: Option<&Path>) -> Result<Repo> {
        let dir = root.join(REPO_DIR);
        if dir.exists() {
            return Err(Error::AlreadyExists(root.to_owned()));
        }
        let config = config::load(root, global_config)?;
        fs::create_dir(&dir).map_err(io_error(format!("creating {}", dir.display())))?;
        let store = Store::init(&dir.join("store"))?;

        let empty_tree = store.write(&Tree::default())?;
        let signature = signature(&config, now());
        let commit = Commit {
            tree: empty_tree,
            parents: vec![ObjectId::ROOT],
            change_id: ChangeId::random(),
            author: signature.clone(),
            committer: signature,
            description: String::new(),
        };
        let commit_id = store.write(&commit)?;
        let view = View {
            heads: [commit_id].into(),
            working_copies: [(DEFAULT_WORKSPACE.to_owned(), commit_id)].into(),
        };
        let operation = Operation {
            parents: Vec::new(),
            view: store.write(&view)?,
            time: now(),
            user: operation_user(&config),
            host: hostname(),
            description: "initialize repository".to_owned(),
            undo_of: None,
        };
        let op_id = store.write(&operation)?;
        store.flush()?;

        crate::working_copy::State::new(commit_id, empty_tree).save(&dir)?;
        // Written last: a repository without an op head is incomplete.
        write_op_head(&dir, &op_id)?;

        Repo::open(root, global_config, &mut || {})
    }

    /// Opens the repository containing `start`. Calls `on_wait` if another
    /// process holds the repository lock, then waits for it.
    pub fn open(
        start: &Path,
        global_config: Option<&Path>,
        on_wait: &mut dyn FnMut(),
    ) -> Result<Repo> {
        let root = start
            .ancestors()
            .find(|dir| dir.join(REPO_DIR).is_dir())
            .ok_or_else(|| Error::NotARepository(start.to_owned()))?
            .to_owned();
        let dir = root.join(REPO_DIR);

        let lock_path = dir.join(LOCK_FILE);
        let lock = File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&lock_path)
            .map_err(io_error(format!("opening {}", lock_path.display())))?;
        match lock.try_lock() {
            Ok(()) => {}
            Err(TryLockError::WouldBlock) => {
                on_wait();
                lock.lock()
                    .map_err(io_error(format!("locking {}", lock_path.display())))?;
            }
            Err(TryLockError::Error(err)) => {
                return Err(io_error(format!("locking {}", lock_path.display()))(err));
            }
        }

        let op_id = read_op_head(&dir, &root)?;
        let store = Store::open(&dir.join("store"));
        store.remove_stray_files()?;
        remove_checkout_leftovers(&dir)?;
        let operation: Operation = store.read(&op_id)?;
        let view: View = store.read(&operation.view)?;
        let config = config::load(&root, global_config)?;

        Ok(Repo {
            root,
            dir,
            store,
            config,
            op_id,
            operation,
            view,
            _lock: lock,
        })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub(crate) fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn store(&self) -> &Store {
        &self.store
    }

    pub fn config(&self) -> &Config {
        &self.config
    }

    pub fn op_id(&self) -> ObjectId {
        self.op_id
    }

    pub fn operation(&self) -> &Operation {
        &self.operation
    }

    pub fn view(&self) -> &View {
        &self.view
    }

    /// The commit checked out in the default workspace.
    pub fn working_copy_commit_id(&self) -> Result<ObjectId> {
        self.view
            .working_copies
            .get(DEFAULT_WORKSPACE)
            .copied()
            .ok_or_else(|| Error::Damaged("the default workspace has no commit".to_owned()))
    }

    /// A signature for the configured user at the current time.
    pub fn signature(&self) -> Signature {
        signature(&self.config, now())
    }

    pub fn read_commit(&self, id: &ObjectId) -> Result<Commit> {
        if *id == ObjectId::ROOT {
            return Ok(self.root_commit());
        }
        Ok(self.store.read(id)?)
    }

    /// The virtual root commit that every history starts from. It isn't
    /// stored, so its tree is the ID of the empty tree.
    pub fn root_commit(&self) -> Commit {
        let nobody = Signature {
            name: String::new(),
            email: String::new(),
            timestamp: Timestamp {
                millis: 0,
                tz_offset_minutes: 0,
            },
        };
        Commit {
            tree: empty_tree_id(),
            parents: Vec::new(),
            change_id: ChangeId::ROOT,
            author: nobody.clone(),
            committer: nobody,
            description: String::new(),
        }
    }

    /// Records `view` as the new state of the repository.
    pub fn commit_operation(
        &mut self,
        view: View,
        description: impl Into<String>,
        undo_of: Option<ObjectId>,
    ) -> Result<ObjectId> {
        let operation = Operation {
            parents: vec![self.op_id],
            view: self.store.write(&view)?,
            time: now(),
            user: operation_user(&self.config),
            host: hostname(),
            description: description.into(),
            undo_of,
        };
        let op_id = self.store.write(&operation)?;
        self.store.flush()?;
        write_op_head(&self.dir, &op_id)?;

        self.op_id = op_id;
        self.operation = operation;
        self.view = view;
        Ok(op_id)
    }
}

pub fn empty_tree_id() -> ObjectId {
    use butter_store::StoredObject;
    ObjectId::hash(
        butter_store::object::ObjectKind::Tree,
        &Tree::default().encode(),
    )
}

fn signature(config: &Config, timestamp: Timestamp) -> Signature {
    Signature {
        name: config.user.name.clone().unwrap_or_default(),
        email: config.user.email.clone().unwrap_or_default(),
        timestamp,
    }
}

fn operation_user(config: &Config) -> String {
    config
        .user
        .email
        .clone()
        .or_else(|| std::env::var("USER").ok())
        .unwrap_or_default()
}

fn hostname() -> String {
    rustix::system::uname()
        .nodename()
        .to_string_lossy()
        .into_owned()
}

/// Deletes files a crashed checkout left in its temporary directory.
fn remove_checkout_leftovers(dir: &Path) -> Result<()> {
    let tmp = dir.join(crate::working_copy::CHECKOUT_TMP_DIR);
    let entries = match fs::read_dir(&tmp) {
        Ok(entries) => entries,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(io_error(format!("listing {}", tmp.display()))(err)),
    };
    for entry in entries {
        let path = entry
            .map_err(io_error(format!("listing {}", tmp.display())))?
            .path();
        fs::remove_file(&path).map_err(io_error(format!("removing {}", path.display())))?;
    }
    Ok(())
}

fn write_op_head(dir: &Path, op_id: &ObjectId) -> Result<()> {
    let path = dir.join(OP_HEAD_FILE);
    write_atomic(&path, format!("{op_id}\n").as_bytes())
        .map_err(io_error(format!("writing {}", path.display())))
}

fn read_op_head(dir: &Path, root: &Path) -> Result<ObjectId> {
    let path = dir.join(OP_HEAD_FILE);
    let text = match fs::read_to_string(&path) {
        Ok(text) => text,
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            return Err(Error::IncompleteInit(root.to_owned()));
        }
        Err(err) => return Err(io_error(format!("reading {}", path.display()))(err)),
    };
    ObjectId::from_hex(text.trim()).ok_or_else(|| {
        Error::Damaged(format!(
            "{} doesn't contain an operation ID",
            path.display()
        ))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn init_then_open() {
        let dir = tempfile::tempdir().unwrap();
        let repo = Repo::init(dir.path(), None).unwrap();
        let commit_id = repo.working_copy_commit_id().unwrap();
        let op_id = repo.op_id();
        drop(repo);

        let nested = dir.path().join("a/b");
        fs::create_dir_all(&nested).unwrap();
        let repo = Repo::open(&nested, None, &mut || {}).unwrap();
        assert_eq!(repo.root(), dir.path());
        assert_eq!(repo.op_id(), op_id);
        assert_eq!(repo.working_copy_commit_id().unwrap(), commit_id);
        let commit = repo.read_commit(&commit_id).unwrap();
        assert_eq!(commit.parents, vec![ObjectId::ROOT]);
        assert_eq!(commit.tree, empty_tree_id());
    }

    #[test]
    fn init_refuses_an_existing_repository() {
        let dir = tempfile::tempdir().unwrap();
        drop(Repo::init(dir.path(), None).unwrap());
        assert!(matches!(
            Repo::init(dir.path(), None),
            Err(Error::AlreadyExists(_))
        ));
    }

    #[test]
    fn reports_interrupted_init() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir(dir.path().join(REPO_DIR)).unwrap();
        assert!(matches!(
            Repo::open(dir.path(), None, &mut || {}),
            Err(Error::IncompleteInit(_))
        ));
    }

    #[test]
    fn open_outside_a_repository_fails() {
        let dir = tempfile::tempdir().unwrap();
        assert!(matches!(
            Repo::open(dir.path(), None, &mut || {}),
            Err(Error::NotARepository(_))
        ));
    }

    #[test]
    fn operations_persist_across_opens() {
        let dir = tempfile::tempdir().unwrap();
        let mut repo = Repo::init(dir.path(), None).unwrap();
        let first_op = repo.op_id();
        let mut view = repo.view().clone();
        view.heads.insert(ObjectId::from_bytes([7; 32]));
        let op_id = repo.commit_operation(view.clone(), "test", None).unwrap();
        drop(repo);

        let repo = Repo::open(dir.path(), None, &mut || {}).unwrap();
        assert_eq!(repo.op_id(), op_id);
        assert_eq!(repo.view(), &view);
        assert_eq!(repo.operation().parents, vec![first_op]);
    }
}
