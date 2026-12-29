//! Sends files and folders to another PC's inbox.
//!
//! Nothing in the inbox is ever replaced: a name that is taken gets a number.

use crate::config::{Config, Peer};
use crate::delta::{self, Sketch};
use crate::error::{Context, Error, Kind, Result, err};
use crate::files::{self, FileEntry, Hash, SMALL, hash_file};
use crate::net::{self, Conn, Frame};
use crate::paths;
use crate::proto::{Reply, Request, Transfer, VERSION};
use crate::staging::{self, Staging, clear_readonly, move_new, placed_by_move};
use crate::transfer::{self, Receiver, free_space};
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, mpsc};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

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

/// What is about to be sent. Files are listed later, once they were read.
#[derive(Debug, Serialize, Deserialize)]
pub struct Offer {
    pub version: u32,
    /// Name of each item, and whether it is a folder.
    pub items: Vec<(String, bool)>,
    pub bytes: u64,
}

/// Reading many small files is slow, so if all of it is new to the other PC,
/// they are sent while the rest is still being read.
#[derive(Debug, Serialize, Deserialize)]
enum Ahead {
    /// Followed by one data frame with the contents joined.
    Files(Vec<AheadFile>, bool),
    /// Everything there is, including what came before.
    List(Vec<Item>),
}

