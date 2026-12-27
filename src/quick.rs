//! Notices what changed in a folder without starting Git or opening files.
//!
//! Listing a folder returns the size and time of everything in it at once,
//! about ten times faster than asking for each file. If the listing and Git's
//! own files are the same as last time, last time's answer from Git still holds.

use crate::error::Result;
use crate::folder::Folder;
use crate::git::{Git, Head, Look, NOT_SYNCED, RepoState, index_entries};
use crate::gitfiles::hex_id;
use crate::paths;
use crate::scan::Hash;
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

/// Seconds and nanoseconds since 1970.
pub type Time = (i64, u32);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Kind {
    File,
    Link,
    Folder,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Item {
    pub size: u64,
    pub mtime: Time,
    pub ctime: Time,
    pub kind: Kind,
    /// Made from the exact path, because the key has no upper case. Set in listings.
    spelling: u32,
}

fn spelling(path: &str) -> u32 {
    path.bytes().fold(0x811c_9dc5, |h, b| (h ^ u32::from(b)).wrapping_mul(0x0100_0193))
}

/// By `paths::key`, because Git and Windows can disagree on upper and lower case.
pub type Listing = HashMap<String, Item>;

fn time(t: std::io::Result<SystemTime>) -> std::io::Result<Time> {
    Ok(match t?.duration_since(UNIX_EPOCH) {
        Ok(d) => (d.as_secs() as i64, d.subsec_nanos()),
        // Before 1970: whole seconds are precise enough.
        Err(e) => (-(e.duration().as_secs() as i64) - 1, 0),
    })
}

impl Item {
    pub fn new(m: &std::fs::Metadata) -> std::io::Result<Item> {
        let kind = match m.file_type() {
            t if t.is_symlink() => Kind::Link,
            t if t.is_dir() => Kind::Folder,
            _ => Kind::File,
        };
        Ok(Item { size: m.len(), mtime: time(m.modified())?, ctime: time(m.created())?, kind, spelling: 0 })
    }

    pub fn of(path: &Path) -> std::io::Result<Item> {
        Item::new(&std::fs::symlink_metadata(path)?)
    }

    pub fn stamp(&self) -> (u64, Time) {
        (self.size, self.mtime)
    }
}

pub struct Walk {
    pub items: Listing,
    /// Latest change to any file or folder that was seen.
    newest: Time,
}

/// Lists files and links, without entering `skip`, links or Git's own folders.
/// Folders in `skip` end in `/`. Nested repos leave a mark, so adding or
/// removing one is noticed. Returns nothing if a name is not valid text.
pub fn walk(root: &Path, skip: &HashSet<String>) -> Option<Walk> {
    type Found = (Vec<(String, Item)>, Time);
    const MARK: Item = Item { size: 0, mtime: (0, 0), ctime: (0, 0), kind: Kind::Folder, spelling: 0 };
    fn folder(root: &Path, rel: &str, skip: &HashSet<String>) -> Option<Found> {
        let (mut found, mut folders, mut newest) = (vec![], vec![], (0, 0));
        for entry in std::fs::read_dir(root.join(rel)).ok()? {
            let entry = entry.ok()?;
            let name = entry.file_name().into_string().ok()?;
            if rel.is_empty() && (name.eq_ignore_ascii_case(".git") || name.eq_ignore_ascii_case(".agentsend")) {
                continue;
            }
            let path = if rel.is_empty() { name } else { format!("{rel}/{name}") };
            let key = paths::key(&path);
            if key.ends_with("/.git") {
                found.push((key, MARK));
                continue;
            }
            // Comes with the listing, so this does not touch the file.
            let item = Item { spelling: spelling(&path), ..Item::new(&entry.metadata().ok()?).ok()? };
            if item.kind == Kind::Folder {
                if skip.contains(&format!("{key}/")) {
                    if root.join(&path).join(".git").exists() {
                        found.push((format!("{key}/.git"), MARK));
                    }
                    continue;
                }
                folders.push(path);
            } else if skip.contains(&key) {
                continue;
            } else {
                found.push((key, item));
            }
            newest = newest.max(item.mtime).max(item.ctime);
        }
        let inner: Option<Vec<Found>> = folders.par_iter().map(|f| folder(root, f, skip)).collect();
        for (files, time) in inner? {
            found.extend(files);
            newest = newest.max(time);
        }
        Some((found, newest))
    }
    let (found, newest) = folder(root, "", skip)?;
    Some(Walk { items: found.into_iter().collect(), newest })
}

/// Sizes and times of the files that hold Git's branches, staged changes and settings.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitStamp {
    files: Vec<(PathBuf, Option<(u64, Time)>)>,
    settings: Vec<PathBuf>,
}

