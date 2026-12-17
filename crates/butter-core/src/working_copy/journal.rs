//! A record of a checkout in progress. It exists from just before checkout
//! changes the first file until the new state is saved, so a checkout that
//! stops partway is finished by the next command instead of being mistaken
//! for edits.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use butter_store::ObjectId;
use butter_store::durable::write_atomic;
use butter_store::encoding::{Reader, Writer};

use crate::error::{Error, Result, io_error};

const FORMAT_VERSION: u8 = 1;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Journal {
    pub from_tree: ObjectId,
    pub to_tree: ObjectId,
    /// The working-copy commit the files are being updated to.
    pub commit_id: ObjectId,
}

fn journal_path(repo_dir: &Path) -> PathBuf {
    repo_dir.join("working_copy").join("checkout")
}

impl Journal {
    pub fn load(repo_dir: &Path) -> Result<Option<Self>> {
        let path = journal_path(repo_dir);
        let data = match fs::read(&path) {
            Ok(data) => data,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(err) => return Err(io_error(format!("reading {}", path.display()))(err)),
        };
        let invalid = |err| Error::Damaged(format!("{} is invalid: {err}", path.display()));
        let mut r = Reader::new(&data);
        r.version(FORMAT_VERSION).map_err(invalid)?;
        let journal = Self {
            from_tree: r.object_id().map_err(invalid)?,
            to_tree: r.object_id().map_err(invalid)?,
            commit_id: r.object_id().map_err(invalid)?,
        };
        r.finish().map_err(invalid)?;
        Ok(Some(journal))
    }

    pub fn save(&self, repo_dir: &Path) -> Result<()> {
        let mut w = Writer::default();
        w.u8(FORMAT_VERSION);
        w.object_id(&self.from_tree);
        w.object_id(&self.to_tree);
        w.object_id(&self.commit_id);
        let path = journal_path(repo_dir);
        write_atomic(&path, &w.into_bytes())
            .map_err(io_error(format!("writing {}", path.display())))
    }

    pub fn remove(repo_dir: &Path) -> Result<()> {
        let path = journal_path(repo_dir);
        match fs::remove_file(&path) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(err) => Err(io_error(format!("removing {}", path.display()))(err)),
        }
    }
}
