//! Changes a folder with a backup, and undoes changes.
//!
//! The backup is written first and doubles as a journal: if anything fails or
//! the PC loses power, it is used to put everything back.

use crate::error::{Context, Error, Kind, Result, err};
use crate::folder::Folder;
use crate::git::{Git, RepoState};
use crate::paths;
use crate::plan::Op;
use crate::quick::{self, Item, Now, Time};
use crate::scan::{self, FileEntry, Hash, hash_file, hex};
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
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
    /// Files that only changed between upper and lower case: old and new name.
    #[serde(default)]
    pub renamed: Vec<(String, String)>,
    pub git: Option<(RepoState, RepoState)>,
}

/// Folder with verified incoming content.
pub struct Staging {
    pub dir: PathBuf,
    /// For a new folder: where each file belongs. They are stored in that
    /// layout, so whole folders can be moved into place at once.
    layout: Option<HashMap<Hash, String>>,
    /// Complete files. Asking Windows for each one would be slow.
    stored: Mutex<HashSet<Hash>>,
}

impl Staging {
    pub fn open(folder: &Folder) -> Result<Staging> {
        let dir = folder.data().join("staging");
        std::fs::create_dir_all(&dir).context("cannot create staging folder")?;
        let mut staging = Staging { dir, layout: None, stored: Mutex::default() };
        staging.stored = Mutex::new(staging.check());
        Ok(staging)
    }

    /// Files here are kept after an interruption, whatever their names are.
    pub fn tree(&self) -> PathBuf {
        self.dir.join("tree")
    }

