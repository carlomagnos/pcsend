//! The sending side of a sync.

use crate::config::Config;
use crate::delta::{self, Piece, Sketch};
use crate::error::{Context, Error, Kind, Result, err};
use crate::folder::Folder;
use crate::git::{Git, RepoState, index_entries};
use crate::gitfiles::hex_id;
use crate::net::{self, Conn};
use crate::proto::*;
use crate::quick::{self, Now};
use crate::scan::{self, FileEntry, Hash, SMALL, Scan};
use crate::{apply, paths};
use rayon::prelude::*;
use std::collections::{HashMap, HashSet};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Child;
use std::sync::mpsc;

const CHUNK: usize = 1 << 20;

pub struct Options {
    pub path: Option<PathBuf>,
    pub device: String,
    pub address: Option<String>,
    pub overwrite: bool,
    pub dry_run: bool,
}

pub struct Outcome {
    pub report: Report,
    pub folder: PathBuf,
    pub device: String,
    pub via: &'static str,
    pub scan: Scan,
    /// The other PC had to change something.
    pub changed: bool,
    pub bytes_sent: u64,
}

/// Runs a sync. `warn` receives the plan before anything changes on the other PC.
pub fn sync(config: &Config, opts: &Options, warn: impl FnOnce(&Report)) -> Result<Outcome> {
    let folder = Folder::source(opts.path.as_deref())?;
    let name = folder.name()?;
    let peer = config.find_peer(&opts.device)?;
    let git = folder.git(&config.home)?;
    let _lock = if opts.dry_run { None } else { Some(folder.lock()?) };
    if !opts.dry_run {
        apply::recover(&folder, &git)?;
    }
    if folder.repo {
        git.check_supported(Kind::Source)?;
    }
    let id = config.identity()?;
    let mut state = folder.state()?;
    let (dialed, looked) = std::thread::scope(|s| {
        let dial = s.spawn(|| {
            let (mut conn, via) = net::dial(config, &id, &peer, opts.address.as_deref())?;
            // Reads a refusal at once. It could get lost while we scan.
            conn.send(&Request::Hello(name.clone()))?;
            match conn.recv()? {
                Reply::Welcome => Ok((conn, via)),
                _ => err(Kind::Rejected, "unexpected answer"),
            }
        });
        let looked = quick::look(&folder, &git).and_then(|mut now| {
            let scan = scan::scan(&folder, &mut now, &state, true, !opts.dry_run)?;
            Ok((now, scan))
        });
        (dial.join().expect("no panic"), looked)
    });
    let (mut conn, via) = dialed?;
    let (mut now, mut scan) = looked?;
    let mut index = String::new();
    let repo = match now.look.state.take() {
        Some(s) => {
            let format = s.format().map_or_else(|| git.format(), |f| Ok(f.to_string()))?;
            index = s.index.clone();
            Some(Repo { format, state: RepoState { index: String::new(), ..s }, remotes: std::mem::take(&mut now.look.remotes) })
        }
        None => None,
    };
    let mut parts = parts(scan.files.values(), &index);
    let our_state = repo.as_ref().map(|r| RepoState { index, ..r.state.clone() });
    let there = |e: Error| match e.kind {
        Kind::Interrupted | Kind::NotPaired => e,
        _ => Error::new(e.kind, format!("{}: {}", peer.name, e.message)),
    };
    conn.send(&Request::Sync(Box::new(SyncRequest {
        version: VERSION,
        folder: name,
        overwrite: opts.overwrite,
        dry_run: opts.dry_run,
        link: state.peers.get(&peer.id).map(|p| p.link.clone()),
        base: digest(&state.peers.get(&peer.id).map(|p| p.base.clone()).unwrap_or_default()),
        parts: parts.par_iter().map(Part::digest).collect(),
        repo,
    })))?;
    let questions = loop {
        match conn.recv()? {
            Reply::Parts(list) => {
                let send: Vec<Part> = list.iter().map(|n| std::mem::take(&mut parts[usize::from(*n)])).collect();
                conn.send(&send)?
            }
            Reply::Roots => conn.send(&git.roots()?)?,
            Reply::Base => conn.send(&state.peers.get(&peer.id).map(|p| p.base.keys().collect::<Vec<_>>()).unwrap_or_default())?,
            Reply::Ask(q) => break q,
            Reply::Failed(e) => return Err(there(e)),
            _ => return err(Kind::Rejected, "unexpected answer"),
        }
    };
    conn.send(&answer(&folder, &git, questions)?)?;
    let plan = match conn.recv()? {
        Reply::Plan(p) => *p,
        Reply::Failed(e) => return Err(there(e)),
        _ => return err(Kind::Rejected, "unexpected answer"),
    };
    warn(&plan.report);
    let done = |report, scan, conn: &Conn| Outcome {
        report,
        folder: folder.path.clone(),
        device: peer.name.clone(),
        via,
        scan,
        changed: plan.changes,
        bytes_sent: conn.sent,
    };
    if opts.dry_run {
        return Ok(done(plan.report, scan, &conn));
    }

    // Saved first, so a lost connection cannot make the folders look unrelated.
    if state.peers.get(&peer.id).map(|p| &p.link) != Some(&plan.link) {
        state.peers.entry(peer.id.clone()).or_default().link = plan.link.clone();
        folder.save_state(&state)?;
    }
    let by_hash = scan.files.values().map(|f| (f.hash, f)).collect();
    let sent = (|| {
        let history = our_state.as_ref().filter(|_| plan.wants_history);
        let mut blobs = HashSet::new();
        if let Some(s) = history.filter(|s| plan.need.len() > MANY && s.format() == Some("sha1")) {
            // Most new objects are files that are sent anyway.
            let staged: HashSet<&str> = index_entries(&s.index).filter_map(|(_, m)| m.split(' ').nth(1)).collect();
            let ids = plan.need.iter().filter_map(|h| Some((*h, hex_id(scan.blobs.get(h)?))));
            let mut list = vec![];
            for (hash, id) in ids.filter(|(_, id)| staged.contains(id.as_str())) {
                list.push(hash);
                blobs.insert(id);
            }
            conn.queue(&Transfer::Blobs(list))?;
        }
        std::thread::scope(|threads| {
            // Git prepares the history while files are being sent.
            let pack = history.map(|s| threads.spawn(|| start_pack(&git, s, &now, &plan, &blobs)));
            send_files(&mut conn, &folder.path, &by_hash, &plan.need, &plan.partial, &plan.sketches, &mut |_, _| {})?;
            match pack {
                Some(p) => send_pack(&mut conn, p.join().expect("no panic")?),
                None => Ok(()),
            }
        })?;
        if plan.changes {
            if !now.same_files(&folder) {
                scan.files.par_iter().try_for_each(|(_, f)| scan::check_unchanged(&folder.path, f))?;
            }
            if let Some(s) = &our_state
                && !now.same_git(&git)
                && git.state()? != *s
            {
                return err(Kind::Interrupted, "this repo changed during the sync. Nothing was applied");
            }
        }
        conn.send(&Transfer::Commit)
    })();
    if let Err(e) = sent {
        return Err(their_reason(&mut conn, e, there));
    }
    match conn.recv()? {
        Reply::Done(report, base) => {
            let same = matches!(base, BaseUpdate::Same);
            let ours = &mut state.peers.entry(peer.id.clone()).or_default().base;
            match base {
                BaseUpdate::Same => {}
                BaseUpdate::All(all) => *ours = all.into_iter().collect(),
                BaseUpdate::Changes(list) => {
                    for (path, hash) in list {
                        match hash {
                            Some(h) => ours.insert(path, h),
                            None => ours.remove(&path),
                        };
                    }
                }
            }
            if !same {
                folder.save_state(&state)?;
            }
            scan.files.clear();
            Ok(done(*report, scan, &conn))
        }
        Reply::Failed(e) => Err(there(e)),
        _ => err(Kind::Rejected, "unexpected answer"),
    }
}