impl GitStamp {
    fn again(&self, git: &Git) -> GitStamp {
        GitStamp::read(&git.dir(), &self.settings)
    }

    fn settled(&self, start: Time) -> bool {
        self.files.iter().all(|(_, s)| s.is_none_or(|s| settled(s.1, start)))
    }

    /// True if these files are the same in both.
    fn agrees(&self, other: &GitStamp, files: &[PathBuf]) -> bool {
        let of = |s: &GitStamp| -> Vec<_> { s.files.iter().filter(|(f, _)| files.contains(f)).cloned().collect() };
        of(self) == of(other)
    }

    pub fn read(git: &Path, settings: &[PathBuf]) -> GitStamp {
        fn refs(dir: &Path, top: bool, out: &mut Vec<PathBuf>) {
            for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
                match e.file_type() {
                    Ok(t) if t.is_dir() => {
                        if !(top && e.file_name() == "agentsend") {
                            refs(&e.path(), false, out);
                        }
                    }
                    _ => out.push(e.path()),
                }
            }
        }
        let names = [
            "HEAD",
            "index",
            "packed-refs",
            "config",
            "config.worktree",
            "info/exclude",
            "info/attributes",
            "info/sparse-checkout",
            "logs/refs/stash",
            "reftable/tables.list",
            "shallow",
        ];
        let mut files: Vec<PathBuf> = names.iter().map(|n| git.join(n)).collect();
        refs(&git.join("refs"), true, &mut files);
        files.extend(settings.iter().cloned());
        files.sort();
        files.dedup();
        let files = files.into_par_iter().map(|f| (Item::of(&f).ok().map(|i| i.stamp()), f)).map(|(s, f)| (f, s)).collect();
        GitStamp { files, settings: settings.to_vec() }
    }
}

/// What Git said last time, and how to tell that it is still true.
#[derive(Clone, Serialize, Deserialize)]
struct View {
    stamp: GitStamp,
    files: Listing,
    skip: HashSet<String>,
    settings: Vec<PathBuf>,
    look: Look,
}

const VERSION: u32 = 2;

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Known {
    pub stamp: (u64, Time),
    pub hash: Hash,
    /// The ID Git gives this content, for small files in repos.
    pub blob: Option<[u8; 20]>,
}

/// Kept between syncs. Deleting it only makes the next sync slower.
#[derive(Default, Serialize, Deserialize)]
pub struct Memory {
    version: u32,
    /// Content hashes by path, with the size and time they were read at.
    pub hashes: HashMap<String, Known>,
    view: Option<View>,
}

impl Memory {
    fn file(folder: &Folder) -> PathBuf {
        folder.data().join("memory.bin")
    }

    pub fn load(folder: &Folder) -> Memory {
        std::fs::read(Self::file(folder))
            .ok()
            .and_then(|d| postcard::from_bytes::<Memory>(&d).ok())
            .filter(|m| m.version == VERSION)
            .unwrap_or_default()
    }

    pub fn save(&mut self, folder: &Folder) {
        self.version = VERSION;
        if let Ok(data) = postcard::to_stdvec(self) {
            let _ = std::fs::create_dir_all(folder.data());
            let _ = crate::config::write_atomic(&Self::file(folder), &data);
        }
    }
}