#[derive(Debug, Serialize, Deserialize)]
struct AheadFile {
    item: u32,
    path: String,
    size: u32,
    mtime: (i64, u32),
    hash: Hash,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct SendPlan {
    pub need: Vec<Hash>,
    /// Large files that arrived in part, and how many bytes they have.
    pub partial: Vec<(Hash, u64)>,
    /// Older versions of large files, so only changed pieces have to be sent.
    pub sketches: Vec<(Hash, Sketch)>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Saved {
    pub name: String,
    /// Full path on the other PC.
    pub path: String,
    /// The same content was there already.
    pub already: bool,
}

#[derive(Serialize, Deserialize)]
pub struct Outcome {
    pub saved: Vec<Saved>,
    pub device: String,
    pub via: String,
    pub files: usize,
    pub bytes: u64,
    pub bytes_sent: u64,
    pub skipped: Vec<(String, String)>,
}

// ---- sending ----

struct Listed {
    name: String,
    folder: bool,
    files: Vec<Source>,
    empty: Vec<String>,
}

struct Source {
    rel: String,
    path: PathBuf,
    size: u64,
}

fn list(path: &Path, secrets: bool, skipped: &mut Vec<(String, String)>) -> Result<Listed> {
    let full = std::path::absolute(path).context(format!("cannot find {}", path.display()))?;
    let meta = std::fs::metadata(&full).map_err(|e| Error::new(Kind::Source, format!("cannot read {}: {e}", path.display())))?;
    let name = full.file_name().and_then(|n| n.to_str()).unwrap_or("").to_string();
    paths::check_name(&name).map_err(|_| Error::new(Kind::Usage, format!("cannot send {}", path.display())))?;
    let mut files = vec![];
    let mut empty = vec![];
    if meta.is_dir() {
        inside(&full, "", secrets, &mut files, &mut empty, skipped)?;
    } else {
        files.push(Source { rel: name.clone(), path: full, size: meta.len() });
    }
    Ok(Listed { name, folder: meta.is_dir(), files, empty })
}

fn unreadable(source: &Source, e: std::io::Error) -> Error {
    Error::new(Kind::Source, format!("cannot read {}: {e}", source.path.display()))
}

fn entry(source: &Source, read: Option<(u64, (i64, u32), Hash)>) -> Result<FileEntry> {
    let Some((size, mtime, hash)) = read else {
        return err(Kind::Interrupted, format!("{} is still being written", source.path.display()));
    };
    Ok(FileEntry { path: source.rel.clone(), size, mtime, hash })
}

fn read_all(sources: &[&Source]) -> Result<Vec<FileEntry>> {
    sources.par_iter().map(|s| entry(s, files::read_file(&s.path).map_err(|e| unreadable(s, e))?)).collect()
}

/// Reads and sends small files at the same time. Returns every file, in order.
fn read_ahead(conn: &mut Conn, items: &[Listed], progress: &mut dyn FnMut(u64) -> Result<()>) -> Result<Vec<Vec<FileEntry>>> {
    let everything = items.iter().enumerate().flat_map(|(i, item)| item.files.iter().map(move |f| (i, f)));
    let (small, large): (Vec<_>, Vec<_>) = everything.partition(|(_, f)| f.size <= SMALL);
    let mut groups: Vec<&[(usize, &Source)]> = vec![];
    let mut rest = &small[..];
    while !rest.is_empty() {
        let mut size = 0;
        let fits = |(_, f): &&(usize, &Source)| {
            size += f.size;
            size <= SMALL
        };
        let count = rest.iter().take(32).take_while(fits).count().max(1);
        let (group, after) = rest.split_at(count);
        groups.push(group);
        rest = after;
    }
    let mut read: Vec<HashMap<String, FileEntry>> = items.iter().map(|_| HashMap::new()).collect();
    std::thread::scope(|s| {
        let hashing = s.spawn(|| read_all(&large.iter().map(|(_, f)| *f).collect::<Vec<_>>()));
        transfer::ahead(
            |out| {
                for some in groups.chunks(8) {
                    let ready: Vec<Result<_>> = some.par_iter().map(|g| load(g)).collect();
                    if !ready.into_iter().all(|r| out.send(r).is_ok()) {
                        return;
                    }
                }
            },
            |(list, entries, packed, data, size)| {
                conn.send(&Ahead::Files(list, packed))?;
                conn.data(&data)?;
                conn.flush()?;
                for (item, f) in entries {
                    read[item].insert(f.path.clone(), f);
                }
                progress(size)?;
                transfer::stopped(conn)
            },
        )?;
        for ((item, _), f) in large.iter().zip(hashing.join().expect("no panic")?) {
            read[*item].insert(f.path.clone(), f);
        }
        Ok::<_, Error>(())
    })?;
    let missing = || Error::new(Kind::Internal, "a file was not read");
    items.iter().zip(&mut read).map(|(i, r)| i.files.iter().map(|f| r.remove(&f.rel).ok_or_else(missing)).collect()).collect()
}

type Loaded = (Vec<AheadFile>, Vec<(usize, FileEntry)>, bool, Vec<u8>, u64);

fn load(group: &[(usize, &Source)]) -> Result<Loaded> {
    let (mut list, mut entries, mut all) = (vec![], vec![], vec![]);
    // Virus scanners check several files at once, but each one takes long.
    let read: Vec<_> = group.par_iter().map(|(_, f)| files::read_small(&f.path).map_err(|e| unreadable(f, e))).collect::<Result<_>>()?;
    for ((item, source), read) in group.iter().zip(read) {
        let (meta, data) = read.unzip();
        let f = entry(source, meta)?;
        all.extend(data.unwrap_or_default());
        list.push(AheadFile { item: *item as u32, path: f.path.clone(), size: f.size as u32, mtime: f.mtime, hash: f.hash });
        entries.push((*item, f));
    }
    let size = all.len() as u64;
    let packed = net::pack(&all);
    Ok((list, entries, packed.is_some(), packed.unwrap_or(all), size))
}

fn inside(
    dir: &Path,
    rel: &str,
    secrets: bool,
    found: &mut Vec<Source>,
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
            Some("Git history is not sent, because it can hold commands. Push it to GitHub, or zip the folder".into())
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
            None => found.push(Source { rel: path, path: e.path(), size: e.metadata().map_err(failed)?.len() }),
        }
    }
    if !any && !rel.is_empty() {
        empty.push(rel.into());
    }
    Ok(())
}