fn answer(folder: &Folder, git: &Git, q: Questions) -> Result<Answers> {
    let known = git.known(q.contains.iter().map(|(_, old)| old.as_str()))?;
    let contains = q.contains.iter().map(|(new, old)| known.contains(old) && git.contains(new, old)).collect();
    let ignored = git.ignored(&q.protected)?;
    let protected = q
        .protected
        .iter()
        // Present here but not listed means it was skipped, for example as a secret.
        .map(|p| {
            paths::check(p).is_ok() && (ignored.contains(p) || std::fs::symlink_metadata(folder.path.join(p)).is_ok_and(|m| !m.is_dir()))
        })
        .collect();
    let reachable = if q.reachable.is_empty() {
        vec![]
    } else {
        let all = git.reachable()?;
        q.reachable.iter().map(|c| all.contains(c)).collect()
    };
    Ok(Answers { contains, protected, reachable })
}

pub fn stopped(conn: &Conn) -> Result<()> {
    if conn.has_incoming() { err(Kind::Interrupted, "the other PC stopped the sync") } else { Ok(()) }
}

/// Below this, listing objects costs more than it saves.
const MANY: usize = 100;

fn start_pack(git: &Git, state: &RepoState, now: &Now, plan: &Plan, blobs: &HashSet<String>) -> Result<Child> {
    let wanted = git.wanted(state, &now.look, &plan.have)?;
    if blobs.is_empty() {
        return git.pack(wanted, true);
    }
    let objects = git.objects(&wanted)?;
    git.pack(objects.iter().filter(|o| !blobs.contains(*o)).map(|o| format!("{o}\n")).collect(), false)
}

