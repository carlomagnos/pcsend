//! A synced folder and what agentsend remembers about it.

use crate::error::{Context, Error, Kind, Result, err};
use crate::git::Git;
use crate::scan::Hash;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs::File;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone)]
pub struct Folder {
    pub path: PathBuf,
    pub repo: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PeerState {
    /// Random value both PCs store, to recognise the same folder.
    pub link: String,
    /// Content both PCs had after their last sync.
    pub base: BTreeMap<String, Hash>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct State {
    pub peers: BTreeMap<String, PeerState>,
    /// Conflict copies on this PC, and the file each one belongs to.
    pub conflicts: BTreeMap<String, String>,
}

/// Held while a folder is being changed.
pub struct FolderLock(#[allow(dead_code)] File);

impl Folder {
    pub fn at(path: &Path) -> Folder {
        Folder { path: path.into(), repo: path.join(".git").exists() }
    }

    /// The folder to send, with a clear error for places that would surprise.
    pub fn source(path: Option<&Path>) -> Result<Folder> {
        let path = std::path::absolute(path.unwrap_or(Path::new("."))).context("cannot find the folder")?;
        if !path.is_dir() {
            return err(Kind::Usage, format!("{} is not a folder", path.display()));
        }
        let folder = Folder::at(&path);
        if !folder.repo
            && let Some(parent) = path.ancestors().skip(1).find(|p| p.join(".git").exists())
        {
            return err(Kind::Usage, format!("{} is inside the repo {}. Sync that folder instead", path.display(), parent.display()));
        }
        Ok(folder)
    }

    pub fn name(&self) -> Result<String> {
        let name = self.path.file_name().and_then(|n| n.to_str()).unwrap_or("");
        crate::paths::check_name(name).map_err(|_| Error::new(Kind::Usage, format!("cannot sync {}", self.path.display())))?;
        Ok(name.to_string())
    }

    pub fn git(&self, home: &Path) -> Result<Git> {
        if self.repo { Ok(Git::repo(&self.path)) } else { Git::plain(&self.path, home) }
    }

    /// Where backups and records live. Never synced.
    pub fn data(&self) -> PathBuf {
        if self.repo { self.path.join(".git/agentsend") } else { self.path.join(".agentsend") }
    }

    pub fn state(&self) -> Result<State> {
        let file = self.data().join("state.bin");
        match std::fs::read(&file) {
            Ok(d) => postcard::from_bytes(&d)
                .map_err(|_| Error::new(Kind::Setup, format!("{} is damaged. Delete it to start fresh", file.display()))),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(State::default()),
            Err(e) => Err(e).context("cannot read sync records"),
        }
    }

    pub fn save_state(&self, state: &State) -> Result<()> {
        std::fs::create_dir_all(self.data()).context("cannot create records folder")?;
        let data = postcard::to_stdvec(state).map_err(|e| Error::new(Kind::Internal, e.to_string()))?;
        let file = self.data().join("state.bin");
        if std::fs::read(&file).is_ok_and(|old| old == data) {
            return Ok(());
        }
        crate::config::write_atomic(&file, &data)
    }

    pub fn lock(&self) -> Result<FolderLock> {
        std::fs::create_dir_all(self.data()).context("cannot create records folder")?;
        let file = File::options().create(true).truncate(false).write(true).open(self.data().join("lock")).context("cannot lock folder")?;
        match file.try_lock() {
            Ok(()) => Ok(FolderLock(file)),
            Err(std::fs::TryLockError::Error(e)) => Err(e).context("cannot lock folder"),
            Err(std::fs::TryLockError::WouldBlock) => {
                err(Kind::Busy, format!("{} is already being synced or restored", self.path.display()))
            }
        }
    }
}
