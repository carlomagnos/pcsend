//! Sends files and folders to another PC's inbox.
//!
//! Nothing in the inbox is ever replaced: a name that is taken gets a number.

use crate::apply::{Staging, move_new};
use crate::client;
use crate::config::{Config, Peer};
use crate::error::{Context, Error, Kind, Result, err};
use crate::folder::Folder;
use crate::net::{self, Conn};
use crate::paths;
use crate::proto::{Reply, Request, Transfer, VERSION};
use crate::scan::{self, FileEntry, Hash, SMALL, hash_file, stamp};
use crate::server::{Receiver, free_space};
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// One file or folder, as it was named on the command line.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Item {
    pub name: String,
    pub folder: bool,
    /// Paths are relative to the folder. A single file has its own name.
    pub files: Vec<FileEntry>,
    /// Folders inside that hold nothing.
    pub empty: Vec<String>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct SendRequest {
    pub version: u32,
    pub items: Vec<Item>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct SendPlan {
    pub need: Vec<Hash>,
    /// Large files that arrived in part, and how many bytes they have.
    pub partial: Vec<(Hash, u64)>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Saved {
    pub name: String,
    /// Full path on the other PC.
    pub path: String,
    /// The same content was there already.
    pub already: bool,
}

pub struct Outcome {
    pub saved: Vec<Saved>,
    pub device: String,
    pub via: &'static str,
    pub files: usize,
    pub bytes: u64,
    pub bytes_sent: u64,
    pub skipped: Vec<(String, String)>,
}

// ---- sending ----

struct Collected {
    item: Item,
    /// Where each file is on this PC, in the same order.
    sources: Vec<PathBuf>,
}

fn collect(path: &Path, secrets: bool, skipped: &mut Vec<(String, String)>) -> Result<Collected> {
    let full = std::path::absolute(path).context(format!("cannot find {}", path.display()))?;
    let meta = std::fs::metadata(&full).map_err(|e| Error::new(Kind::Source, format!("cannot read {}: {e}", path.display())))?;
    let name = full.file_name().and_then(|n| n.to_str()).unwrap_or("").to_string();
    paths::check_name(&name).map_err(|_| Error::new(Kind::Usage, format!("cannot send {}", path.display())))?;
    let mut found = vec![];
    let mut empty = vec![];
    if meta.is_dir() {
        inside(&full, "", secrets, &mut found, &mut empty, skipped)?;
    } else {
        found.push((name.clone(), full));
    }
    let read = |(rel, source): &(String, PathBuf)| -> Result<FileEntry> {
        let failed = |e: std::io::Error| Error::new(Kind::Source, format!("cannot read {}: {e}", source.display()));
        // Follows a link that was named directly, such as a shortcut to a drive.
        let real = std::fs::canonicalize(source).map_err(failed)?;
        let (size, mtime) = stamp(&real).map_err(failed)?;
        let hash = hash_file(&real).map_err(failed)?;
        if stamp(&real).map_err(failed)? != (size, mtime) {
            return err(Kind::Interrupted, format!("{} is still being written", source.display()));
        }
        Ok(FileEntry { path: rel.clone(), size, mtime, hash, tracked: false, clean: false, unresolved: false })
    };
    let files: Vec<FileEntry> = found.par_iter().map(read).collect::<Result<_>>()?;
    let sources = found.into_iter().map(|(_, s)| s).collect();
    Ok(Collected { item: Item { name, folder: meta.is_dir(), files, empty }, sources })
}

fn inside(
    dir: &Path,
    rel: &str,
    secrets: bool,
    found: &mut Vec<(String, PathBuf)>,
    empty: &mut Vec<String>,
    skipped: &mut Vec<(String, String)>,
) -> Result<()> {
    let failed = |e: std::io::Error| Error::new(Kind::Source, format!("cannot read {}: {e}", dir.display()));
    let mut any = false;
    for e in std::fs::read_dir(dir).map_err(failed)? {
        let e = e.map_err(failed)?;
        any = true;
        let name = e.file_name().to_string_lossy().into_owned();
        let path = if rel.is_empty() { name.clone() } else { format!("{rel}/{name}") };
        let kind = e.file_type().map_err(failed)?;
        let why = if kind.is_symlink() {
            Some("link".to_string())
        } else if name.eq_ignore_ascii_case(".git") {
            Some("Git history can hold commands. Use `agentsend sync` to send a repo with its history".into())
        } else if let Err(e) = paths::check_name(&name) {
            Some(e.message)
        } else if !secrets && kind.is_file() && paths::is_secret(&name) {
            Some("looks like a secret. Add --include-secrets to send it".into())
        } else {
            None
        };
        match why {
            Some(why) => skipped.push((e.path().display().to_string(), why)),
            None if kind.is_dir() => inside(&e.path(), &path, secrets, found, empty, skipped)?,
            None => found.push((path, e.path())),
        }
    }
    if !any && !rel.is_empty() {
        empty.push(rel.into());
    }
    Ok(())
}

pub fn send(
    config: &Config,
    what: &[PathBuf],
    device: &str,
    address: Option<&str>,
    secrets: bool,
    progress: &mut dyn FnMut(u64, u64),
) -> Result<Outcome> {
    let peer = config.find_peer(device)?;
    let id = config.identity()?;
    let mut skipped = vec![];
    // Reading large files can take a while, so connecting happens meanwhile.
    let (dialed, collected) = std::thread::scope(|s| {
        let dial = s.spawn(|| {
            let (mut conn, via) = net::dial(config, &id, &peer, address)?;
            conn.send(&Request::Hello(String::new()))?;
            match conn.recv()? {
                Reply::Welcome => Ok((conn, via)),
                _ => err(Kind::Rejected, "unexpected answer"),
            }
        });
        let collected: Result<Vec<Collected>> = what.iter().map(|p| collect(p, secrets, &mut skipped)).collect();
        (dial.join().expect("no panic"), collected)
    });
    let collected = collected?;
    let (mut conn, via) = dialed?;
    // The transfer finds files by their full path here.
    let mut sources: HashMap<Hash, FileEntry> = HashMap::new();
    for c in &collected {
        for (f, source) in c.item.files.iter().zip(&c.sources) {
            sources.insert(f.hash, FileEntry { path: source.to_string_lossy().into_owned(), ..f.clone() });
        }
    }
    let items: Vec<Item> = collected.into_iter().map(|c| c.item).collect();
    let files = items.iter().map(|i| i.files.len()).sum();
    let bytes = items.iter().flat_map(|i| &i.files).map(|f| f.size).sum();
    let there = |e: Error| match e.kind {
        Kind::Interrupted | Kind::NotPaired => e,
        _ => Error::new(e.kind, format!("{}: {}", peer.name, e.message)),
    };
    conn.send(&Request::Send(SendRequest { version: VERSION, items }))?;
    let plan = match conn.recv()? {
        Reply::SendPlan(p) => p,
        Reply::Failed(e) => return Err(there(e)),
        _ => return err(Kind::Rejected, "unexpected answer"),
    };
    let by_hash = sources.iter().map(|(h, f)| (*h, f)).collect();
    let sent = client::send_files(&mut conn, Path::new(""), &by_hash, &plan.need, &plan.partial, &[], progress)
        .and_then(|_| conn.send(&Transfer::Commit));
    if let Err(e) = sent {
        return Err(client::their_reason(&mut conn, e, there));
    }
    match conn.recv()? {
        Reply::Saved(saved) => Ok(Outcome { saved, device: peer.name, via, files, bytes, bytes_sent: conn.sent, skipped }),
        Reply::Failed(e) => Err(there(e)),
        _ => err(Kind::Rejected, "unexpected answer"),
    }
}

// ---- receiving ----

fn check(items: &[Item]) -> Result<()> {
    for item in items {
        paths::check_name(&item.name)?;
        let mut seen = HashSet::new();
        for f in &item.files {
            paths::check(&f.path)?;
            if !seen.insert(paths::key(&f.path)) {
                return err(Kind::Rejected, format!("two files are named {} except for upper and lower case", f.path));
            }
        }
        item.empty.iter().try_for_each(|p| paths::check(p))?;
        if !item.folder && (item.files.len() != 1 || item.files[0].path != item.name) {
            return err(Kind::Rejected, "unexpected message");
        }
    }
    Ok(())
}

/// `photo.jpg` becomes `photo (2).jpg`.
fn numbered(name: &str, folder: bool, n: usize) -> String {
    match name.rsplit_once('.').filter(|(stem, _)| !folder && !stem.is_empty()) {
        _ if n < 2 => name.into(),
        Some((stem, ext)) => format!("{stem} ({n}).{ext}"),
        None => format!("{name} ({n})"),
    }
}

/// Sizes of every file in a folder. `None` if it holds links or cannot be read.
fn sizes(dir: &Path) -> Option<BTreeMap<String, u64>> {
    fn add(dir: &Path, rel: &str, out: &mut BTreeMap<String, u64>) -> Option<()> {
        for e in std::fs::read_dir(dir).ok()? {
            let e = e.ok()?;
            let name = e.file_name().into_string().ok()?;
            let path = if rel.is_empty() { name } else { format!("{rel}/{name}") };
            let kind = e.file_type().ok()?;
            if kind.is_symlink() {
                return None;
            } else if kind.is_dir() {
                add(&e.path(), &path, out)?;
            } else {
                out.insert(path, e.metadata().ok()?.len());
            }
        }
        Some(())
    }
    let mut out = BTreeMap::new();
    add(dir, "", &mut out)?;
    Some(out)
}

/// What an earlier transfer already put in the inbox.
enum Found {
    Same(PathBuf),
    /// Files with the right content, which do not have to be sent again.
    Parts(HashMap<Hash, PathBuf>),
}

fn look_for(inbox: &Path, item: &Item) -> Found {
    let mut parts = HashMap::new();
    for n in 1.. {
        let at = inbox.join(numbered(&item.name, item.folder, n));
        let Ok(meta) = std::fs::symlink_metadata(&at) else { break };
        if meta.file_type().is_symlink() || meta.is_dir() != item.folder {
            continue;
        }
        let there = if item.folder {
            let Some(s) = sizes(&at) else { continue };
            s
        } else {
            BTreeMap::from([(item.name.clone(), meta.len())])
        };
        let place = |f: &FileEntry| if item.folder { at.join(&f.path) } else { at.clone() };
        let same: HashMap<Hash, PathBuf> = item
            .files
            .par_iter()
            .filter(|f| there.get(&f.path) == Some(&f.size))
            .filter(|f| hash_file(&place(f)).is_ok_and(|h| h == f.hash))
            .map(|f| (f.hash, place(f)))
            .collect();
        let all = there.len() == item.files.len()
            && item.files.iter().all(|f| there.get(&f.path) == Some(&f.size) && same.contains_key(&f.hash))
            && item.empty.iter().all(|p| at.join(p).is_dir());
        if all {
            return Found::Same(at);
        }
        parts.extend(same);
    }
    Found::Parts(parts)
}

pub fn receive(conn: &mut Conn, config: &Config, peer: &Peer, req: SendRequest) -> Result<()> {
    if req.version != VERSION {
        return err(Kind::Rejected, "the PCs have different agentsend versions. Update both");
    }
    check(&req.items)?;
    let inbox = config.inbox()?;
    std::fs::create_dir_all(&inbox).context(format!("cannot create {}", inbox.display()))?;
    let folder = Folder { path: inbox.clone(), repo: false };
    // Transfers to one inbox take turns.
    let start = Instant::now();
    let _lock = loop {
        match folder.lock() {
            Err(e) if e.kind == Kind::Busy && start.elapsed() < Duration::from_secs(20) => std::thread::sleep(Duration::from_millis(100)),
            other => {
                break other
                    .map_err(|e| if e.kind == Kind::Busy { Error::new(Kind::Busy, "it is still receiving something else") } else { e })?;
            }
        }
    };
    hide(&folder.data());

    let found: Vec<Found> = req.items.iter().map(|i| look_for(&inbox, i)).collect();
    let new: Vec<(&Item, &HashMap<Hash, PathBuf>)> =
        req.items.iter().zip(&found).filter_map(|(i, f)| if let Found::Parts(p) = f { Some((i, p)) } else { None }).collect();
    let staging = Staging::open(&folder)?;
    let mut wanted: HashMap<Hash, &FileEntry> = HashMap::new();
    for f in new.iter().flat_map(|(i, _)| &i.files) {
        wanted.insert(f.hash, f);
    }
    for (hash, from) in new.iter().flat_map(|(_, p)| p.iter()) {
        if !staging.has(hash) {
            staging.copy_from(from, hash)?;
        }
    }
    let need: HashMap<Hash, &FileEntry> = wanted.into_iter().filter(|(h, _)| !staging.has(h)).collect();
    let partial = staging.partials(need.values().copied());
    let space: u64 = new.iter().flat_map(|(i, _)| &i.files).map(|f| f.size).sum();
    if free_space(&inbox).is_some_and(|free| free < space + (64 << 20)) {
        return err(Kind::DiskFull, format!("not enough disk space there: {} MB needed", (space >> 20) + 64));
    }
    // Small ones first, as the sender does, so progress is steady.
    let mut order: Vec<Hash> = need.keys().copied().collect();
    order.sort_by_key(|h| (need[h].size > SMALL, need[h].size, *h));
    conn.send(&Reply::SendPlan(SendPlan { need: order, partial: partial.iter().map(|(h, n)| (*h, *n)).collect() }))?;
    Receiver::plain(&staging, &need, &partial, &HashMap::new()).run(conn)?;

    let mut uses: HashMap<Hash, usize> = HashMap::new();
    for f in new.iter().flat_map(|(i, _)| &i.files) {
        *uses.entry(f.hash).or_default() += 1;
    }
    let mut saved = vec![];
    for (item, found) in req.items.iter().zip(&found) {
        let (path, already) = match found {
            Found::Same(at) => (at.clone(), true),
            Found::Parts(_) => (place(&inbox, &staging, item, &mut uses)?, false),
        };
        saved.push(Saved { name: item.name.clone(), path: path.display().to_string(), already });
    }
    staging.clear();
    crate::service::log(config, &format!("{} sent {} item(s)", peer.name, saved.len()));
    conn.send(&Reply::Saved(saved))
}

/// Builds an item in the staging folder, then moves it into the inbox at once.
fn place(inbox: &Path, staging: &Staging, item: &Item, uses: &mut HashMap<Hash, usize>) -> Result<PathBuf> {
    const FAILED: &str = "cannot store a file there";
    let ready = staging.dir.join(format!("item-{}", crate::config::random_hex(8)));
    let at = |rel: &str| if item.folder { ready.join(rel) } else { ready.clone() };
    if item.folder {
        std::fs::create_dir_all(&ready).context(FAILED)?;
        let folders: HashSet<&str> = item
            .files
            .iter()
            .filter_map(|f| f.path.rsplit_once('/'))
            .map(|(d, _)| d)
            .chain(item.empty.iter().map(String::as_str))
            .collect();
        folders.into_iter().try_for_each(|d| std::fs::create_dir_all(ready.join(d))).context(FAILED)?;
    }
    let mut jobs = vec![];
    for f in &item.files {
        let left = uses.get_mut(&f.hash).ok_or_else(|| Error::new(Kind::Internal, "a file is missing"))?;
        *left -= 1;
        jobs.push((f, *left == 0));
    }
    // Copies come first, because moving takes the source away.
    for last in [false, true] {
        jobs.par_iter().filter(|(_, l)| *l == last).try_for_each(|(f, last)| -> Result<()> {
            let (from, to) = (staging.path(&f.hash), at(&f.path));
            if *last {
                move_new(&from, &to).context(FAILED)?;
            } else {
                std::fs::copy(&from, &to).context(FAILED)?;
            }
            scan::set_time(&to, f.mtime);
            Ok(())
        })?;
    }
    for n in 1.. {
        let to = inbox.join(numbered(&item.name, item.folder, n));
        if std::fs::symlink_metadata(&to).is_ok() {
            continue;
        }
        match move_new(&ready, &to) {
            Ok(()) => return Ok(to),
            // Something took the name just now.
            Err(_) if std::fs::symlink_metadata(&to).is_ok() => continue,
            Err(e) => return Err(e).context(FAILED),
        }
    }
    unreachable!("every number is tried")
}

fn hide(path: &Path) {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::{FILE_ATTRIBUTE_HIDDEN, SetFileAttributesW};
    let wide: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
    // SAFETY: the path is null-terminated and outlives the call.
    unsafe { SetFileAttributesW(wide.as_ptr(), FILE_ATTRIBUTE_HIDDEN) };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn taken_names_get_a_number() {
        assert_eq!(numbered("photo.jpg", false, 1), "photo.jpg");
        assert_eq!(numbered("photo.jpg", false, 2), "photo (2).jpg");
        assert_eq!(numbered("my.app", true, 3), "my.app (3)");
        assert_eq!(numbered(".gitignore", false, 2), ".gitignore (2)");
        assert_eq!(numbered("Makefile", false, 2), "Makefile (2)");
    }

    #[test]
    fn unsafe_items_are_refused() {
        let f = |path: &str| FileEntry {
            path: path.into(),
            size: 1,
            mtime: (0, 0),
            hash: [0; 32],
            tracked: false,
            clean: false,
            unresolved: false,
        };
        let item = |name: &str, folder, files: Vec<FileEntry>| [Item { name: name.into(), folder, files, empty: vec![] }];
        assert!(check(&item("a", true, vec![f("b/c")])).is_ok());
        for bad in [
            item("..", true, vec![]),
            item("a/b", true, vec![]),
            item(".git", true, vec![f("config")]),
            item("a", true, vec![f("../b")]),
            item("a", true, vec![f(".git/hooks/x")]),
            item("a", true, vec![f("B"), f("b")]),
            item("a", false, vec![f("other")]),
            item("a", false, vec![]),
        ] {
            assert!(check(&bad).is_err(), "{bad:?}");
        }
    }
}