fn send_pack(conn: &mut Conn, mut child: Child) -> Result<()> {
    let mut out = child.stdout.take().expect("piped");
    let mut buf = vec![0u8; CHUNK];
    out.read_exact(&mut buf[..12]).map_err(|_| Error::new(Kind::Source, "Git could not read this repo's history. Try `git fsck`"))?;
    let count = u32::from_be_bytes([buf[8], buf[9], buf[10], buf[11]]);
    if count > 0 {
        conn.queue(&Transfer::PackStart)?;
        conn.data(&buf[..12])?;
        loop {
            let n = out.read(&mut buf).context("cannot read history")?;
            if n == 0 {
                break;
            }
            conn.data(&buf[..n])?;
            stopped(conn)?;
        }
    } else {
        std::io::copy(&mut out, &mut std::io::sink()).context("cannot read history")?;
    }
    if !child.wait().context("cannot run Git")?.success() {
        return err(Kind::Source, "Git could not read this repo's history. Try `git fsck`");
    }
    if count > 0 { conn.queue(&Transfer::PackEnd) } else { Ok(()) }
}

/// Tells the other PC that sending failed. If it stopped first, its reason is the useful one.
pub fn their_reason(conn: &mut Conn, ours: Error, there: impl Fn(Error) -> Error) -> Error {
    if conn.has_incoming()
        && let Ok(Reply::Failed(theirs)) = conn.recv()
    {
        return there(theirs);
    }
    let _ = conn.send(&Transfer::Cancel(ours.clone()));
    ours
}