/// `progress` gets the bytes done and in total. An error from it stops the transfer.
pub fn send(
    config: &Config,
    what: &[PathBuf],
    device: &str,
    address: Option<&str>,
    secrets: bool,
    progress: &mut dyn FnMut(u64, u64) -> Result<()>,
) -> Result<Outcome> {
    let peer = config.find_peer(device)?;
    let id = config.identity()?;
    let mut skipped = vec![];
    let (dialed, listed) = std::thread::scope(|s| {
        let dial = s.spawn(|| {
            let (mut conn, via) = net::dial(config, &id, &peer, address)?;
            conn.send(&Request::Hello)?;
            match conn.recv()? {
                Reply::Welcome => Ok((conn, via)),
                _ => err(Kind::Rejected, "unexpected answer"),
            }
        });
        let listed: Result<Vec<Listed>> = what.iter().map(|p| list(p, secrets, &mut skipped)).collect();
        (dial.join().expect("no panic"), listed)
    });
    let listed = listed?;
    let (mut conn, via) = dialed?;
    let there = |e: Error| match e.kind {
        Kind::Interrupted | Kind::NotPaired => e,
        _ => Error::new(e.kind, format!("{}: {}", peer.name, e.message)),
    };
    let total = listed.iter().flat_map(|i| &i.files).map(|f| f.size).sum();
    let offer = Offer { version: VERSION, items: listed.iter().map(|i| (i.name.clone(), i.folder)).collect(), bytes: total };
    conn.send(&Request::Send(offer))?;
    let ahead = match conn.recv()? {
        Reply::Ready(ahead) => ahead,
        Reply::Failed(e) => return Err(there(e)),
        _ => return err(Kind::Rejected, "unexpected answer"),
    };
    let mut done = 0;
    let read: Result<Vec<Vec<FileEntry>>> = if ahead {
        read_ahead(&mut conn, &listed, &mut |size| {
            done += size;
            progress(done, total)
        })
    } else {
        listed.iter().map(|i| read_all(&i.files.iter().collect::<Vec<_>>())).collect()
    };
    let read = match read {
        Ok(r) => r,
        // If the other PC stopped first, its reason is the useful one.
        Err(e) if ahead && conn.has_incoming() => match conn.recv() {
            Ok(Reply::Failed(theirs)) => return Err(there(theirs)),
            _ => return Err(e),
        },
        Err(e) => return Err(e),
    };
    // The transfer finds files by their full path here.
    let mut sources: HashMap<Hash, FileEntry> = HashMap::new();
    let mut items = vec![];
    for (i, files) in listed.into_iter().zip(read) {
        for (f, source) in files.iter().zip(&i.files) {
            sources.insert(f.hash, FileEntry { path: source.path.to_string_lossy().into_owned(), ..f.clone() });
        }
        items.push(Item { name: i.name, folder: i.folder, files, empty: i.empty });
    }
    let files = items.iter().map(|i| i.files.len()).sum();
    let bytes = items.iter().flat_map(|i| &i.files).map(|f| f.size).sum();
    conn.send(&Ahead::List(items))?;
    let plan = match conn.recv()? {
        Reply::SendPlan(p) => p,
        Reply::Failed(e) => return Err(there(e)),
        _ => return err(Kind::Rejected, "unexpected answer"),
    };
    let by_hash = sources.iter().map(|(h, f)| (*h, f)).collect();
    let mut last = (done, total);
    let sent = transfer::send_files(&mut conn, &by_hash, &plan.need, &plan.partial, &plan.sketches, &mut |d, t| {
        last = (done + d, done + t);
        progress(last.0, last.1)
    })
    // The last chance to stop, even if nothing had to be sent.
    .and_then(|_| progress(last.0, last.1))
    .and_then(|_| conn.send(&Transfer::Commit));
    if let Err(e) = sent {
        return Err(transfer::their_reason(&mut conn, e, there));
    }
    match conn.recv()? {
        Reply::Saved(saved) => Ok(Outcome { saved, device: peer.name, via: via.into(), files, bytes, bytes_sent: conn.sent, skipped }),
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
    if n < 2 {
        return name.into();
    }
    let (stem, end) = match name.rfind('.').filter(|&i| !folder && i > 0) {
        Some(i) => (&name[..i], format!(" ({n}){}", &name[i..])),
        None => (name, format!(" ({n})")),
    };
    // Windows allows 255 characters.
    let mut room = 255usize.saturating_sub(end.encode_utf16().count());
    let fits = |c: &char| {
        let ok = c.len_utf16() <= room;
        room = if ok { room - c.len_utf16() } else { 0 };
        ok
    };
    stem.chars().take_while(fits).collect::<String>() + &end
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
    Parts(Parts),
}

#[derive(Default)]
struct Parts {
    /// Files with the right content, which do not have to be sent again.
    same: HashMap<Hash, PathBuf>,
    /// The latest version there of each large file that changed, and its size.
    older: HashMap<Hash, (PathBuf, u64)>,
}

fn look_for(inbox: &Path, item: &Item) -> Found {
    let mut parts = Parts::default();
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
        for f in item.files.iter().filter(|f| f.size > SMALL && !same.contains_key(&f.hash)) {
            if let Some(size) = there.get(&f.path).filter(|s| **s > SMALL) {
                parts.older.insert(f.hash, (place(f), *size));
            }
        }
        parts.same.extend(same);
    }
    Found::Parts(parts)
}

