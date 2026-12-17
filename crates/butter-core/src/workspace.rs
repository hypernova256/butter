//! Adding, listing, and forgetting workspaces.

use std::ffi::OsStr;
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

use butter_store::{Agent, ChangeId, Commit, ObjectId, Workspace};

use crate::error::{Error, Result, io_error};
use crate::repo::{DEFAULT_WORKSPACE, Repo, create_workspace_dir};
use crate::working_copy;

/// The longest workspace name, so names stay readable in paths and output.
const MAX_NAME_LEN: usize = 64;

/// Checks that `name` can name a workspace and its directory. Names are
/// limited to letters, digits, `.`, `_`, and `-`, and can't start with `.` or
/// `-`, so a name can never reach outside the workspaces folder.
pub fn validate_name(name: &str) -> Result<()> {
    let valid = !name.is_empty()
        && name.len() <= MAX_NAME_LEN
        && !name.starts_with(['.', '-'])
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'));
    if valid {
        Ok(())
    } else {
        Err(Error::InvalidWorkspaceName(name.to_owned()))
    }
}

/// The folder that holds this repository's workspaces:
/// `~/.butter/workspaces/<repository name>-<ID>`.
pub fn workspaces_dir(repo: &Repo) -> Result<PathBuf> {
    let home = std::env::home_dir()
        .filter(|home| home.is_absolute())
        .ok_or_else(|| Error::Damaged("can't find your home directory".to_owned()))?;
    let repo_name: String = repo
        .repo_dir()
        .parent()
        .and_then(Path::file_name)
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default()
        .chars()
        .map(|c| match c {
            'a'..='z' | 'A'..='Z' | '0'..='9' | '.' | '_' | '-' => c,
            _ => '_',
        })
        .collect();
    let repo_name = repo_name.trim_start_matches(['.', '-']);
    let repo_name = if repo_name.is_empty() {
        "repo"
    } else {
        repo_name
    };
    let id = repo.repo_id()?;
    Ok(home
        .join(".butter")
        .join("workspaces")
        .join(format!("{repo_name}-{}", &id[..8])))
}

/// The directory of the named workspace.
pub fn path(repo: &Repo, name: &str) -> Result<PathBuf> {
    let workspace = repo
        .view()
        .workspaces
        .get(name)
        .ok_or_else(|| Error::UnknownWorkspace(name.to_owned()))?;
    Ok(workspace_path(repo, workspace))
}

pub(crate) fn workspace_path(repo: &Repo, workspace: &Workspace) -> PathBuf {
    if workspace.path.is_empty() {
        repo.repo_dir()
            .parent()
            .expect("the repository directory has a parent")
            .to_owned()
    } else {
        PathBuf::from(OsStr::from_bytes(&workspace.path))
    }
}

/// Adds a workspace whose working copy is a new commit on top of `base`, and
/// checks out its files. Returns the workspace's directory.
pub fn add(repo: &mut Repo, name: &str, base: ObjectId, agent: Option<Agent>) -> Result<PathBuf> {
    validate_name(name)?;
    if repo.view().workspaces.contains_key(name) {
        return Err(Error::WorkspaceExists(name.to_owned()));
    }
    let dir = workspaces_dir(repo)?.join(name);
    if dir.exists() {
        return Err(Error::WorkspaceExists(name.to_owned()));
    }

    let base_tree = repo.read_commit(&base)?.tree;
    let signature = repo.signature();
    let commit = Commit {
        tree: base_tree,
        parents: vec![base],
        change_id: ChangeId::random(),
        author: signature.clone(),
        committer: signature,
        description: String::new(),
    };
    let commit_id = repo.store().write(&commit)?;

    fs::create_dir_all(&dir).map_err(io_error(format!("creating {}", dir.display())))?;
    create_workspace_dir(&dir, repo.repo_dir(), name, commit_id, base_tree)?;

    let workspace = Workspace {
        commit: commit_id,
        path: dir.as_os_str().as_bytes().to_vec(),
        agent,
    };
    repo.transact(format!("add workspace {name}"), None, |view| {
        if view.workspaces.contains_key(name) {
            return Err(Error::WorkspaceExists(name.to_owned()));
        }
        view.heads.remove(&base);
        view.heads.insert(commit_id);
        view.workspaces.insert(name.to_owned(), workspace);
        Ok(())
    })?;

    // Opening the workspace and snapshotting it finishes the pending checkout.
    let mut new_workspace = repo.open_other(&dir)?;
    working_copy::snapshot(&mut new_workspace)?;
    Ok(dir)
}

/// Removes a workspace from the repository. Its working-copy commit stays
/// unless it's empty. With `delete`, the workspace's files are recorded and
/// then its directory is deleted.
pub fn forget(repo: &mut Repo, name: &str, delete: bool) -> Result<()> {
    if name == DEFAULT_WORKSPACE {
        return Err(Error::CantForget(
            "the default workspace can't be forgotten".to_owned(),
        ));
    }
    if name == repo.workspace_name() {
        return Err(Error::CantForget(format!(
            "run this from another workspace to forget {name}"
        )));
    }
    let dir = path(repo, name)?;
    if delete {
        // Record anything the workspace hasn't yet, so deleting the files
        // loses nothing tracked.
        let mut other = repo.open_other(&dir)?;
        working_copy::snapshot(&mut other)?;
        drop(other);
        repo.reload()?;
    }

    let commit_id = repo.workspace_commit(name)?;
    let commit = repo.read_commit(&commit_id)?;
    let unused = commit.description.is_empty()
        && commit.parents.len() == 1
        && repo.read_commit(&commit.parents[0])?.tree == commit.tree;
    repo.transact(format!("forget workspace {name}"), None, |view| {
        let workspace = view
            .workspaces
            .remove(name)
            .ok_or_else(|| Error::UnknownWorkspace(name.to_owned()))?;
        if workspace.commit != commit_id {
            return Err(Error::WorkspaceChanged(name.to_owned()));
        }
        if unused && view.heads.remove(&commit_id) {
            view.heads
                .extend(commit.parents.iter().filter(|p| **p != ObjectId::ROOT));
        }
        Ok(())
    })?;

    if delete {
        fs::remove_dir_all(&dir).map_err(io_error(format!("deleting {}", dir.display())))?;
    }
    Ok(())
}