/// The folder as it is now.
pub struct Now {
    pub look: Look,
    pub listing: Listing,
    pub stamp: GitStamp,
    pub skip: HashSet<String>,
    pub memory: Memory,
    /// The memory is out of date and worth saving.
    pub changed: bool,
    /// When looking began.
    pub start: Time,
}

pub fn clock() -> Time {
    let d = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
    (d.as_secs() as i64, d.subsec_nanos())
}

/// True if a later change must give the file a different time.
pub fn settled(mtime: Time, start: Time) -> bool {
    // Windows updates its clock every 16 ms. Whole seconds can mean a USB
    // drive format that only records every second one.
    let wait = if mtime.1 == 0 { 2_100_000_000 } else { 50_000_000 };
    let ns = |t: Time| i128::from(t.0) * 1_000_000_000 + i128::from(t.1);
    ns(mtime) + wait < ns(start)
}

impl Now {
    /// A folder that holds nothing yet.
    pub fn empty(look: Look, stamp: GitStamp) -> Now {
        Now { look, listing: HashMap::new(), stamp, skip: HashSet::new(), memory: Memory::default(), changed: false, start: clock() }
    }

    pub fn same_files(&self, folder: &Folder) -> bool {
        walk(&folder.path, &self.skip).is_some_and(|w| w.items == self.listing)
    }

    pub fn same_git(&self, git: &Git) -> bool {
        self.stamp == self.stamp.again(git)
    }
}

/// Files that decide what counts as ignored or changed.
fn is_rule(key: &str) -> bool {
    matches!(key.rsplit('/').next(), Some(".gitignore" | ".gitattributes" | ".git"))
}

/// True if content could look different to Git than it is on disk, apart from
/// line endings.
fn has_filters(folder: &Folder, git: &Git, view: &View, items: &Listing) -> bool {
    let own = items.keys().filter(|k| k.rsplit('/').next() == Some(".gitattributes")).map(|k| folder.path.join(k));
    let shared = view.settings.iter().filter(|p| p.file_name().is_some_and(|n| n.to_string_lossy().contains("attributes"))).cloned();
    own.chain(shared).chain([git.dir().join("info/attributes")]).any(|f| match std::fs::read(&f) {
        Ok(d) => {
            let text = String::from_utf8_lossy(&d).to_lowercase();
            ["filter", "ident", "encoding", "[attr]"].iter().any(|w| text.contains(w))
        }
        Err(e) => e.kind() != std::io::ErrorKind::NotFound,
    })
}

