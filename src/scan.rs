//! Lists the files in a folder that may be synced, with their hashes.

use crate::error::{Error, Kind, Result, err};
use crate::folder::{Folder, State};
use crate::{git::Look, paths};
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub type Hash = [u8; 32];

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FileEntry {
    pub path: String,
    pub size: u64,
    /// Seconds and nanoseconds since 1970.
    pub mtime: (i64, u32),
    pub hash: Hash,
    pub tracked: bool,
    /// Tracked and identical to the current commit.
    pub clean: bool,
    /// Has a conflict copy beside it that nobody merged yet.
    pub unresolved: bool,
}

#[derive(Debug, Default)]
pub struct Scan {
    /// By `paths::key`.
    pub files: BTreeMap<String, FileEntry>,
    pub secrets: Vec<String>,
    pub tracked_secrets: Vec<String>,
    /// Links, nested repos and names Windows cannot use, with the reason.
    pub skipped: Vec<(String, String)>,
}

pub fn stamp(path: &Path) -> std::io::Result<(u64, (i64, u32))> {
    times(&std::fs::symlink_metadata(path)?)
}

fn times(m: &std::fs::Metadata) -> std::io::Result<(u64, (i64, u32))> {
    let time = match m.modified()?.duration_since(UNIX_EPOCH) {
        Ok(d) => (d.as_secs() as i64, d.subsec_nanos()),
        // Before 1970: round down to whole seconds, which is precise enough.
        Err(e) => (-(e.duration().as_secs() as i64) - 1, 0),
    };
    Ok((m.len(), time))
}

/// Gives a file its original time. Not being able to is harmless.
pub fn set_time(path: &Path, (secs, nanos): (i64, u32)) {
    let time = match u64::try_from(secs) {
        Ok(s) => UNIX_EPOCH.checked_add(Duration::from_secs(s) + Duration::from_nanos(nanos.into())),
        Err(_) => UNIX_EPOCH.checked_sub(Duration::from_secs(secs.unsigned_abs())),
    };
    if let (Some(t), Ok(f)) = (time, std::fs::File::options().write(true).open(path)) {
        let _ = f.set_modified(t);
    }
}

pub fn hash_file(path: &Path) -> std::io::Result<Hash> {
    let mut h = blake3::Hasher::new();
    h.update_reader(std::fs::File::open(path)?)?;
    Ok(*h.finalize().as_bytes())
}

pub fn hex(h: &Hash) -> String {
    blake3::Hash::from(*h).to_hex().to_string()
}

/// Hashes from the last scan, reused while size and time are the same.
#[derive(Default, Serialize, Deserialize)]
struct Cache(HashMap<String, (u64, (i64, u32), Hash)>);

fn cache_file(folder: &Folder) -> std::path::PathBuf {
    folder.data().join("hashes.bin")
}

enum Found {
    File(FileEntry),
    Secret(String),
    Skipped(String, String),
    Failed(String),
    Nothing,
}