fn same(a: &Item, b: &Item) -> bool {
    let files = |i: &Item| -> BTreeMap<String, Hash> { i.files.iter().map(|f| (f.path.clone(), f.hash)).collect() };
    let empty = |i: &Item| -> HashSet<String> { i.empty.iter().cloned().collect() };
    paths::key(&a.name) == paths::key(&b.name)
        && a.folder == b.folder
        && a.files.len() == b.files.len()
        && files(a) == files(b)
        && empty(a) == empty(b)
}

/// Disk space for new files. What already arrived does not need space again.
fn space_needed<'a>(files: impl Iterator<Item = &'a FileEntry>, has: impl Fn(&Hash) -> bool, partial: &HashMap<Hash, u64>) -> u64 {
    let mut seen = HashSet::new();
    let need = |f: &FileEntry| match seen.insert(f.hash) {
        true if has(&f.hash) => 0,
        true => f.size.saturating_sub(partial.get(&f.hash).copied().unwrap_or(0)),
        false => f.size,
    };
    files.map(need).fold(0, u64::saturating_add)
}

/// Where a file that comes before the list belongs in the staging folder.
fn ahead_place(items: &[(String, bool)], places: &[String], f: &AheadFile) -> Result<String> {
    paths::check(&f.path)?;
    match items.get(f.item as usize).zip(places.get(f.item as usize)) {
        Some(((_, true), place)) => Ok(format!("{place}/{}", f.path)),
        Some(((name, false), place)) if *name == f.path => Ok(place.clone()),
        _ => err(Kind::Rejected, "unexpected message"),
    }
}

/// Files that are in their place already, with their hash and size.
type Placed = HashMap<String, (Hash, u64)>;