/// Updates last time's answer after some files changed. Edits and deletions
/// are simple enough to work out here. Git decides about new files.
/// `None` means it needs a full look.
fn update(folder: &Folder, git: &Git, view: &View, items: &Listing, hashes: &mut HashMap<String, Known>) -> Option<(Look, bool)> {
    let gone = view.files.keys().filter(|k| !items.contains_key(*k));
    let changed: HashSet<&str> =
        items.iter().filter(|(k, i)| view.files.get(*k) != Some(i)).map(|(k, _)| k).chain(gone).map(String::as_str).collect();
    if changed.len() > 1000 || changed.iter().any(|k| is_rule(k)) {
        return None;
    }
    let mut look = view.look.clone();
    let staged = look.state.as_ref().map(|s| s.index.clone()).unwrap_or_default();
    let mut tracked: HashMap<String, (&str, &str)> = HashMap::new();
    for (path, meta) in index_entries(&staged) {
        let key = paths::key(path);
        if changed.contains(key.as_str()) && tracked.insert(key, (path, meta)).is_some() {
            return None;
        }
    }
    // Everything else in the index is unusual, such as `git add -N`.
    let affected = |p: &String| changed.contains(paths::key(p).as_str());
    if look.unwatched.iter().any(affected) || look.tracked.iter().filter(|(p, _)| affected(p)).count() != tracked.len() {
        return None;
    }
    let mut codes: HashMap<String, (String, u8)> = HashMap::new();
    for (code, p) in look.changes.iter().filter(|(_, p)| affected(p)) {
        // A path has two entries if it was staged for deletion and exists again.
        if codes.insert(paths::key(p), (p.clone(), code.as_bytes()[0])).is_some() {
            return None;
        }
    }
    let mut ask: HashSet<&str> = HashSet::new();
    let mut results = vec![];
    if !tracked.is_empty() && has_filters(folder, git, view, items) {
        return None;
    }
    for key in &changed {
        let item = items.get(*key);
        if item.is_some_and(|i| i.kind != Kind::File) || view.files.get(*key).is_some_and(|i| i.kind != Kind::File) {
            return None;
        }
        let Some((path, meta)) = tracked.get(*key) else {
            if renamed(view, key, item) {
                return None;
            }
            if codes.get(*key).is_some_and(|(_, c)| *c != b'?') {
                // Staged for deletion.
                return None;
            }
            match (item, codes.remove(*key)) {
                (Some(_), Some((path, _))) => results.push(("??".to_string(), path)),
                (Some(_), None) if look.others.iter().any(|p| paths::key(p) == **key) => {}
                (Some(_), None) => drop(ask.insert(key)),
                (None, _) => look.others.retain(|p| paths::key(p) != **key),
            }
            continue;
        };
        let mut part = meta.split(' ');
        if !part.next()?.starts_with("100") {
            return None;
        }
        let id = part.next()?;
        let work = match item {
            None => 'D',
            Some(i) => {
                let same = matches_id(folder, path, i, id, hashes)?;
                if same { ' ' } else { 'M' }
            }
        };
        let staged = codes.remove(*key).map_or(' ', |(_, c)| char::from(c));
        if (staged, work) != (' ', ' ') {
            results.push((format!("{staged}{work}"), path.to_string()));
        }
    }
    look.changes.retain(|(_, p)| !changed.contains(paths::key(p).as_str()));
    look.ignored = vec![];
    if !ask.is_empty() {
        ask_git(git, &ask, &mut look)?;
    }
    look.changes.extend(results);
    look.changes.sort_by(|a, b| (a.0 == "??", &a.1).cmp(&(b.0 == "??", &b.1)));
    look.others.sort();
    Some((look, !ask.is_empty()))
}

/// True if only upper and lower case changed. Our records have the old name.
fn renamed(view: &View, key: &str, item: Option<&Item>) -> bool {
    view.files.get(key).zip(item).is_some_and(|(a, b)| a.spelling != b.spelling)
}

/// Compares a file with its Git object. `None` if only Git can tell.
fn matches_id(folder: &Folder, path: &str, item: &Item, id: &str, hashes: &mut HashMap<String, Known>) -> Option<bool> {
    if item.kind != Kind::File || item.size > crate::scan::SMALL || id.len() != 40 {
        return None;
    }
    let same = |k: &Known| k.stamp == item.stamp() && k.blob.is_some_and(|b| hex_id(&b) == id);
    if hashes.get(path).is_some_and(same) {
        return Some(true);
    }
    let full = folder.path.join(path);
    let data = std::fs::read(&full).ok()?;
    if Item::of(&full).ok()? != (Item { spelling: 0, ..*item }) {
        return None;
    }
    let blob = crate::gitfiles::blob_id(&data);
    let same = hex_id(&blob) == id;
    if !same && data.contains(&b'\r') {
        // Git may convert line endings before it compares.
        return None;
    }
    hashes.insert(path.into(), Known { stamp: item.stamp(), hash: *blake3::hash(&data).as_bytes(), blob: Some(blob) });
    Some(same)
}