/// Sends the contents that are needed. `progress` gets the bytes done and in total.
pub fn send_files(
    conn: &mut Conn,
    root: &Path,
    by_hash: &HashMap<Hash, &FileEntry>,
    need: &[Hash],
    partial: &[(Hash, u64)],
    sketches: &[(Hash, Sketch)],
    progress: &mut dyn FnMut(u64, u64),
) -> Result<()> {
    let files: Vec<&FileEntry> = need
        .iter()
        .map(|h| by_hash.get(h).copied().ok_or_else(|| Error::new(Kind::Rejected, "unknown content was requested")))
        .collect::<Result<_>>()?;
    let total = files.iter().map(|f| f.size).sum();
    let mut done = 0;
    let (small, large): (Vec<_>, Vec<_>) = files.into_iter().partition(|f| f.size <= SMALL);
    let changed = |f: &FileEntry| Error::new(Kind::Interrupted, format!("{} changed during the sync. Nothing was applied", f.path));
    let mut groups: Vec<Vec<&FileEntry>> = vec![];
    let mut room = 0;
    for f in small {
        if room < f.size.max(1024) {
            groups.push(vec![]);
            room = SMALL;
        }
        room = room.saturating_sub(f.size.max(1024));
        groups.last_mut().expect("just added").push(f);
    }
    ahead(
        |out| {
            for some in groups.chunks(8) {
                let read: Vec<Result<_>> = some
                    .par_iter()
                    .map(|group| {
                        let mut all = vec![];
                        for f in group {
                            let data = std::fs::read(root.join(&f.path)).map_err(|_| changed(f))?;
                            if blake3::hash(&data).as_bytes() != &f.hash {
                                return Err(changed(f));
                            }
                            all.extend_from_slice(&data);
                        }
                        let packed = net::pack(&all);
                        let list = group.iter().map(|f| (f.hash, f.size as u32)).collect();
                        let size = all.len() as u64;
                        Ok((Transfer::Batch(list, packed.is_some()), packed.unwrap_or(all), size))
                    })
                    .collect();
                if !read.into_iter().all(|r| out.send(r).is_ok()) {
                    return;
                }
            }
        },
        |(message, data, size)| {
            conn.queue(&message)?;
            conn.data(&data)?;
            done += size;
            progress(done, total);
            stopped(conn)
        },
    )?;
    for f in large {
        // Continues where an interrupted sync stopped.
        let have = partial.iter().find(|(h, n)| *h == f.hash && *n < f.size).map_or(0, |(_, n)| *n);
        let (pieces, send) = match sketches.iter().find(|(h, _)| *h == f.hash) {
            Some((_, old)) => delta::pieces(&root.join(&f.path), have, f.size, old).map_err(|_| changed(f))?,
            None => (vec![Piece::New(f.size - have)], vec![(have, f.size - have)]),
        };
        conn.queue(&Transfer::File(f.hash, pieces))?;
        // A frame never crosses from one range into the next.
        let blocks =
            send.into_iter().flat_map(|(at, len)| (0..len).step_by(CHUNK).map(move |i| (at + i, (len - i).min(CHUNK as u64) as usize)));
        let blocks: Vec<(u64, usize)> = blocks.collect();
        // What the other PC has counts as done.
        done += f.size - blocks.iter().map(|(_, len)| *len as u64).sum::<u64>();
        ahead(
            |out| {
                let read = || -> Result<()> {
                    let file = std::fs::File::open(root.join(&f.path)).map_err(|_| changed(f))?;
                    let mut compress = true;
                    for some in blocks.chunks(8) {
                        let mut chunks = vec![];
                        for (at, len) in some {
                            let mut buf = vec![0u8; *len];
                            delta::read_at(&file, *at, &mut buf).map_err(|_| changed(f))?;
                            chunks.push(buf);
                        }
                        // Videos and archives do not get smaller, so stop trying.
                        compress = compress && net::pack(&chunks[0]).is_some();
                        let ready: Vec<_> = chunks
                            .into_par_iter()
                            .map(|c| match compress.then(|| net::pack(&c)).flatten() {
                                Some(p) => (c.len() as u64, true, p),
                                None => (c.len() as u64, false, c),
                            })
                            .collect();
                        if !ready.into_iter().all(|c| out.send(Ok(c)).is_ok()) {
                            break;
                        }
                    }
                    Ok(())
                };
                if let Err(e) = read() {
                    let _ = out.send(Err(e));
                }
            },
            |(size, packed, data)| {
                done += size;
                progress(done, total);
                if packed { conn.packed(&data) } else { conn.data(&data) }?;
                stopped(conn)
            },
        )?;
    }
    Ok(())
}

/// Prepares data on another thread while earlier data is being sent.
pub fn ahead<T: Send>(make: impl FnOnce(mpsc::SyncSender<Result<T>>) + Send, mut send: impl FnMut(T) -> Result<()>) -> Result<()> {
    std::thread::scope(|s| {
        let (tx, rx) = mpsc::sync_channel(8);
        s.spawn(move || make(tx));
        for item in rx {
            send(item?)?;
        }
        Ok(())
    })
}
