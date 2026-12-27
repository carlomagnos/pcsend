//! Changes a folder with a backup, and undoes changes.
//!
//! The backup is written first and doubles as a journal: if anything fails or
//! the PC loses power, it is used to put everything back.

use crate::error::{Context, Error, Kind, Result, err};
use crate::folder::Folder;
use crate::git::{Git, RepoState};
use crate::paths;
use crate::plan::Op;
use crate::scan::{self, FileEntry, Hash, hash_file, hex};
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const KEEP: usize = 10;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Change {
    pub path: String,
    /// Content before and after, as hex. `None` means the file did not exist.
    pub before: Option<String>,
    pub after: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Backup {
    pub id: String,
    pub created: String,
    pub reason: String,
    /// False while changes are being applied.
    pub done: bool,
    pub files: Vec<Change>,
    pub git: Option<(RepoState, RepoState)>,
}

/// Folder with verified incoming content, named by hash.
pub struct Staging {
    pub dir: PathBuf,
}

impl Staging {
    pub fn open(folder: &Folder) -> Result<Staging> {
        let dir = folder.data().join("staging");
        std::fs::create_dir_all(&dir).context("cannot create staging folder")?;
        Ok(Staging { dir })
    }

    pub fn path(&self, hash: &Hash) -> PathBuf {
        self.dir.join(hex(hash))
    }

    pub fn has(&self, hash: &Hash) -> bool {
        self.path(hash).exists()
    }

    /// Writes content under a temporary name, then moves it once verified.
    pub fn temp(&self) -> PathBuf {
        self.dir.join(format!("{}.part", crate::config::random_hex(8)))
    }

    /// Copies a local file in, if it still has the expected content.
    pub fn copy_from(&self, from: &Path, hash: &Hash) -> Result<bool> {
        let temp = self.temp();
        let ok = std::fs::copy(from, &temp).is_ok() && hash_file(&temp).is_ok_and(|h| h == *hash);
        if ok {
            // The source may be read-only, which would block moving it later.
            clear_readonly(&temp);
            std::fs::rename(&temp, self.path(hash)).context("cannot stage a file")?;
        } else {
            let _ = std::fs::remove_file(&temp);
        }
        Ok(ok)
    }

    pub fn clear(&self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }

    /// Removes damaged or half-written files that an interrupted sync left.
    pub fn check(&self) {
        let all: Vec<PathBuf> = std::fs::read_dir(&self.dir).into_iter().flatten().flatten().map(|e| e.path()).collect();
        all.par_iter().for_each(|p| {
            let good = p.file_name().and_then(|n| n.to_str()).is_some_and(|n| hash_file(p).is_ok_and(|h| hex(&h) == n));
            if !good {
                let _ = std::fs::remove_file(p);
            }
        });
    }
}

fn clear_readonly(path: &Path) {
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
fn move_new(from: &Path, to: &Path) -> std::io::Result<()> {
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

fn parent(path: &Path) -> Result<()> {
    std::fs::create_dir_all(path.parent().expect("inside a folder")).context(format!("cannot create the folder for {}", path.display()))
}

fn remove_empty_parents(root: &Path, path: &Path) {
    for dir in path.ancestors().skip(1).take_while(|d| *d != root) {
        if std::fs::remove_dir(dir).is_err() {
            break;
        }
    }
}

fn now() -> (String, String) {
    let secs = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs() as i64;
    let (days, t) = (secs.div_euclid(86_400), secs.rem_euclid(86_400));
    // Days to calendar date, by Howard Hinnant's algorithm.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    let (h, mi, s) = (t / 3600, t / 60 % 60, t % 60);
    (format!("{y:04}{m:02}{d:02}-{h:02}{mi:02}{s:02}"), format!("{y:04}-{m:02}-{d:02}T{h:02}:{mi:02}:{s:02}Z"))
}

fn backups_dir(folder: &Folder) -> PathBuf {
    folder.data().join("backups")
}

impl Backup {
    fn dir(&self, folder: &Folder) -> PathBuf {
        backups_dir(folder).join(&self.id)
    }

    /// Where the old content of a file is kept.
    fn old(&self, folder: &Folder, path: &str) -> PathBuf {
        self.dir(folder).join("files").join(path)
    }

    fn save(&self, folder: &Folder) -> Result<()> {
        let data = serde_json::to_vec_pretty(self).expect("backup always serializes");
        let file = self.dir(folder).join("backup.json");
        crate::config::write_atomic(&file, &data)?;
        std::fs::File::options().write(true).open(&file).and_then(|f| f.sync_all()).context("cannot save the backup record")
    }

    /// True if undoing this would bring something back or move something.
    fn matters(&self) -> bool {
        self.files.iter().any(|c| c.before.is_some())
            || self.git.as_ref().is_some_and(|(b, a)| {
                let was_empty = b.head.commit().is_none() && b.refs.is_empty() && b.index.is_empty();
                (!was_empty && b.head != a.head)
                    || (!was_empty && b.index != a.index)
                    || b.refs.iter().any(|(n, s)| a.refs.get(n) != Some(s))
                    || b.stash.iter().any(|s| !a.stash.contains(s))
            })
    }

    fn remove(&self, folder: &Folder, git: &Git) -> Result<()> {
        if self.git.is_some() {
            git.unpin(&self.id)?;
        }
        std::fs::remove_dir_all(self.dir(folder)).context("cannot remove an old backup")
    }
}

/// Newest first.
pub fn list(folder: &Folder) -> Vec<Backup> {
    let mut all: Vec<Backup> = std::fs::read_dir(backups_dir(folder))
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| serde_json::from_slice(&std::fs::read(e.path().join("backup.json")).ok()?).ok())
        .collect();
    all.sort_by(|a, b| b.id.cmp(&a.id));
    all
}

/// Our own `index.lock`, so no other Git command changes staged files meanwhile.
struct IndexLock {
    path: PathBuf,
}

impl IndexLock {
    fn take(git: &Git) -> Result<IndexLock> {
        let path = git.dir().join("index.lock");
        std::fs::File::options()
            .write(true)
            .create_new(true)
            .open(&path)
            .map_err(|_| Error::new(Kind::Busy, "another Git command is running in the folder"))?;
        Ok(IndexLock { path })
    }
}

impl Drop for IndexLock {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

fn set_repo(git: &Git, from: &RepoState, to: &RepoState) -> Result<()> {
    git.set_refs(&from.refs, &to.refs)?;
    if from.head != to.head {
        git.set_head(&to.head)?;
    }
    if from.stash != to.stash {
        git.set_stash(&to.stash)?;
    }
    if from.index != to.index {
        let new = git.dir().join("agentsend/index.new");
        git.write_index(&to.index, &new)?;
        std::fs::rename(&new, git.dir().join("index")).context("cannot update staged files")?;
    }
    Ok(())
}

/// Checks that every operation can work, before anything changes.
pub fn preflight(folder: &Folder, ops: &[Op]) -> Result<()> {
    let going: std::collections::HashSet<String> =
        ops.iter().filter(|o| matches!(o, Op::Delete(_))).map(|o| paths::key(o.path())).collect();
    ops.par_iter().try_for_each(|op| {
        let Op::Add(f) = op else { return Ok(()) };
        let full = paths::join(&folder.path, &f.path)?;
        for (i, _) in f.path.match_indices('/') {
            let dir = &f.path[..i];
            let at = folder.path.join(dir);
            if at.exists() && !at.is_dir() && !going.contains(&paths::key(dir)) {
                return err(Kind::Rejected, format!("{dir} is a protected file there, but a folder here"));
            }
        }
        if full.is_dir() {
            if let Some(left) = survivor(&folder.path, &f.path, &going) {
                return err(Kind::Rejected, format!("{} is a file here, but a folder there with protected content: {left}", f.path));
            }
        } else if std::fs::symlink_metadata(&full).is_ok() {
            return err(Kind::Interrupted, format!("{} appeared during the sync. Nothing was applied", f.path));
        }
        Ok(())
    })
}

fn survivor(root: &Path, rel: &str, going: &std::collections::HashSet<String>) -> Option<String> {
    for e in std::fs::read_dir(root.join(rel)).ok()?.flatten() {
        let path = format!("{rel}/{}", e.file_name().to_string_lossy());
        if e.file_type().is_ok_and(|t| t.is_dir()) {
            if let Some(x) = survivor(root, &path, going) {
                return Some(x);
            }
        } else if !going.contains(&paths::key(&path)) {
            return Some(path);
        }
    }
    None
}

/// Applies everything or nothing. Returns the backup if undoing it would matter.
pub fn apply(
    folder: &Folder,
    git: &Git,
    ops: &[Op],
    repo: Option<(&RepoState, &RepoState)>,
    staging: &Staging,
    reason: &str,
) -> Result<Option<String>> {
    preflight(folder, ops)?;
    let (stamp, created) = now();
    let backup = Backup {
        id: format!("{stamp}-{}", crate::config::random_hex(2)),
        created,
        reason: reason.into(),
        done: false,
        files: ops
            .iter()
            .map(|op| {
                let (before, after) = match op {
                    Op::Add(f) => (None, Some(f)),
                    Op::Replace(old, new) => (Some(old), Some(new)),
                    Op::Delete(old) => (Some(old), None),
                };
                Change { path: op.path().into(), before: before.map(|f| hex(&f.hash)), after: after.map(|f| hex(&f.hash)) }
            })
            .collect(),
        git: repo.map(|(a, b)| (a.clone(), b.clone())),
    };
    std::fs::create_dir_all(backup.dir(folder).join("files")).context("cannot create the backup")?;
    let lock = repo.map(|_| IndexLock::take(git)).transpose();
    let lock = match lock {
        Ok(l) => l,
        Err(e) => {
            let _ = std::fs::remove_dir_all(backup.dir(folder));
            return Err(e);
        }
    };
    let result = (|| {
        if let Some((before, _)) = repo {
            // Checked again under the lock, since the comparison took time.
            if git.state()? != *before {
                return err(Kind::Interrupted, "the other repo changed during the sync. Nothing was applied");
            }
            git.pin(&backup.id, before, &git.dir().join("agentsend/index.pin"))?;
        }
        backup.save(folder)?;
        change(folder, git, ops, repo, staging, &backup)
    })();
    drop(lock);
    if let Err(e) = result {
        return match rollback(folder, git, &backup) {
            Ok(()) => Err(e),
            Err(r) => err(
                Kind::Internal,
                format!("{e}. Undoing it also failed: {r}. The backup {} is kept and will be tried again on the next sync", backup.id),
            ),
        };
    }
    let backup = Backup { done: true, ..backup };
    if backup.matters() {
        backup.save(folder)?;
        for old in list(folder).into_iter().filter(|b| b.done).skip(KEEP) {
            let _ = old.remove(folder, git);
        }
        Ok(Some(backup.id))
    } else {
        backup.remove(folder, git)?;
        Ok(None)
    }
}

fn change(
    folder: &Folder,
    git: &Git,
    ops: &[Op],
    repo: Option<(&RepoState, &RepoState)>,
    staging: &Staging,
    backup: &Backup,
) -> Result<()> {
    let root = &folder.path;
    ops.par_iter().try_for_each(|op| {
        let (Op::Replace(old, _) | Op::Delete(old)) = op else { return Ok(()) };
        scan::check_unchanged(root, old)?;
        let from = paths::join(root, &old.path)?;
        let to = backup.old(folder, &old.path);
        parent(&to)?;
        move_new(&from, &to).map_err(|e| Error::new(Kind::Busy, format!("cannot replace {}: {e}. Nothing was applied", old.path)))?;
        if matches!(op, Op::Delete(_)) {
            remove_empty_parents(root, &from);
        }
        #[cfg(debug_assertions)]
        crash_point("moved");
        Ok(())
    })?;
    // Files with the same content share one staged file. The last one moves it.
    let mut last: HashMap<Hash, &str> = HashMap::new();
    let incoming: Vec<&FileEntry> = ops.iter().filter_map(Op::incoming).collect();
    for f in &incoming {
        last.insert(f.hash, &f.path);
        let to = root.join(&f.path);
        if to.is_dir() {
            // Only folders that became empty reach this point, as `preflight` checked.
            remove_empty_tree(&to);
        }
    }
    let (movers, copiers): (Vec<&FileEntry>, Vec<_>) = incoming.into_iter().partition(|f| last[&f.hash] == f.path);
    let place = |f: &FileEntry, copy: bool| -> Result<()> {
        let to = paths::join(root, &f.path)?;
        parent(&to)?;
        let mut from = staging.path(&f.hash);
        if copy {
            let temp = staging.temp();
            std::fs::copy(&from, &temp).context("cannot copy a file")?;
            from = temp;
        }
        scan::set_time(&from, f.mtime);
        move_new(&from, &to).map_err(|e| Error::new(Kind::Busy, format!("cannot write {}: {e}. Nothing was applied", f.path)))
    };
    copiers.par_iter().try_for_each(|f| place(f, true))?;
    movers.par_iter().try_for_each(|f| place(f, false))?;
    #[cfg(debug_assertions)]
    crash_point("files");
    if let Some((before, after)) = repo {
        set_repo(git, before, after)?;
    }
    #[cfg(debug_assertions)]
    crash_point("git");
    Ok(())
}

/// Lets tests simulate a failure or a power cut. Not in release builds.
#[cfg(debug_assertions)]
fn crash_point(name: &str) {
    if std::env::var("AGENTSEND_TEST_CRASH").is_ok_and(|v| v == name) {
        std::process::exit(99);
    }
}

fn remove_empty_tree(dir: &Path) {
    for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        if e.file_type().is_ok_and(|t| t.is_dir()) {
            remove_empty_tree(&e.path());
        }
    }
    let _ = std::fs::remove_dir(dir);
}

fn matches(path: &Path, hash: &Option<String>) -> bool {
    match hash {
        Some(h) => hash_file(path).is_ok_and(|x| hex(&x) == *h),
        None => std::fs::symlink_metadata(path).is_err(),
    }
}

/// Puts everything back after an unfinished change.
fn rollback(folder: &Folder, git: &Git, backup: &Backup) -> Result<()> {
    for c in &backup.files {
        let at = paths::join(&folder.path, &c.path)?;
        let old = backup.old(folder, &c.path);
        if c.after.is_some() && c.before != c.after && matches(&at, &c.after) && (c.before.is_none() || old.exists()) {
            clear_readonly(&at);
            std::fs::remove_file(&at).context(format!("cannot undo {}", c.path))?;
            if c.before.is_none() {
                remove_empty_parents(&folder.path, &at);
            }
        }
    }
    for c in backup.files.iter().filter(|c| c.before.is_some()) {
        let old = backup.old(folder, &c.path);
        if old.exists() {
            let at = paths::join(&folder.path, &c.path)?;
            parent(&at)?;
            move_new(&old, &at).context(format!("cannot put back {}", c.path))?;
        }
    }
    if let Some((before, _)) = &backup.git {
        let current = git.state()?;
        if current != *before {
            set_repo(git, &current, before)?;
        }
    }
    backup.remove(folder, git)
}

/// Finishes undoing a change that a crash or power cut interrupted.
/// The caller must hold the folder lock.
pub fn recover(folder: &Folder, git: &Git) -> Result<Option<String>> {
    let mut undone = None;
    for b in list(folder).into_iter().filter(|b| !b.done) {
        // With the folder lock held, an empty lock file can only be ours.
        let stale = folder.path.join(".git/index.lock");
        if b.git.is_some() && std::fs::metadata(&stale).is_ok_and(|m| m.len() == 0) {
            let _ = std::fs::remove_file(stale);
        }
        rollback(folder, git, &b)?;
        undone = Some(b.id);
    }
    Ok(undone)
}

#[derive(Debug, Default, Serialize)]
pub struct Restored {
    pub restored: Vec<String>,
    pub removed: Vec<String>,
    /// Added by that sync but edited since, so they were kept.
    pub kept: Vec<String>,
    pub branches: Vec<String>,
    pub head: Option<String>,
    pub undo_id: Option<String>,
}

/// Brings back the state from before a sync, after backing up the current one.
pub fn restore(folder: &Folder, git: &Git, id: &str) -> Result<Restored> {
    let _lock = folder.lock()?;
    recover(folder, git)?;
    if folder.repo {
        git.check_supported(Kind::Rejected)?;
    }
    let backup = list(folder)
        .into_iter()
        .find(|b| b.id == id)
        .ok_or_else(|| Error::new(Kind::Usage, format!("no backup {id} in {}", folder.path.display())))?;
    let staging = Staging::open(folder)?;
    let mut out = Restored::default();
    let mut ops = vec![];
    for c in &backup.files {
        let at = paths::join(&folder.path, &c.path)?;
        if matches(&at, &c.before) {
            continue;
        }
        let current = match std::fs::symlink_metadata(&at) {
            Ok(m) if m.is_file() => {
                let (size, mtime) = scan::stamp(&at).context("cannot read a file")?;
                let hash = hash_file(&at).context(format!("cannot read {}", c.path))?;
                Some(FileEntry { path: c.path.clone(), size, mtime, hash, tracked: false, clean: false, unresolved: false })
            }
            _ => None,
        };
        let Some(before) = &c.before else {
            match current {
                Some(f) if Some(hex(&f.hash)) == c.after => {
                    out.removed.push(c.path.clone());
                    ops.push(Op::Delete(f));
                }
                Some(_) => out.kept.push(c.path.clone()),
                None => {}
            }
            continue;
        };
        let old = backup.old(folder, &c.path);
        let hash = *blake3::Hash::from_hex(before).map_err(|_| Error::new(Kind::Checksum, "the backup record is damaged"))?.as_bytes();
        if !staging.has(&hash) && !staging.copy_from(&old, &hash)? {
            return err(Kind::Checksum, format!("the backup of {} is missing or damaged. Nothing was changed", c.path));
        }
        let (size, mtime) = scan::stamp(&old).context("cannot read the backup")?;
        let f = FileEntry { path: c.path.clone(), size, mtime, hash, tracked: false, clean: false, unresolved: false };
        out.restored.push(c.path.clone());
        ops.push(match current {
            Some(cur) => Op::Replace(cur, f),
            None => Op::Add(f),
        });
    }
    let repo = match &backup.git {
        Some((before, after)) => {
            let current = git.state()?;
            let mut target = current.clone();
            for name in before.refs.keys().chain(after.refs.keys()) {
                let (b, a) = (before.refs.get(name), after.refs.get(name));
                if a == b || current.refs.get(name) == b {
                    continue;
                }
                match b {
                    Some(sha) => target.refs.insert(name.clone(), sha.clone()),
                    // Added by that sync: removed unless it has moved on since.
                    None if current.refs.get(name) == a => target.refs.remove(name),
                    None => continue,
                };
                out.branches.push(crate::git::short(name).to_string());
            }
            target.head = before.head.clone();
            target.index = before.index.clone();
            let newer = current.stash.iter().filter(|s| !before.stash.contains(s) && !after.stash.contains(s));
            target.stash = newer.chain(&before.stash).cloned().collect();
            // If the branch had moved on, its restored position decides the commit.
            if let crate::git::Head::Branch(name, commit) = &mut target.head {
                *commit = target.refs.get(name).cloned();
            }
            out.head = Some(target.head.label());
            Some((current, target))
        }
        None => None,
    };
    let pair = repo.as_ref().map(|(a, b)| (a, b));
    out.undo_id = apply(folder, git, &ops, pair, &staging, &format!("restore {id}"))?;
    staging.clear();
    // The next sync must compare again instead of trusting what it last saw.
    let mut state = folder.state()?;
    for peer in state.peers.values_mut() {
        for c in &backup.files {
            peer.base.remove(&paths::key(&c.path));
        }
    }
    folder.save_state(&state)?;
    Ok(out)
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