/// Works out the state after a commit or a branch change, without Git.
/// `None` means Git has to look, for example while something is staged.
fn after_commit(folder: &Folder, git: &Git, view: &View, items: &Listing, hashes: &mut HashMap<String, Known>) -> Option<Look> {
    let old = view.look.state.as_ref()?;
    let rules = |l: &Listing| -> HashMap<String, Item> { l.iter().filter(|(k, _)| is_rule(k)).map(|(k, i)| (k.clone(), *i)).collect() };
    if rules(items) != rules(&view.files) || !view.look.unwatched.is_empty() {
        return None;
    }
    let dir = git.dir();
    let mut refs = crate::gitfiles::read_refs(&dir)?;
    let stash = match refs.remove("refs/stash") {
        Some(s) if old.stash.first().map(|(id, _)| id) == Some(&s) => old.stash.clone(),
        Some(_) => return None,
        None => vec![],
    };
    refs.retain(|n, _| !NOT_SYNCED.iter().any(|s| n.starts_with(s)));
    let Head::Branch(name, _) = Head::unborn(&folder.path) else { return None };
    if !std::fs::read_to_string(dir.join("HEAD")).ok()?.starts_with("ref: refs/heads/") {
        return None;
    }
    let commit = refs.get(&name)?.clone();
    let index_time = Item::of(&dir.join("index")).ok()?.mtime.0;
    let (entries, tree) = crate::gitfiles::read_index(&dir.join("index"))?;
    // Equal means that nothing is staged.
    if tree? != crate::gitfiles::tree_of(&dir.join("objects"), &commit)? {
        return None;
    }
    let mut index = String::with_capacity(entries.len() * 100);
    let (mut tracked, mut keys, mut changes) = (Vec::with_capacity(entries.len()), HashSet::with_capacity(entries.len()), vec![]);
    let mut filters = None;
    for e in entries {
        let key = paths::key(&e.path);
        let hidden = view.skip.contains(&key) || key.match_indices('/').any(|(i, _)| view.skip.contains(&key[..=i]));
        if hidden || !matches!(e.mode, 0o100644 | 0o100755) {
            return None;
        }
        let id = hex_id(&e.id);
        match items.get(&key) {
            None => changes.push((" D".to_string(), e.path.clone())),
            Some(i) => {
                let time = i.mtime.0 as u32 == e.mtime.0 && (e.mtime.1 == 0 || e.mtime.1 == i.mtime.1);
                // A file changed in the same second as the index could look the same.
                let sure = time && i.kind == Kind::File && i.size == u64::from(e.size) && i.mtime.0 < index_time;
                if !sure {
                    if *filters.get_or_insert_with(|| has_filters(folder, git, view, items)) {
                        return None;
                    }
                    if !matches_id(folder, &e.path, i, &id, hashes)? {
                        changes.push((" M".to_string(), e.path.clone()));
                    }
                }
            }
        }
        index.push_str(&format!("{:o} {id} 0\t{}\0", e.mode, e.path));
        if !keys.insert(key) {
            return None;
        }
        tracked.push((e.path, false));
    }
    let before: HashMap<String, &String> = view.look.others.iter().map(|p| (paths::key(p), p)).collect();
    let mut others: Vec<String> = view.look.others.iter().filter(|p| p.ends_with('/')).cloned().collect();
    let mut ask = HashSet::new();
    for (key, item) in items.iter().filter(|(k, i)| i.kind != Kind::Folder && !keys.contains(*k)) {
        if renamed(view, key, Some(item)) {
            return None;
        }
        match before.get(key) {
            Some(p) => others.push(p.to_string()),
            None => drop(ask.insert(key.as_str())),
        }
    }
    let mut look = Look { others, changes, tracked, remotes: view.look.remotes.clone(), ..Look::default() };
    look.changes.extend(look.others.iter().map(|p| ("??".to_string(), p.clone())));
    if !ask.is_empty() {
        ask_git(git, &ask, &mut look)?;
    }
    look.changes.sort_by(|a, b| (a.0 == "??", &a.1).cmp(&(b.0 == "??", &b.1)));
    look.others.sort();
    look.state = Some(RepoState { head: Head::Branch(name, Some(commit)), refs, stash, index });
    Some(look)
}

