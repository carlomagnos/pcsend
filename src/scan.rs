//! Lists the files in a folder that may be synced, with their hashes.

use crate::error::{Error, Kind, Result, err};
use crate::folder::{Folder, State};
use crate::paths;
use crate::quick::{self, Item, Known, Now, settled};
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;
use std::time::{Duration, UNIX_EPOCH};

pub type Hash = [u8; 32];

/// Files up to this size are read into memory whole.
pub const SMALL: u64 = 1 << 20;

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
    /// Git's IDs for small files, by content.
    pub blobs: HashMap<Hash, [u8; 20]>,
    pub secrets: Vec<String>,
    pub tracked_secrets: Vec<String>,
    /// Links, nested repos and names Windows cannot use, with the reason.
    pub skipped: Vec<(String, String)>,
}

pub fn stamp(path: &Path) -> std::io::Result<(u64, (i64, u32))> {
    Ok(Item::of(path)?.stamp())
}

/// Gives a file its original time. Not being able to is harmless.
pub fn set_time(path: &Path, mtime: (i64, u32)) {
    if let Ok(f) = std::fs::File::options().write(true).open(path) {
        set_file_time(&f, mtime);
    }
}

pub fn set_file_time(file: &std::fs::File, (secs, nanos): (i64, u32)) -> bool {
    let time = match u64::try_from(secs) {
        Ok(s) => UNIX_EPOCH.checked_add(Duration::from_secs(s) + Duration::from_nanos(nanos.into())),
        Err(_) => UNIX_EPOCH.checked_sub(Duration::from_secs(secs.unsigned_abs())),
    };
    time.is_some_and(|t| file.set_modified(t).is_ok())
}

pub fn hash_file(path: &Path) -> std::io::Result<Hash> {
    hash_open(&std::fs::File::open(path)?, path)
}

/// Opening is the slow part of reading a small file, so it happens once.
fn hash_open(mut file: &std::fs::File, path: &Path) -> std::io::Result<Hash> {
    let mut h = blake3::Hasher::new();
    let size = file.metadata()?.len();
    if size > SMALL {
        // Uses every core.
        h.update_mmap_rayon(path)?;
    } else {
        let mut data = Vec::with_capacity(size as usize + 1);
        std::io::Read::read_to_end(&mut file, &mut data)?;
        h.update(&data);
    }
    Ok(*h.finalize().as_bytes())
}

/// A small file with its contents. `None` if it changed meanwhile.
pub fn read_small(path: &Path) -> std::io::Result<Option<(Contents, Vec<u8>)>> {
    let file = std::fs::File::open(path)?;
    let look = || Ok::<_, std::io::Error>(Item::new(&file.metadata()?)?.stamp());
    let before = look()?;
    let mut data = Vec::with_capacity(before.0.min(SMALL) as usize + 1);
    // It may have grown a lot since it was listed.
    std::io::Read::read_to_end(&mut std::io::Read::take(&file, SMALL + 1), &mut data)?;
    let whole = data.len() as u64 == before.0 && before.0 <= SMALL && look()? == before;
    Ok(whole.then(|| ((before.0, before.1, *blake3::hash(&data).as_bytes()), data)))
}

type Contents = (u64, (i64, u32), Hash);

/// Size, time and hash. `None` if the file changed meanwhile.
pub fn read_file(path: &Path) -> std::io::Result<Option<Contents>> {
    let file = std::fs::File::open(path)?;
    let look = || Ok::<_, std::io::Error>(Item::new(&file.metadata()?)?.stamp());
    let before = look()?;
    let hash = hash_open(&file, path)?;
    Ok((look()? == before).then_some((before.0, before.1, hash)))
}

pub fn hex(h: &Hash) -> String {
    blake3::Hash::from(*h).to_hex().to_string()
}

/// Hash, Git ID, and whether the file was read just now.
type Content = (Hash, Option<[u8; 20]>, bool);

enum Found {
    /// The flag says that the file was read just now.
    File(FileEntry, Option<[u8; 20]>, bool),
    Secret(String),
    Skipped(String, String),
    Failed(String),
    Nothing,
}

/// `sending` leaves out conflict copies, which belong to this PC only.
pub fn scan(folder: &Folder, now: &mut Now, state: &State, sending: bool, save: bool) -> Result<Scan> {
    let mut scan = Scan::default();
    let Now { look, listing, memory, changed, start, .. } = now;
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
    let links: HashSet<&str> = listing.iter().filter(|(_, i)| i.kind == quick::Kind::Link).map(|(k, _)| k.as_str()).collect();
    let in_repo = folder.repo;
    let hashes = &memory.hashes;
    let found: Vec<Found> = candidates
        .into_par_iter()
        .map(|(path, nested, tracked)| {
            let skip = |why: &str| Found::Skipped(path.into(), why.into());
            if nested {
                return skip("nested Git repo");
            }
            let key = paths::key(path);
            if !links.is_empty() && key.match_indices('/').any(|(i, _)| links.contains(&key[..i])) {
                return skip("link");
            }
            // A tracked file can be a folder now. What is inside is listed separately.
            let Some(item) = listing.get(&key).filter(|i| i.kind != quick::Kind::Folder) else { return Found::Nothing };
            if item.kind == quick::Kind::Link {
                return skip("link");
            }
            if let Err(e) = paths::check(path) {
                return skip(&e.message);
            }
            if paths::is_secret(path) && !tracked {
                return Found::Secret(path.into());
            }
            if sending && !tracked && state.conflicts.contains_key(path) {
                return skip("your copy from a conflict. It stays on this PC until you merge and delete it");
            }
            let before = item.stamp();
            let read = || -> std::io::Result<Option<Content>> {
                if let Some(k) = hashes.get(path).filter(|k| k.stamp == before) {
                    return Ok(Some((k.hash, k.blob, false)));
                }
                let full = folder.path.join(path);
                let result = if before.0 <= SMALL {
                    let data = match std::fs::read(&full) {
                        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
                        d => d?,
                    };
                    (*blake3::hash(&data).as_bytes(), in_repo.then(|| crate::gitfiles::blob_id(&data)), true)
                } else {
                    (hash_file(&full)?, None, true)
                };
                if stamp(&full)? != before {
                    return Err(std::io::Error::other("changing while being read"));
                }
                Ok(Some(result))
            };
            match read() {
                Ok(Some((hash, blob, read))) => {
                    let f = FileEntry {
                        path: path.into(),
                        size: before.0,
                        mtime: before.1,
                        hash,
                        tracked,
                        clean: tracked && !dirty.contains(path),
                        unresolved: unresolved.contains(path),
                    };
                    Found::File(f, blob, read)
                }
                Ok(None) => Found::Nothing,
                Err(e) => Found::Failed(format!("{path} ({e})")),
            }
        })
        .collect();
    let (mut failed, mut any_read) = (vec![], false);
    for f in found {
        match f {
            Found::File(f, blob, read) => {
                any_read |= read;
                if let Some(b) = blob {
                    scan.blobs.insert(f.hash, b);
                }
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
    if save && (*changed || any_read) {
        let entries = scan.files.values().filter(|f| settled(f.mtime, *start));
        let new: HashMap<String, Known> = entries
            .map(|f| (f.path.clone(), Known { stamp: (f.size, f.mtime), hash: f.hash, blob: scan.blobs.get(&f.hash).copied() }))
            .collect();
        *changed |= new != memory.hashes;
        memory.hashes = new;
        if *changed {
            memory.save(folder);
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