/// Stores small files as they come, then returns the list and what is in place.
fn receive_ahead(conn: &mut Conn, offer: &Offer, ahead: bool, tree: &Path, places: &[String]) -> Result<(Vec<Item>, Placed)> {
    type Group = (Vec<AheadFile>, bool, Vec<u8>);
    let placed: Mutex<Placed> = Mutex::default();
    let failure: Mutex<Option<Error>> = Mutex::default();
    let folders: Mutex<HashSet<PathBuf>> = Mutex::default();
    let store = |(list, packed, data): Group| -> Result<()> {
        let data = if packed { net::unpack(&data)? } else { data };
        let mut rest = &data[..];
        for f in list {
            let rel = ahead_place(&offer.items, places, &f)?;
            let Some((data, after)) = rest.split_at_checked(f.size as usize) else { return err(Kind::Rejected, "unexpected data") };
            rest = after;
            if blake3::hash(data).as_bytes() != &f.hash {
                return err(Kind::Checksum, "a file arrived damaged");
            }
            let to = tree.join(&rel);
            let parent = to.parent().expect("inside the staging folder").to_path_buf();
            if !folders.lock().unwrap().contains(&parent) {
                std::fs::create_dir_all(&parent).context(FAILED)?;
                folders.lock().unwrap().insert(parent);
            }
            let mut file = std::fs::File::create_new(&to).context(FAILED)?;
            std::io::Write::write_all(&mut file, data).context(FAILED)?;
            files::set_file_time(&file, f.mtime);
            placed.lock().unwrap().insert(rel, (f.hash, f.size.into()));
        }
        Ok(())
    };
    let (tx, rx) = mpsc::sync_channel::<Group>(16);
    let rx = Mutex::new(rx);
    let workers = std::thread::available_parallelism().map_or(8, |n| n.get() * 2).min(16);
    let items = std::thread::scope(|s| {
        for _ in 0..if ahead { workers } else { 0 } {
            s.spawn(|| {
                loop {
                    let Ok(group) = ({ rx.lock().unwrap().recv() }) else { break };
                    if failure.lock().unwrap().is_none()
                        && let Err(e) = store(group)
                    {
                        failure.lock().unwrap().get_or_insert(e);
                    }
                }
            });
        }
        // Owned here, so the workers end when this does.
        let tx = tx;
        loop {
            if let Some(e) = failure.lock().unwrap().take() {
                return Err(e);
            }
            match conn.recv()? {
                Ahead::List(items) => return Ok(items),
                Ahead::Files(list, packed) if ahead => match conn.frame_in()? {
                    Frame::Data(d) => drop(tx.send((list, packed, d))),
                    Frame::Message(_) => return err(Kind::Rejected, "unexpected message"),
                },
                Ahead::Files(..) => return err(Kind::Rejected, "unexpected message"),
            }
        }
    })?;
    if let Some(e) = failure.into_inner().unwrap() {
        return Err(e);
    }
    Ok((items, placed.into_inner().unwrap()))
}

/// Answers one connection from a paired PC. False if it only checked that this PC is online.
pub fn handle(conn: &mut Conn, config: &Config, peer: &Peer) -> Result<bool> {
    conn.set_timeout(Some(Duration::from_secs(120)))?;
    let mut request = match conn.recv() {
        Err(e) if e.kind == Kind::Interrupted => return Ok(false),
        r => r?,
    };
    // The other PC greets first and sends its offer once it has listed its files.
    if let Request::Hello = request {
        conn.send(&Reply::Welcome)?;
        // Listing a large folder can take long.
        conn.set_timeout(None)?;
        request = match conn.recv() {
            Ok(r) => r,
            Err(_) => return Ok(false),
        };
    }
    conn.set_timeout(None)?;
    if let Request::Bye = request {
        config.remove_peer(&peer.id);
        return Ok(false);
    }
    if let Request::Text(text) = request {
        let result = crate::text::receive(conn, config, peer, text);
        if let Err(e) = &result {
            let _ = conn.send(&Reply::Failed(e.clone()));
        }
        conn.linger();
        return result.map(|_| true);
    }
    let Request::Send(offer) = request else { return err(Kind::Rejected, "unexpected message") };
    let result = receive(conn, config, peer, offer);
    if let Err(e) = &result {
        let _ = conn.send(&Reply::Failed(e.clone()));
        conn.linger();
    }
    result.map(|_| true)
}