/// `sending` leaves out conflict copies, which belong to this PC only.
pub fn scan(folder: &Folder, look: &Look, state: &State, sending: bool, save: bool) -> Result<Scan> {
    let mut scan = Scan::default();
    let dirty: HashSet<&str> = look.changes.iter().map(|(_, p)| p.as_str()).collect();
    let unresolved: HashSet<&str> =
        state.conflicts.iter().filter(|(copy, _)| folder.path.join(copy).exists()).map(|(_, original)| original.as_str()).collect();
    let ours = |p: &str| p.split('/').next().is_some_and(|p| p.eq_ignore_ascii_case(".agentsend"));
    let candidates: Vec<(&str, bool, bool)> = look
        .tracked
        .iter()
        .map(|(p, nested)| (p.as_str(), *nested, true))
        .chain(look.others.iter().map(|p| (p.trim_end_matches('/'), p.ends_with('/'), false)))
        .filter(|(p, ..)| !ours(p))
        .collect();
    let dirs: HashSet<&str> = candidates.iter().flat_map(|(p, ..)| p.match_indices('/').map(|(i, _)| &p[..i])).collect();
    let linked: HashSet<&str> = dirs.into_par_iter().filter(|d| paths::is_link(&folder.path.join(d))).collect();

    let cache: Cache = std::fs::read(cache_file(folder)).ok().and_then(|d| postcard::from_bytes(&d).ok()).unwrap_or_default();
    // A file changed again within the clock's precision could keep its time.
    let settled = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs() as i64 - 2;
    let found: Vec<Found> = candidates
        .into_par_iter()
        .map(|(path, nested, tracked)| {
            let skip = |why: &str| Found::Skipped(path.into(), why.into());
            if nested {
                return skip("nested Git repo");
            }
            let full = folder.path.join(path);
            if path.match_indices('/').any(|(i, _)| linked.contains(&path[..i])) {
                return skip("link");
            }
            let Ok(meta) = std::fs::symlink_metadata(&full) else { return Found::Nothing };
            if meta.file_type().is_symlink() {
                return skip("link");
            }
            // A tracked file can be a folder now. What is inside is listed separately.
            if !meta.is_file() {
                return Found::Nothing;
            }
            if let Err(e) = paths::check(path) {
                return skip(&e.message);
            }
            if paths::is_secret(path) && !tracked {
                return Found::Secret(path.into());
            }
            if sending && !tracked && state.conflicts.contains_key(path) {
                return Found::Nothing;
            }
            let hash = |before| match cache.0.get(path) {
                Some(c) if (c.0, c.1) == before => Ok(c.2),
                _ => {
                    let hash = hash_file(&full)?;
                    if stamp(&full)? != before {
                        return Err(std::io::Error::other("changing while being read"));
                    }
                    Ok(hash)
                }
            };
            match times(&meta).and_then(|before| Ok((before, hash(before)?))) {
                Ok(((size, mtime), hash)) => Found::File(FileEntry {
                    path: path.into(),
                    size,
                    mtime,
                    hash,
                    tracked,
                    clean: tracked && !dirty.contains(path),
                    unresolved: unresolved.contains(path),
                }),
                Err(e) => Found::Failed(format!("{path} ({e})")),
            }
        })
        .collect();
    let mut failed = vec![];
    for f in found {
        match f {
            Found::File(f) => {
                if f.tracked && paths::is_secret(&f.path) {
                    scan.tracked_secrets.push(f.path.clone());
                }
                scan.files.insert(paths::key(&f.path), f);
            }
            Found::Secret(p) => scan.secrets.push(p),
            Found::Skipped(p, why) => scan.skipped.push((p, why)),
            Found::Failed(e) => failed.push(e),
            Found::Nothing => {}
        }
    }
    if !failed.is_empty() {
        let more = failed.len().saturating_sub(5);
        failed.truncate(5);
        let tail = if more > 0 { format!(", and {more} more") } else { String::new() };
        return err(Kind::Source, format!("cannot read: {}{tail}", failed.join(", ")));
    }
    if save {
        let entries = scan.files.values().filter(|f| f.mtime.0 < settled);
        let new = Cache(entries.map(|f| (f.path.clone(), (f.size, f.mtime, f.hash))).collect());
        if new.0 != cache.0
            && let Ok(data) = postcard::to_stdvec(&new)
        {
            // Only saves time, so failing to write it does not matter.
            let _ = std::fs::create_dir_all(folder.data());
            let _ = crate::config::write_atomic(&cache_file(folder), &data);
        }
    }
    Ok(scan)
}

/// Fails if a file differs from what the scan saw.
pub fn check_unchanged(root: &Path, f: &FileEntry) -> Result<()> {
    match stamp(&root.join(&f.path)) {
        Ok(s) if s == (f.size, f.mtime) => Ok(()),
        _ => Err(Error::new(Kind::Interrupted, format!("{} changed during the sync. Nothing was applied", f.path))),
    }
}