/// Lets Git decide about a few new files.
fn ask_git(git: &Git, keys: &HashSet<&str>, look: &mut Look) -> Option<()> {
    if keys.len() > 40 || keys.iter().any(|k| k.len() > 400) {
        return None;
    }
    let part = git.look_at(keys).ok()?;
    let mentioned: HashSet<String> =
        part.changes.iter().map(|(_, p)| p).chain(&part.ignored).chain(&part.others).map(|p| paths::key(p)).collect();
    if mentioned.len() != keys.len() || !keys.iter().all(|k| mentioned.contains(*k)) {
        return None;
    }
    look.others.extend(part.others);
    look.ignored.extend(part.ignored);
    look.changes.extend(part.changes);
    Some(())
}

/// Lets tests compare our own answer with Git's. Not in release builds.
#[cfg(debug_assertions)]
fn compare(git: &Git, ours: &Look) -> Result<()> {
    if std::env::var_os("AGENTSEND_TEST_COMPARE").is_none() {
        return Ok(());
    }
    let gits = git.look()?;
    let sorted = |l: &Look| {
        let (mut c, mut o) = (l.changes.clone(), l.others.clone());
        c.sort();
        o.sort();
        (c, o, l.tracked.clone(), l.state.clone())
    };
    let (a, b) = (sorted(ours), sorted(&gits));
    if a != b {
        let text = format!("our answer differs from Git's: {:?} {:?} {}", (&a.0, &a.1), (&b.0, &b.1), a.3 == b.3);
        return crate::error::err(crate::error::Kind::Internal, text);
    }
    Ok(())
}

pub fn look(folder: &Folder, git: &Git) -> Result<Now> {
    let start = clock();
    let mut memory = Memory::load(folder);
    let mut settings = None;
    if let Some(v) = memory.view.take() {
        let (stamp, now) = rayon::join(|| GitStamp::read(&git.dir(), &v.settings), || walk(&folder.path, &v.skip));
        if stamp == v.stamp || stamp.agrees(&v.stamp, &v.settings) {
            settings = Some((v.settings.clone(), v.look.remotes.clone()));
        }
        if let (Some(now), true) = (now, settings.is_some()) {
            if stamp == v.stamp && now.items == v.files {
                let (look, skip) = (v.look.clone(), v.skip.clone());
                memory.view = Some(v);
                return Ok(Now { look, listing: now.items, stamp, skip, memory, changed: false, start });
            }
            let known = &mut memory.hashes;
            let (found, asked) = if stamp == v.stamp {
                update(folder, git, &v, &now.items, known).unzip()
            } else {
                (after_commit(folder, git, &v, &now.items, known), Some(true))
            };
            if let Some(mut look) = found {
                #[cfg(debug_assertions)]
                compare(git, &look)?;
                let mut skip = v.skip.clone();
                let ignored: Vec<String> = look.ignored.drain(..).map(|p| paths::key(&p)).filter(|k| !is_rule(k)).collect();
                let mut listing = now.items;
                listing.retain(|k, _| !ignored.contains(k));
                skip.extend(ignored);
                // Files can have changed again while Git was looking.
                let still = asked == Some(false)
                    || (GitStamp::read(&git.dir(), &v.settings) == stamp && walk(&folder.path, &skip).is_some_and(|w| w.items == listing));
                if still {
                    let calm = stamp.settled(start) && listing.values().all(|i| i.kind == Kind::Folder || settled(i.mtime, start));
                    // The old view stays true for the files it lists, so the next look can start from it.
                    memory.view = Some(if calm {
                        View { stamp: stamp.clone(), files: listing.clone(), skip: skip.clone(), settings: v.settings, look: look.clone() }
                    } else {
                        v
                    });
                    return Ok(Now { look, listing, stamp, skip, memory, changed: true, start });
                }
            }
        }
    }
    // Settings come first, so a change to them while Git runs is noticed next time.
    let (settings, remotes) = match settings {
        Some(s) => s,
        None => {
            let s = git.settings()?;
            (s.files, s.remotes)
        }
    };
    let mut tries = 0;
    loop {
        let start = clock();
        let (mut look, seen) = full_look(folder, git, &settings)?;
        look.remotes = remotes.clone();
        // A file that was moved away or back while Git looked keeps its old
        // time, so only comparing both lists can show it.
        tries += 1;
        if !seen.complete && tries < 4 {
            std::thread::sleep(std::time::Duration::from_millis(30 * tries));
            continue;
        }
        let Seen { stamp, skip, listing, complete, newest } = seen;
        // Anything newer could have changed after Git looked at it.
        if complete && newest.is_some_and(|n| settled(n, start)) && stamp.settled(start) {
            memory.view = Some(View { stamp: stamp.clone(), files: listing.clone(), skip: skip.clone(), settings, look: look.clone() });
        }
        return Ok(Now { look, listing, stamp, skip, memory, changed: true, start });
    }
}