fn receive(conn: &mut Conn, config: &Config, peer: &Peer, req: Offer) -> Result<()> {
    if req.version != VERSION {
        return err(Kind::Rejected, "the PCs have different pcsend versions. Update both");
    }
    req.items.iter().try_for_each(|(name, _)| paths::check_name(name))?;
    let inbox = config.inbox()?;
    std::fs::create_dir_all(&inbox).context(format!("cannot create {}", inbox.display()))?;
    // Transfers take turns.
    let start = Instant::now();
    let _lock = loop {
        match staging::lock(&config.home) {
            Err(e) if e.kind == Kind::Busy && start.elapsed() < Duration::from_secs(20) => std::thread::sleep(Duration::from_millis(100)),
            other => break other?,
        }
    };
    let tidy = staging::Tidy(&inbox);
    let mut staging = Staging::open(&inbox)?;
    // Each item is put together in its own place, and most files go straight there.
    let places: Vec<String> = req.items.iter().map(|_| format!("item-{}", crate::config::random_hex(8))).collect();
    let names: HashSet<String> = req.items.iter().map(|(n, _)| paths::key(n)).collect();
    let is_new = names.len() == req.items.len() && req.items.iter().all(|(n, _)| std::fs::symlink_metadata(inbox.join(n)).is_err());
    let unused = std::fs::read_dir(&staging.dir).is_ok_and(|mut d| d.next().is_none());
    let room = free_space(&inbox).is_none_or(|free| free >= req.bytes.saturating_add(64 << 20));
    let ahead = is_new && unused && room;
    conn.send(&Reply::Ready(ahead))?;
    let (items, placed) = receive_ahead(conn, &req, ahead, &staging.tree(), &places)?;
    check(&items)?;
    if items.len() != req.items.len() || items.iter().zip(&req.items).any(|(i, (name, folder))| i.name != *name || i.folder != *folder) {
        return err(Kind::Rejected, "unexpected message");
    }

    let found: Vec<Found> = items.iter().map(|i| look_for(&inbox, i)).collect();
    // The same thing can be named twice in one command.
    let first: Vec<usize> = (0..items.len()).map(|i| (0..i).find(|&j| same(&items[j], &items[i])).unwrap_or(i)).collect();
    let mut new: Vec<&Parts> = vec![];
    let (mut all, mut in_place) = (vec![], 0);
    let mut here: HashMap<Hash, PathBuf> = HashMap::new();
    for i in (0..items.len()).filter(|&i| first[i] == i) {
        let Found::Parts(parts) = &found[i] else { continue };
        new.push(parts);
        here.extend(parts.same.clone());
        for f in &items[i].files {
            let at = if items[i].folder { format!("{}/{}", places[i], f.path) } else { places[i].clone() };
            match placed.get(&at) {
                Some(p) if *p == (f.hash, f.size) => {
                    here.insert(f.hash, staging.tree().join(&at));
                    in_place += 1;
                }
                Some(_) => return err(Kind::Rejected, "unexpected message"),
                None => all.push(FileEntry { path: at, ..f.clone() }),
            }
        }
    }
    if in_place != placed.len() {
        return err(Kind::Rejected, "a file was sent that is not in the list");
    }
    let wanted = placed_by_move(&all);
    let space = space_needed(all.iter(), |h| staging.has(h), &staging.partials(wanted.values().copied()));
    if free_space(&inbox).is_some_and(|free| free < space.saturating_add(64 << 20)) {
        return err(Kind::DiskFull, format!("not enough disk space there: {} MB needed", (space >> 20) + 64));
    }
    staging.lay_out(&all)?;
    let missing = || wanted.iter().filter(|(h, _)| !staging.has(h));
    let need: HashMap<Hash, &FileEntry> = missing().filter(|(h, _)| !here.contains_key(*h)).map(|(h, f)| (*h, *f)).collect();
    let copies: Vec<(&PathBuf, &FileEntry)> = missing().filter_map(|(h, f)| Some((here.get(h)?, *f))).collect();

    let partial = staging.partials(need.values().copied());
    // Small ones first, as the sender does, so progress is steady.
    let mut order: Vec<Hash> = need.keys().copied().collect();
    order.sort_by_key(|h| (need[h].size > SMALL, need[h].size, *h));
    let mut older: HashMap<Hash, (PathBuf, u64)> = new.iter().flat_map(|p| p.older.clone()).collect();
    older.retain(|h, _| need.contains_key(h));
    let mut sketches = vec![];
    let mut old = HashMap::new();
    for (hash, (path, size)) in older {
        // Without a sketch the whole file is sent.
        if let Ok((sketch, cuts)) = delta::sketch(&path, size) {
            sketches.push((hash, sketch));
            old.insert(hash, (path, cuts));
        }
    }
    let have = partial.iter().map(|(h, n)| (*h, *n)).collect();
    conn.send(&Reply::SendPlan(SendPlan { need: order, partial: have, sketches }))?;
    let receiver = Receiver { staging: &staging, need: &need, partial: &partial, old: &old };
    let copy = || copies.par_iter().try_for_each(|(from, f)| copy_checked(from, &staging.path(&f.hash), f));
    let (received, copied) = std::thread::scope(|s| {
        let copying = s.spawn(copy);
        (receiver.run(conn), copying.join().expect("no panic"))
    });
    received.and(copied)?;
    // Files with the same content as another one.
    all.par_iter().try_for_each(|f| {
        let (from, to) = (staging.path(&f.hash), staging.tree().join(&f.path));
        if from == to {
            return Ok(());
        }
        std::fs::create_dir_all(to.parent().expect("inside the staging folder")).context(FAILED)?;
        copy_checked(&from, &to, f)
    })?;

    let mut saved: Vec<Saved> = vec![];
    for (i, item) in items.iter().enumerate() {
        let (path, already) = match &found[i] {
            _ if first[i] != i => (saved[first[i]].path.clone(), true),
            Found::Same(at) => (at.display().to_string(), true),
            Found::Parts(_) => {
                let from = staging.tree().join(&places[i]);
                (put(config, &inbox, &from, item)?.display().to_string(), false)
            }
        };
        saved.push(Saved { name: item.name.clone(), path, already });
    }
    staging.clear();
    drop(tidy);
    crate::service::log(config, &format!("{} sent {} item(s)", peer.name, saved.len()));
    conn.send(&Reply::Saved(saved))
}