    /// Prepares to fill a folder that is still empty.
    pub fn lay_out(&mut self, ops: &[Op]) -> Result<()> {
        let files = placed_by_move(ops);
        let folders: HashSet<PathBuf> = files.values().filter_map(|f| self.tree().join(&f.path).parent().map(Path::to_path_buf)).collect();
        folders.par_iter().try_for_each(std::fs::create_dir_all).context("cannot create staging folder")?;
        // Content left from an interrupted sync.
        files.par_iter().try_for_each(|(hash, f)| {
            if !self.has(hash) {
                return Ok(());
            }
            let from = self.path(hash);
            scan::set_time(&from, f.mtime);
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

    /// Writes content under a temporary name, then moves it once verified.
    pub fn temp(&self) -> PathBuf {
        self.dir.join(format!("{}.part", crate::config::random_hex(8)))
    }

    /// Where a large file grows while it arrives.
    pub fn partial(&self, hash: &Hash) -> PathBuf {
        self.dir.join(format!("{}.partial", hex(hash)))
    }

    /// How much of each large file arrived before an interruption.
    pub fn partials<'a>(&self, files: impl Iterator<Item = &'a FileEntry>) -> HashMap<Hash, u64> {
        files
            .filter(|f| f.size > scan::SMALL)
            .map(|f| (f.hash, f.size, std::fs::metadata(self.partial(&f.hash)).map_or(0, |m| m.len())))
            .filter(|(_, size, have)| *have > 0 && have < size)
            .map(|(hash, _, have)| (hash, have))
            .collect()
    }

    /// Copies a local file in, if it still has the expected content.
    pub fn copy_from(&self, from: &Path, hash: &Hash) -> Result<bool> {
        let temp = self.temp();
        let ok = std::fs::copy(from, &temp).is_ok() && hash_file(&temp).is_ok_and(|h| h == *hash);
        if ok {
            // The source may be read-only, which would block moving it later.
            clear_readonly(&temp);
            std::fs::rename(&temp, self.path(hash)).context("cannot stage a file")?;
            self.add([*hash]);
        } else {
            let _ = std::fs::remove_file(&temp);
        }
        Ok(ok)
    }

    pub fn clear(&self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }

    /// Keeps what an interrupted sync finished, and removes damaged files.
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

/// Files with the same content share one staged file. The last one moves it,
/// and the others get copies.
pub fn placed_by_move(ops: &[Op]) -> HashMap<Hash, &FileEntry> {
    ops.iter().filter_map(Op::incoming).map(|f| (f.hash, f)).collect()
}

/// Moves a folder into place, at once if nothing is in the way.
fn move_tree(from: &Path, to: &Path) -> std::io::Result<()> {
    for e in std::fs::read_dir(from)? {
        let e = e?;
        let target = to.join(e.file_name());
        if !e.file_type()?.is_dir() {
            move_new(&e.path(), &target)?;
        } else if target.exists() || std::fs::rename(e.path(), &target).is_err() {
            // For example while a virus scanner has a file inside open.
            std::fs::create_dir_all(&target)?;
            move_tree(&e.path(), &target)?;
        }
    }
    Ok(())
}

/// What the caller already knows, to avoid asking Git or reading files again.
#[derive(Default)]
pub struct Facts<'a> {
    pub now: Option<&'a Now>,
    /// The folder holds no files yet, and the staging folder has the layout.
    pub fresh: bool,
    /// Size and time of files whose content will match the staged version.
    pub matching: HashMap<String, (u64, Time)>,
    /// Names to change between upper and lower case: old and new.
    pub renamed: Vec<(String, String)>,
}

impl Facts<'_> {
    /// Details of those files, as they are now.
    fn index_items(&self, root: &Path) -> HashMap<String, Item> {
        let Some(now) = self.now.filter(|_| !self.matching.is_empty()) else { return HashMap::new() };
        let Some(found) = quick::walk(root, &now.skip) else { return HashMap::new() };
        self.matching
            .iter()
            .filter_map(|(path, stamp)| Some((path, stamp, found.items.get(&paths::key(path))?)))
            .filter(|(_, stamp, item)| item.kind == quick::Kind::File && item.stamp() == **stamp)
            .map(|(path, _, item)| (path.clone(), *item))
            .collect()
    }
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

pub fn now() -> (String, String) {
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

/// Changes whenever a sync or restore starts to change the folder.
pub fn backups_item(folder: &Folder) -> Option<Item> {
    Item::of(&backups_dir(folder)).ok()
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
            || !self.renamed.is_empty()
            || self.git.as_ref().is_some_and(|(b, a)| {
                let was_empty = b.head.commit().is_none() && b.refs.is_empty() && b.index.is_empty();
                (!was_empty && b.head != a.head)
                    || (!was_empty && b.index != a.index)
                    || b.refs.iter().any(|(n, s)| a.refs.get(n) != Some(s))
                    || b.stash.iter().any(|s| !a.stash.contains(s))
            })
    }

    fn remove(&self, folder: &Folder, git: &Git) -> Result<()> {
        // A state without commits or staged files needs no protection.
        if self.git.as_ref().is_some_and(|(b, _)| !b.tips().is_empty() || !b.index.is_empty()) {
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

/// `pins` protect the old state, and are set together with the first change.
fn set_repo(git: &Git, pins: &str, from: &RepoState, to: &RepoState, known: impl FnOnce() -> HashMap<String, Item>) -> Result<()> {
    git.set_refs(pins, &from.refs, &to.refs)?;
    if !from.head.same_place(&to.head) {
        git.set_head(&to.head)?;
    }
    if from.stash != to.stash {
        git.set_stash(&to.stash)?;
    }
    if from.index != to.index {
        let new = git.dir().join("agentsend/index.new");
        git.write_index(&to.index, &known(), &new)?;
        std::fs::rename(&new, git.dir().join("index")).context("cannot update staged files")?;
    }
    Ok(())
}

/// Checks that every operation can work, before anything changes.
pub fn preflight(folder: &Folder, ops: &[Op]) -> Result<()> {
    let going: HashSet<String> = ops.iter().filter(|o| matches!(o, Op::Delete(_))).map(|o| paths::key(o.path())).collect();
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

fn survivor(root: &Path, rel: &str, going: &HashSet<String>) -> Option<String> {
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
    facts: &Facts,
) -> Result<Option<String>> {
    if !facts.fresh {
        preflight(folder, ops)?;
    } else if !is_empty(&folder.path) {
        return err(Kind::Interrupted, "files appeared there during the sync. Nothing was applied");
    }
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
        renamed: facts.renamed.clone(),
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
        let mut pins = String::new();
        if let Some((before, _)) = repo {
            // Checked again under the lock, since the comparison took time.
            let same = facts.now.is_some_and(|n| n.same_git(git));
            if !same && git.state()? != *before {
                return err(Kind::Interrupted, "the other repo changed during the sync. Nothing was applied");
            }
            let staged = facts.now.is_none_or(|n| n.look.has_staged());
            pins = git.pins(&backup.id, before, staged, &git.dir().join("agentsend/index.pin"))?;
        }
        backup.save(folder)?;
        change(folder, git, ops, repo, staging, &backup, facts, &pins)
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

#[allow(clippy::too_many_arguments)]
fn change(
    folder: &Folder,
    git: &Git,
    ops: &[Op],
    repo: Option<(&RepoState, &RepoState)>,
    staging: &Staging,
    backup: &Backup,
    facts: &Facts,
    pins: &str,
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
    let last = placed_by_move(ops);
    let incoming: Vec<&FileEntry> = ops.iter().filter_map(Op::incoming).collect();
    let (movers, copiers): (Vec<&FileEntry>, Vec<_>) = incoming.iter().partition(|f| last[&f.hash].path == f.path);
    let busy = |f: &FileEntry, e| Error::new(Kind::Busy, format!("cannot write {}: {e}. Nothing was applied", f.path));
    let copy = |f: &FileEntry, to: &Path| -> Result<()> {
        parent(to)?;
        let temp = staging.temp();
        std::fs::copy(staging.path(&f.hash), &temp).context("cannot copy a file")?;
        scan::set_time(&temp, f.mtime);
        move_new(&temp, to).map_err(|e| busy(f, e))
    };
    if facts.fresh && !ops.is_empty() {
        copiers.par_iter().try_for_each(|f| copy(f, &staging.tree().join(&f.path)))?;
        move_tree(&staging.tree(), root).map_err(|e| Error::new(Kind::Busy, format!("cannot write files: {e}. Nothing was applied")))?;
    } else {
        for f in &incoming {
            let to = root.join(&f.path);
            if to.is_dir() {
                // Only folders that became empty reach this point, as `preflight` checked.
                remove_empty_tree(&to);
            }
        }
        copiers.par_iter().try_for_each(|f| copy(f, &paths::join(root, &f.path)?))?;
        movers.par_iter().try_for_each(|f| {
            let to = paths::join(root, &f.path)?;
            parent(&to)?;
            let from = staging.path(&f.hash);
            scan::set_time(&from, f.mtime);
            move_new(&from, &to).map_err(|e| busy(f, e))
        })?;
    }
    set_case(root, facts.renamed.iter().map(|(_, new)| new));
    #[cfg(debug_assertions)]
    crash_point("files");
    if let Some((before, after)) = repo {
        set_repo(git, pins, before, after, || facts.index_items(&folder.path))?;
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

/// True if there is nothing except Git's and our own data.
pub fn is_empty(root: &Path) -> bool {
    std::fs::read_dir(root)
        .is_ok_and(|d| d.flatten().all(|e| e.file_name().eq_ignore_ascii_case(".git") || e.file_name().eq_ignore_ascii_case(".agentsend")))
}

/// Gives files and their folders these exact names, where only upper and lower
/// case differ. Windows finds them either way, so not being able to is harmless.
fn set_case<'a>(root: &Path, paths: impl Iterator<Item = &'a String>) {
    // By depth, so a folder is renamed before what is inside.
    let mut folders: BTreeMap<(usize, &str), HashMap<String, &str>> = BTreeMap::new();
    for path in paths.filter(|p| paths::join(root, p).is_ok()) {
        let mut start = 0;
        for (depth, name) in path.split('/').enumerate() {
            folders.entry((depth, path[..start].trim_end_matches('/'))).or_default().insert(paths::key(name), name);
            start += name.len() + 1;
        }
    }
    for ((_, folder), names) in folders {
        let dir = root.join(folder);
        for e in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
            let Ok(now) = e.file_name().into_string() else { continue };
            if let Some(name) = names.get(&paths::key(&now)).filter(|n| **n != now) {
                let _ = move_new(&e.path(), &dir.join(name));
            }
        }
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
    set_case(&folder.path, backup.renamed.iter().map(|(old, _)| old));
    if let Some((before, _)) = &backup.git {
        let current = git.state()?;
        if current != *before {
            set_repo(git, "", &current, before, HashMap::new)?;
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
    let renamed = backup.renamed.iter().map(|(old, new)| (new.clone(), old.clone())).collect();
    let facts = Facts { renamed, ..Facts::default() };
    out.undo_id = apply(folder, git, &ops, pair, &staging, &format!("restore {id}"), &facts)?;
    staging.clear();
    // The next sync must compare again instead of trusting what it last saw.
    let mut state = folder.state()?;
    for c in &backup.files {
        // Removing a conflict copy is not the same as merging it.
        let original = state.conflicts.get(&c.path).cloned();
        for peer in state.peers.values_mut() {
            for path in [Some(&c.path), original.as_ref()].into_iter().flatten() {
                peer.base.remove(&paths::key(path));
            }
        }
    }
    folder.save_state(&state)?;
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn case_changes_reach_folders_and_files() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("src/inner")).unwrap();
        std::fs::write(dir.path().join("src/inner/app.ts"), "1").unwrap();
        std::fs::write(dir.path().join("src/other.ts"), "2").unwrap();
        set_case(dir.path(), ["Src/Inner/App.ts".to_string(), "missing/x".into()].iter());
        let names = |p: &str| -> Vec<String> {
            let mut all: Vec<_> =
                std::fs::read_dir(dir.path().join(p)).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
            all.sort();
            all
        };
        assert_eq!(
            (names(""), names("Src"), names("Src/Inner")),
            (vec!["Src".into()], vec!["Inner".into(), "other.ts".into()], vec!["App.ts".into()])
        );
    }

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
