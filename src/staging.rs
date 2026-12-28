//! The hidden folder where incoming files are put together and checked.

use crate::error::{Context, Kind, Result, err};
use crate::files::{self, FileEntry, Hash, hash_file, hex};
use rayon::prelude::*;
use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

/// Held while something arrives in an inbox.
pub struct Lock(#[allow(dead_code)] File);

pub fn lock(data: &Path) -> Result<Lock> {
    std::fs::create_dir_all(data).context("cannot create the staging folder")?;
    let file = File::options().create(true).truncate(false).write(true).open(data.join("lock")).context("cannot lock the inbox")?;
    match file.try_lock() {
        Ok(()) => Ok(Lock(file)),
        Err(std::fs::TryLockError::Error(e)) => Err(e).context("cannot lock the inbox"),
        Err(std::fs::TryLockError::WouldBlock) => err(Kind::Busy, "it is still receiving something else"),
    }
}

/// True while something arrives. Holds the lock for a moment only, and the receiver waits for that.
pub fn arriving(data: &Path) -> bool {
    let file = File::options().write(true).open(data.join("lock"));
    file.is_ok_and(|f| matches!(f.try_lock(), Err(std::fs::TryLockError::WouldBlock)))
}

/// Folder with verified incoming content.
pub struct Staging {
    pub dir: PathBuf,
    /// Where each file belongs. They are stored in that layout, so a finished
    /// folder can be moved into place at once.
    layout: Option<HashMap<Hash, String>>,
    /// Complete files. Asking Windows for each one would be slow.
    stored: Mutex<HashSet<Hash>>,
}

impl Staging {
    pub fn open(data: &Path) -> Result<Staging> {
        let dir = data.join("staging");
        std::fs::create_dir_all(&dir).context("cannot create staging folder")?;
        let mut staging = Staging { dir, layout: None, stored: Mutex::default() };
        staging.stored = Mutex::new(staging.check());
        Ok(staging)
    }

    /// Files here are kept after an interruption, whatever their names are.
    pub fn tree(&self) -> PathBuf {
        self.dir.join("tree")
    }

    /// Decides where every file goes, and creates the folders.
    pub fn lay_out(&mut self, list: &[FileEntry]) -> Result<()> {
        let files = placed_by_move(list);
        let folders: HashSet<PathBuf> = files.values().filter_map(|f| self.tree().join(&f.path).parent().map(Path::to_path_buf)).collect();
        folders.par_iter().try_for_each(std::fs::create_dir_all).context("cannot create staging folder")?;
        // Content left from an interrupted transfer.
        files.par_iter().try_for_each(|(hash, f)| {
            if !self.has(hash) {
                return Ok(());
            }
            let from = self.path(hash);
            files::set_time(&from, f.mtime);
            std::fs::rename(from, self.tree().join(&f.path)).context("cannot stage a file")
        })?;
        self.layout = Some(files.into_iter().map(|(h, f)| (h, f.path.clone())).collect());
        Ok(())
    }

    pub fn path(&self, hash: &Hash) -> PathBuf {
        match self.layout.as_ref().and_then(|l| l.get(hash)) {
            Some(rel) => self.tree().join(rel),
            None => self.dir.join(hex(hash)),
        }
    }

    pub fn has(&self, hash: &Hash) -> bool {
        self.stored.lock().unwrap().contains(hash)
    }

    /// Records that the content of a file is complete.
    pub fn add(&self, hashes: impl IntoIterator<Item = Hash>) {
        self.stored.lock().unwrap().extend(hashes);
    }

    /// Where a large file grows while it arrives.
    pub fn partial(&self, hash: &Hash) -> PathBuf {
        self.dir.join(format!("{}.partial", hex(hash)))
    }

    /// How much of each large file arrived before an interruption.
    pub fn partials<'a>(&self, files: impl Iterator<Item = &'a FileEntry>) -> HashMap<Hash, u64> {
        files
            .filter(|f| f.size > files::SMALL)
            .map(|f| (f.hash, f.size, std::fs::metadata(self.partial(&f.hash)).map_or(0, |m| m.len())))
            .filter(|(_, size, have)| *have > 0 && have < size)
            .map(|(hash, _, have)| (hash, have))
            .collect()
    }

    pub fn clear(&self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }

    /// Keeps what an interrupted transfer finished, and removes damaged files.
    fn check(&self) -> HashSet<Hash> {
        fn all(dir: &Path, out: &mut Vec<PathBuf>) {
            for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
                if e.file_type().is_ok_and(|t| t.is_dir()) { all(&e.path(), out) } else { out.push(e.path()) }
            }
        }
        let mut old = vec![];
        all(&self.tree(), &mut old);
        old.par_iter().for_each(|p| {
            if let Ok(h) = hash_file(p) {
                let _ = std::fs::rename(p, self.dir.join(hex(&h)));
            }
        });
        let _ = std::fs::remove_dir_all(self.tree());
        let mut files = vec![];
        all(&self.dir, &mut files);
        let keep = |p: &PathBuf| {
            // Checked as a whole once the rest has arrived.
            if p.extension().is_some_and(|e| e == "partial") {
                return None;
            }
            let hash = hash_file(p).ok().filter(|h| p.file_name().and_then(|n| n.to_str()) == Some(&hex(h)));
            if hash.is_none() {
                let _ = std::fs::remove_file(p);
            }
            hash
        };
        files.par_iter().filter_map(keep).collect()
    }
}

/// Files with the same content arrive once. The last one gets it, and the
/// others get copies.
pub fn placed_by_move(list: &[FileEntry]) -> HashMap<Hash, &FileEntry> {
    list.iter().map(|f| (f.hash, f)).collect()
}

pub fn clear_readonly(path: &Path) {
    if let Ok(m) = std::fs::metadata(path) {
        let mut p = m.permissions();
        if p.readonly() {
            #[allow(clippy::permissions_set_readonly_false)]
            p.set_readonly(false);
            let _ = std::fs::set_permissions(path, p);
        }
    }
}

/// Moves a file and fails if the target exists. Waits out short locks, such as a virus scan.
pub fn move_new(from: &Path, to: &Path) -> std::io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    let wide = |p: &Path| -> Vec<u16> {
        // The prefix allows paths longer than 260 characters.
        let full = std::path::absolute(p).unwrap_or(p.into());
        let text = full.as_os_str().to_string_lossy().starts_with(r"\\");
        let prefix = if text { "" } else { r"\\?\" };
        prefix.encode_utf16().chain(full.as_os_str().encode_wide()).chain([0]).collect()
    };
    let (a, b) = (wide(from), wide(to));
    let mut wait = 20;
    loop {
        // SAFETY: both strings are null-terminated and outlive the call.
        let ok = unsafe { windows_sys::Win32::Storage::FileSystem::MoveFileExW(a.as_ptr(), b.as_ptr(), 0) };
        if ok != 0 {
            return Ok(());
        }
        let e = std::io::Error::last_os_error();
        // 5: access denied, 32: in use by another program.
        if !matches!(e.raw_os_error(), Some(5 | 32)) || wait > 700 {
            return Err(e);
        }
        std::thread::sleep(Duration::from_millis(wait));
        wait *= 2;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn move_new_never_replaces() {
        let dir = tempfile::tempdir().unwrap();
        let (a, b) = (dir.path().join("a"), dir.path().join("b"));
        std::fs::write(&a, "new").unwrap();
        std::fs::write(&b, "old").unwrap();
        assert!(move_new(&a, &b).is_err());
        assert_eq!(std::fs::read_to_string(&b).unwrap(), "old");
    }
}