const FAILED: &str = "cannot store a file there";

/// Copies a file that is on this PC already, and makes sure it is the right one.
fn copy_checked(from: &Path, to: &Path, f: &FileEntry) -> Result<()> {
    let hash = if f.size > SMALL {
        std::fs::copy(from, to).context(FAILED)?;
        clear_readonly(to);
        files::set_time(to, f.mtime);
        hash_file(to).context(FAILED)?
    } else {
        let data = std::fs::read(from).context("cannot read a file there")?;
        let mut file = std::fs::File::create(to).context(FAILED)?;
        std::io::Write::write_all(&mut file, &data).context(FAILED)?;
        files::set_file_time(&file, f.mtime);
        *blake3::hash(&data).as_bytes()
    };
    if hash != f.hash {
        return err(Kind::Interrupted, "a file in the inbox changed meanwhile");
    }
    Ok(())
}

/// Moves a finished item into the inbox at once, under the first free name.
fn put(config: &Config, inbox: &Path, ready: &Path, item: &Item) -> Result<PathBuf> {
    if item.folder {
        std::fs::create_dir_all(ready).context(FAILED)?;
        item.empty.iter().try_for_each(|d| std::fs::create_dir_all(ready.join(d))).context(FAILED)?;
    }
    place(config, inbox, ready, &item.name, item.folder)
}

