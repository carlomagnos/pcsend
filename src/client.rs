//! The sending side of a sync.

use crate::config::Config;
use crate::error::{Context, Error, Kind, Result, err};
use crate::folder::Folder;
use crate::git::{Git, RepoState};
use crate::net::{self, Conn};
use crate::proto::*;
use crate::scan::{self, FileEntry, Hash, Scan};
use crate::{apply, paths};
use rayon::prelude::*;
use std::collections::HashMap;
use std::io::Read;
use std::path::{Path, PathBuf};

const SMALL: u64 = 1 << 20;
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
    let (mut conn, via) = net::dial(config, &config.identity()?, &peer, opts.address.as_deref())?;

    let mut state = folder.state()?;
    let (look, extra) = std::thread::scope(|s| {
        let extra = s.spawn(|| if folder.repo { (git.roots(), git.remotes()) } else { (Ok(vec![]), vec![]) });
        (git.look(), extra.join().expect("no panic"))
    });
    let mut look = look?;
    let mut scan = scan::scan(&folder, &look, &state, true, !opts.dry_run)?;
    let repo = match look.state.take() {
        Some(s) => {
            let format = s.format().map_or_else(|| git.format(), |f| Ok(f.to_string()))?;
            Some(Repo { format, roots: extra.0?, state: s, remotes: extra.1 })
        }
        None => None,
    };
    let our_state = repo.as_ref().map(|r| r.state.clone());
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
        files: scan.files.values().cloned().collect(),
        repo,
    })))?;
    let questions = match conn.recv()? {
        Reply::Ask(q) => q,
        Reply::Failed(e) => return Err(there(e)),
        _ => return err(Kind::Rejected, "unexpected answer"),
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
        bytes_sent: conn.sent,
    };
    if opts.dry_run {
        return Ok(done(plan.report, scan, &conn));
    }

    // Saved first, so a lost connection cannot make the folders look unrelated.
    state.peers.entry(peer.id.clone()).or_default().link = plan.link;
    folder.save_state(&state)?;
    let sent = (|| {
        if let Some(s) = our_state.as_ref().filter(|_| plan.wants_history) {
            if plan.report.created {
                git.warm_up();
            }
            send_history(&mut conn, &git, s, &plan.have)?;
        }
        send_files(&mut conn, &folder.path, &scan, &plan.need)?;
        scan.files.par_iter().try_for_each(|(_, f)| scan::check_unchanged(&folder.path, f))?;
        if let Some(s) = &our_state
            && git.state()? != *s
        {
            return err(Kind::Interrupted, "this repo changed during the sync. Nothing was applied");
        }
        conn.send(&Transfer::Commit)
    })();
    if let Err(e) = sent {
        // If they stopped first, their reason is the useful one.
        if conn.has_incoming()
            && let Ok(Reply::Failed(theirs)) = conn.recv()
        {
            return Err(there(theirs));
        }
        let _ = conn.send(&Transfer::Cancel(e.clone()));
        return Err(e);
    }
    match conn.recv()? {
        Reply::Done(report, base) => {
            state.peers.entry(peer.id.clone()).or_default().base = base.into_iter().collect();
            folder.save_state(&state)?;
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

fn stopped(conn: &Conn) -> Result<()> {
    if conn.has_incoming() { err(Kind::Interrupted, "the other PC stopped the sync") } else { Ok(()) }
}

fn send_history(conn: &mut Conn, git: &Git, state: &RepoState, have: &[String]) -> Result<()> {
    let mut child = git.pack(state, have)?;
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

fn send_files(conn: &mut Conn, root: &Path, scan: &Scan, need: &[Hash]) -> Result<()> {
    let by_hash: HashMap<Hash, &FileEntry> = scan.files.values().map(|f| (f.hash, f)).collect();
    let files: Vec<&FileEntry> = need
        .iter()
        .map(|h| by_hash.get(h).copied().ok_or_else(|| Error::new(Kind::Rejected, "unknown content was requested")))
        .collect::<Result<_>>()?;
    let (small, large): (Vec<_>, Vec<_>) = files.into_iter().partition(|f| f.size <= SMALL);
    let changed = |f: &FileEntry| Error::new(Kind::Interrupted, format!("{} changed during the sync. Nothing was applied", f.path));
    for group in small.chunks(256) {
        let read: Vec<Result<Vec<u8>>> = group
            .par_iter()
            .map(|f| {
                let data = std::fs::read(root.join(&f.path)).map_err(|_| changed(f))?;
                if blake3::hash(&data).as_bytes() == &f.hash { Ok(data) } else { Err(changed(f)) }
            })
            .collect();
        for (f, data) in group.iter().zip(read) {
            conn.queue(&Transfer::File(f.hash, f.size))?;
            let data = data?;
            if !data.is_empty() {
                conn.data(&data)?;
            }
        }
        stopped(conn)?;
    }
    for f in large {
        let mut file = std::fs::File::open(root.join(&f.path)).map_err(|_| changed(f))?;
        conn.queue(&Transfer::File(f.hash, f.size))?;
        let mut buf = vec![0u8; CHUNK];
        let mut left = f.size;
        while left > 0 {
            let want = left.min(CHUNK as u64) as usize;
            file.read_exact(&mut buf[..want]).map_err(|_| changed(f))?;
            conn.data(&buf[..want])?;
            left -= want as u64;
            stopped(conn)?;
        }
    }
    Ok(())
}