struct Seen {
    stamp: GitStamp,
    skip: HashSet<String>,
    listing: Listing,
    /// Git and the listing agree on which files exist.
    complete: bool,
    /// Latest change, if the folder could be listed at once.
    newest: Option<Time>,
}

/// Asks Git about everything.
fn full_look(folder: &Folder, git: &Git, settings: &[PathBuf]) -> Result<(Look, Seen)> {
    let stamp = GitStamp::read(&git.dir(), settings);
    let mut look = git.look()?;
    // Ignored folders are not entered, unless Git tracks something inside.
    let tracked: HashSet<String> = look.tracked.iter().flat_map(|(p, _)| p.match_indices('/').map(|(i, _)| paths::key(&p[..=i]))).collect();
    let nested = look.others.iter().filter(|p| p.ends_with('/')).cloned();
    let ignored_rules: HashSet<String> = look.ignored.iter().map(|p| paths::key(p)).filter(|k| is_rule(k)).collect();
    let skip: HashSet<String> =
        look.ignored.drain(..).chain(nested).map(|p| paths::key(&p)).filter(|p| !tracked.contains(p) && !is_rule(p)).collect();
    let found = walk(&folder.path, &skip);
    let Some(found) = found else {
        // Without a listing, every file is checked one by one.
        let listing = one_by_one(folder, &look);
        return Ok((look, Seen { stamp, skip, listing, complete: true, newest: None }));
    };
    let known: HashSet<String> = look.tracked.iter().map(|(p, _)| p).chain(&look.others).map(|p| paths::key(p)).collect();
    let explained = |k: &str, i: &Item| i.kind != Kind::File || known.contains(k) || ignored_rules.contains(k) || k.ends_with("/.git");
    let missing: HashSet<&str> =
        look.changes.iter().filter(|(c, _)| c.ends_with('D')).map(|(_, p)| p).chain(&look.unwatched).map(String::as_str).collect();
    let tracked = look.tracked.iter().filter(|(_, nested)| !nested).map(|(p, _)| p);
    let mut expected = tracked.chain(look.others.iter().filter(|p| !p.ends_with('/')));
    let complete = found.items.iter().all(|(k, i)| explained(k, i))
        && expected.all(|p| missing.contains(p.as_str()) || found.items.contains_key(&paths::key(p)));
    Ok((look, Seen { stamp, skip, listing: found.items, complete, newest: Some(found.newest) }))
}

fn one_by_one(folder: &Folder, look: &Look) -> Listing {
    let mut all: HashSet<&str> = HashSet::new();
    for p in look.tracked.iter().map(|(p, _)| p).chain(&look.others) {
        all.extend(p.match_indices('/').map(|(i, _)| &p[..i]).chain([p.as_str()]));
    }
    all.into_par_iter()
        .filter_map(|p| Some((paths::key(p), Item::of(&folder.path.join(p)).ok()?)))
        .filter(|(_, i)| i.kind != Kind::Folder)
        .collect()
}