/// Moves a file or folder into the inbox under the first free name.
pub fn place(config: &Config, inbox: &Path, ready: &Path, name: &str, folder: bool) -> Result<PathBuf> {
    for n in 1.. {
        let to = inbox.join(numbered(name, folder, n));
        if std::fs::symlink_metadata(&to).is_ok() {
            continue;
        }
        match move_new(ready, &to) {
            Ok(()) => {
                remember(config, &to);
                return Ok(to);
            }
            // Something took the name just now.
            Err(_) if std::fs::symlink_metadata(&to).is_ok() => continue,
            Err(e) => return Err(e).context(FAILED),
        }
    }
    unreachable!("every number is tried")
}

/// Notes what arrived, because the inbox can have other files too. Only the app's list uses it.
fn remember(config: &Config, item: &Path) {
    use std::io::Write;
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_millis();
    let Some(item) = item.to_str() else { return };
    let list = std::fs::File::options().create(true).append(true).open(config.home.join("arrived"));
    let _ = list.and_then(|mut f| f.write_all(format!("{now} {item}\n").as_bytes()));
}

/// The newest things that arrived in this inbox and are still there, with the time they did.
pub fn arrived(config: &Config, inbox: &Path) -> Vec<(String, SystemTime, std::fs::Metadata)> {
    let list = std::fs::read(config.home.join("arrived")).unwrap_or_default();
    let list = String::from_utf8_lossy(&list);
    let mut seen = HashSet::new();
    let one = |line: &str| {
        let (time, item) = line.split_once(' ')?;
        let item = Path::new(item);
        let name = item.file_name().filter(|_| item.parent() == Some(inbox))?.to_str()?;
        let when = UNIX_EPOCH + Duration::from_millis(time.parse().ok()?);
        let there = paths::check_name(name).is_ok() && seen.insert(name.to_string());
        Some((name.to_string(), when, there.then(|| std::fs::symlink_metadata(item).ok())??))
    };
    list.lines().rev().take(200).filter_map(one).collect()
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
        let long = numbered(&format!("{}.txt", "é".repeat(251)), false, 2);
        assert!(long.ends_with("é (2).txt") && long.chars().count() == 255);
    }

    #[test]
    fn space_that_is_already_used_is_not_needed_again() {
        let f = |n: u8, size| FileEntry { path: n.to_string(), size, mtime: (0, 0), hash: [n; 32] };
        let item = Item { name: "a".into(), folder: true, files: vec![f(1, 100), f(2, 50), f(2, 50), f(3, 1000)], empty: vec![] };
        let need = |has: u8, partial: &[(Hash, u64)]| space_needed(item.files.iter(), |h| h[0] == has, &partial.iter().copied().collect());
        assert_eq!(need(0, &[]), 1200);
        assert_eq!(need(0, &[([3; 32], 900)]), 300);
        assert_eq!(need(2, &[]), 1150);
    }

    #[test]
    fn files_before_the_list_stay_in_their_place() {
        let items = [("dir".to_string(), true), ("a.txt".to_string(), false)];
        let places = ["item-0".to_string(), "item-1".to_string()];
        let place = |item, path: &str| {
            let f = AheadFile { item, path: path.into(), size: 0, mtime: (0, 0), hash: [0; 32] };
            ahead_place(&items, &places, &f).ok()
        };
        assert_eq!(place(0, "b/c.txt").as_deref(), Some("item-0/b/c.txt"));
        assert_eq!(place(1, "a.txt").as_deref(), Some("item-1"));
        for (item, path) in [(0, "../x"), (0, "C:/x"), (0, "/x"), (0, "b/../../x"), (0, ".git/config"), (1, "b.txt"), (2, "x")] {
            assert_eq!(place(item, path), None, "{item} {path}");
        }
    }

    #[test]
    fn unsafe_items_are_refused() {
        let f = |path: &str| FileEntry { path: path.into(), size: 1, mtime: (0, 0), hash: [0; 32] };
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
