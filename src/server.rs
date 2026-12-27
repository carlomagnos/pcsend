//! The receiving side of a sync.

use crate::apply::{self, Facts, Staging};
use crate::config::{Config, Peer, random_hex};
use crate::delta::{self, Piece};
use crate::error::{Context, Error, Kind, Result, err};
use crate::folder::Folder;
use crate::git::{self, Git, Head, RepoState};
use crate::gitfiles::{self, BlobPack, hex_id};
use crate::net::{Conn, Frame, decode, unpack};
use crate::paths;
use crate::plan::{self, FileRules, Files, Op, Relation};
use crate::proto::*;
use crate::quick::{self, GitStamp, Known, Now};
use crate::scan::{self, FileEntry, Hash, SMALL, hash_file};
use rayon::prelude::*;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::{Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::Child;
use std::sync::{Mutex, OnceLock, mpsc};
use std::time::{Duration, Instant};

pub fn handle(conn: &mut Conn, config: &Config, peer: &Peer) -> Result<()> {
    conn.set_timeout(Some(Duration::from_secs(120)))?;
    let mut request = conn.recv::<Request>()?;
    // The other PC greets first and sends its request once it is ready.
    let mut early = None;
    if let Request::Hello(name) = &request {
        conn.send(&Reply::Welcome)?;
        early = look_early(config, name);
        // Reading a large folder can take long.
        conn.set_timeout(None)?;
        request = match conn.recv() {
            Ok(r) => r,
            Err(_) => return Ok(()),
        };
    }
    conn.set_timeout(None)?;
    match request {
        Request::Hello(_) => err(Kind::Rejected, "unexpected message"),
        Request::Sync(_) | Request::Send(_) => {
            let result = match request {
                Request::Sync(r) => sync(conn, config, peer, *r, early),
                Request::Send(r) => crate::send::receive(conn, config, peer, r),
                Request::Hello(_) => Ok(()),
            };
            if let Err(e) = &result {
                let _ = conn.send(&Reply::Failed(e.clone()));
                conn.linger();
            }
            result
        }
    }
}

struct Target {
    folder: Folder,
    git: Option<Git>,
    /// Nothing is there yet.
    new: bool,
}

fn open_target(config: &Config, req: &mut SyncRequest, if_new: &mut dyn FnMut(&mut SyncRequest) -> Result<()>) -> Result<Target> {
    paths::check_name(&req.folder)?;
    let root = config.settings()?.root.ok_or_else(|| Error::new(Kind::Setup, "the other PC has no folder for synced projects"))?;
    if !root.is_dir() {
        return err(Kind::Setup, format!("{} does not exist on the other PC", root.display()));
    }
    let path = root.join(&req.folder);
    if paths::is_link(&path) || path.is_file() {
        return err(Kind::Rejected, format!("{} is a link or a file on the other PC", path.display()));
    }
    let new = std::fs::read_dir(&path).map_or(true, |mut d| d.next().is_none());
    let is_repo = req.repo.is_some();
    let mut folder = Folder::at(&path);
    if !new && folder.repo != is_repo {
        let (a, b) = if is_repo { ("a Git repo", "not one") } else { ("not a Git repo", "one") };
        return err(Kind::Rejected, format!("{} is {a} here but {b} on the other PC", path.display()));
    }
    if new {
        if_new(req)?;
    }
    if new && !req.dry_run {
        std::fs::create_dir_all(&path).context(format!("cannot create {}", path.display()))?;
        if let Some(repo) = &req.repo {
            let git = Git::repo(&path);
            git.init(&repo.format)?;
            for (name, url) in &repo.remotes {
                git.add_remote(name, url)?;
            }
        }
    }
    folder.repo = is_repo;
    let git = if new && req.dry_run { None } else { Some(folder.git(&config.home)?) };
    Ok(Target { folder, git, new })
}

/// Commit relations, answered here when possible and by the other PC when not.
struct Relations(HashMap<(String, String), Relation>);

impl Relations {
    fn get(&self, ours: &str, theirs: &str) -> Relation {
        if ours == theirs {
            return Relation::Same;
        }
        self.0.get(&(ours.into(), theirs.into())).copied().unwrap_or(Relation::Diverged)
    }
}

fn relations(git: Option<&Git>, ours: &RepoState, theirs: &RepoState) -> Result<(Relations, Vec<(String, String)>)> {
    let mut pairs: HashSet<(String, String)> = HashSet::new();
    if let (Some(a), Some(b)) = (ours.head.commit(), theirs.head.commit()) {
        pairs.insert((a.into(), b.into()));
    }
    for (name, a) in &ours.refs {
        if let Some(b) = theirs.refs.get(name) {
            pairs.insert((a.clone(), b.clone()));
        }
    }
    pairs.retain(|(a, b)| a != b);
    let mut found = Relations(HashMap::new());
    let mut ask = vec![];
    let Some(git) = git else { return Ok((found, ask)) };
    let known = git.known(pairs.iter().map(|(a, _)| a.as_str()))?;
    for (a, b) in pairs {
        if !known.contains(&a) {
            ask.push((a, b));
        } else {
            let r = if git.contains(&a, &b) {
                Relation::OursNewer
            } else if git.contains(&b, &a) {
                Relation::TheirsNewer
            } else {
                Relation::Diverged
            };
            found.0.insert((a, b), r);
        }
    }
    Ok((found, ask))
}

struct Early {
    path: PathBuf,
    start: Instant,
    backups: Option<quick::Item>,
    now: Now,
}

/// Looks at the folder while the other PC still reads its own.
fn look_early(config: &Config, name: &str) -> Option<Early> {
    paths::check_name(name).ok()?;
    let path = config.settings().ok()?.root?.join(name);
    let folder = Folder::at(&path);
    if paths::is_link(&path) || !folder.data().join("state.bin").is_file() {
        return None;
    }
    let (start, backups) = (Instant::now(), apply::backups_item(&folder));
    let now = quick::look(&folder, &folder.git(&config.home).ok()?).ok()?;
    Some(Early { path, start, backups, now })
}

/// Gets the parts of the other PC's file list that differ from `same`.
fn ask_parts(conn: &mut Conn, req: &mut SyncRequest, theirs: &Files, index: &str) -> Result<Files> {
    let same = parts(theirs.values(), index);
    let digests: Vec<Digest> = same.par_iter().map(Part::digest).collect();
    let differ: Vec<u8> = (0..=255u8).filter(|n| digests[usize::from(*n)] != req.parts[usize::from(*n)]).collect();
    let mut files = theirs.clone();
    let mut new: Vec<Part> = vec![];
    if !differ.is_empty() {
        conn.send(&Reply::Parts(differ.clone()))?;
        new = conn.recv()?;
        if new.len() != differ.len() {
            return err(Kind::Rejected, "unexpected answer");
        }
    }
    let same_index = differ.iter().zip(&new).all(|(n, p)| p.index == same[usize::from(*n)].index);
    for n in &differ {
        for f in &same[usize::from(*n)].files {
            files.remove(&paths::key(&f.path));
        }
    }
    let mut lines: Vec<String> = vec![];
    if !same_index {
        let kept = same.into_iter().enumerate().filter(|(n, _)| !differ.contains(&(*n as u8)));
        lines = kept.flat_map(|(_, p)| p.index).collect();
    }
    for (n, part) in differ.iter().zip(new) {
        if !same_index {
            lines.extend(part.index);
        }
        for f in part.files {
            paths::check(&f.path)?;
            if part_of(&f.path) != usize::from(*n) {
                return err(Kind::Rejected, "unexpected answer");
            }
            if let Some(other) = files.insert(paths::key(&f.path), f) {
                return err(Kind::Rejected, format!("two files are named {} except for upper and lower case", other.path));
            }
        }
    }
    if let Some(r) = &mut req.repo {
        if lines.iter().any(|l| l.find('\0') != Some(l.len() - 1)) {
            return err(Kind::Rejected, "the other PC sent invalid Git data");
        }
        r.state.index = if same_index { index.into() } else { join_index(lines) };
        r.state.check()?;
    }
    Ok(files)
}

fn sync(conn: &mut Conn, config: &Config, peer: &Peer, mut req: SyncRequest, early: Option<Early>) -> Result<()> {
    if req.version != VERSION {
        return err(Kind::Rejected, "the PCs have different agentsend versions. Update both");
    }
    if req.parts.len() != PARTS {
        return err(Kind::Rejected, "unexpected message");
    }
    let mut ours: Files = BTreeMap::new();
    // For a new folder everything is needed, and checked before it is created.
    let Target { folder, git, new } = open_target(config, &mut req, &mut |req| {
        ours = ask_parts(conn, req, &BTreeMap::new(), "")?;
        Ok(())
    })?;
    let git = git.as_ref();
    let lock = if req.dry_run { None } else { Some(folder.lock()?) };
    let mut report = Report { path: folder.path.display().to_string(), created: new, ..Default::default() };
    if let Some(git) = git {
        if !req.dry_run {
            if let Some(id) = apply::recover(&folder, git)? {
                report.warnings.push(format!("an earlier interrupted change ({id}) was undone there first"));
            }
        } else if apply::list(&folder).iter().any(|b| !b.done) {
            return err(Kind::Busy, "an earlier change was interrupted there. A real sync or restore will undo it first");
        }
        if folder.repo {
            git.check_supported(Kind::Rejected)?;
        }
    }

    // ---- is this the same folder? ----
    let mut state = folder.state()?;
    let saved = state.peers.get(&peer.id).cloned();
    let linked = saved.as_ref().is_some_and(|s| Some(&s.link) == req.link.as_ref());
    let mut same = new || linked;
    if let (Some(r), Some(git)) = (&req.repo, git)
        && !new
    {
        if !linked {
            if git.format()? != r.format {
                return err(Kind::Rejected, "the two repos use different Git object formats");
            }
            let roots = git.roots()?;
            conn.send(&Reply::Roots)?;
            let theirs: Vec<String> = conn.recv()?;
            let shared = roots.iter().any(|x| theirs.contains(x));
            if !roots.is_empty() && !shared {
                return err(Kind::Rejected, format!("{} on the other PC is a different repo with the same name", folder.path.display()));
            }
            same |= shared;
        }
    } else if req.repo.is_none() && saved.is_some() && !linked {
        return err(
            Kind::Rejected,
            format!(
                "a different folder named {} was synced there before. Rename this one, or remove {} there",
                req.folder,
                folder.data().display()
            ),
        );
    }
    let link = saved.as_ref().map(|s| s.link.clone()).or(req.link.clone()).unwrap_or_else(|| random_hex(8));
    let mut base = if same { saved.map(|s| s.base).unwrap_or_default() } else { BTreeMap::new() };
    let old_base = base.clone();
    if !base.is_empty() && digest(&base) != req.base {
        // They undid part of the last sync. Going back is not a newer version,
        // so those files are compared as if they had never been synced.
        conn.send(&Reply::Base)?;
        let theirs: HashSet<String> = conn.recv()?;
        base.retain(|k, _| theirs.contains(k));
    }

    // ---- compare ----
    let mut now = match git {
        // Used if it is fresh. Changes since then are caught before applying.
        Some(g) if !new => match early {
            Some(e)
                if e.path == folder.path
                    && e.start.elapsed() < Duration::from_secs(2)
                    && e.backups == apply::backups_item(&folder)
                    && e.now.same_git(g) =>
            {
                e.now
            }
            _ => quick::look(&folder, g)?,
        },
        _ => {
            let state = req.repo.as_ref().map(|_| RepoState {
                head: Head::unborn(&folder.path),
                refs: BTreeMap::new(),
                stash: vec![],
                index: String::new(),
            });
            let stamp = GitStamp::read(&folder.path.join(".git"), &[]);
            Now::empty(git::Look { state, ..Default::default() }, stamp)
        }
    };
    let scan = scan::scan(&folder, &mut now, &state, false, !req.dry_run && !new)?;
    let (theirs, mut blobs) = (scan.files, scan.blobs);
    if !new {
        let index = req.repo.as_ref().and(now.look.state.as_ref()).map(|s| s.index.as_str());
        ours = ask_parts(conn, &mut req, &theirs, index.unwrap_or(""))?;
    }
    let our_repo = req.repo.as_ref();
    let their_repo = our_repo.and(now.look.state.clone());
    let look = &now.look;
    let fresh = theirs.is_empty() && (new || apply::is_empty(&folder.path));
    // Nothing to lose, for example after an interrupted first sync.
    let bare = theirs.is_empty() && their_repo.as_ref().is_none_or(|t| t.tips().is_empty());
    if req.overwrite && !same && !bare {
        return err(
            Kind::Rejected,
            format!("{} already exists there and was never synced with this PC. Run a normal sync first", folder.path.display()),
        );
    }
    let mut questions = Questions::default();
    let mut rel = Relations(HashMap::new());
    let mut lost = vec![];
    if let (Some(r), Some(t)) = (our_repo, &their_repo) {
        (rel, questions.contains) = relations(git, &r.state, t)?;
        if req.overwrite
            && let Some(g) = git
        {
            let (ours, theirs) = (r.state.tips(), t.tips());
            let known = if theirs.is_subset(&ours) { HashSet::new() } else { g.known(ours.iter().copied())? };
            let mut names: Vec<String> = t.refs.keys().cloned().collect();
            if let Head::Detached(_) = t.head {
                names.push("HEAD".into());
            }
            if !theirs.is_subset(&ours) {
                lost = g.commits_missing(&names, &known)?;
            }
            questions.reachable = lost.iter().map(|c| c.id.clone()).collect();
        }
    }
    if req.overwrite {
        questions.protected = theirs.iter().filter(|(k, _)| !ours.contains_key(*k)).map(|(_, f)| f.path.clone()).collect();
    }
    let asked = questions.contains.clone();
    conn.send(&Reply::Ask(questions))?;
    let answers: Answers = conn.recv()?;
    let protected = answers_for(&answers.protected, theirs.iter().filter(|(k, _)| !ours.contains_key(*k)).map(|(k, _)| k.clone()))?;
    for (pair, contained) in asked.into_iter().zip(&answers.contains) {
        // We do not know their commit, so it cannot be part of our history.
        rel.0.insert(pair, if *contained { Relation::OursNewer } else { Relation::Diverged });
    }

    let git_plan = match (our_repo, &their_repo) {
        (Some(r), Some(t)) => Some(plan::repo(&r.state, t, req.overwrite, look.has_staged(), &peer.name, &|a, b| rel.get(a, b))),
        _ => None,
    };
    let head = match (our_repo, &their_repo) {
        (Some(r), Some(t)) => plan::head_relation(&r.state, t, &|a, b| rel.get(a, b)),
        _ => None,
    };
    let deleted: HashSet<String> = look.changes.iter().filter(|(code, _)| code.contains('D')).map(|(_, p)| paths::key(p)).collect();
    let rules = FileRules { overwrite: req.overwrite, head, base: &base, deleted: &deleted, our_name: &peer.name };
    let mut files = plan::files(&ours, &theirs, &rules);
    let follows_index = our_repo.zip(git_plan.as_ref()).is_some_and(|(r, p)| p.target.index == r.state.index);
    report.renamed = plan::renames(&ours, &theirs, req.overwrite, follows_index);
    files.ops.retain(|op| !matches!(op, Op::Delete(f) if protected.contains(&paths::key(&f.path))));
    if !fresh {
        let reasons: Vec<Option<String>> = files.ops.par_iter().map(|op| blocked(&folder.path, &theirs, op, req.overwrite)).collect();
        let mut reasons = reasons.into_iter();
        files.ops.retain(|op| match reasons.next().flatten() {
            None => true,
            Some(reason) => {
                if !reason.is_empty() {
                    report.blocked.push((op.path().into(), reason));
                }
                false
            }
        });
    }
    if git_plan.as_ref().is_some_and(|g| g.leave_files) {
        let copies: HashSet<&str> = files.conflicts.iter().map(|c| c.copy.as_str()).collect();
        let changes = files.ops.iter().filter_map(Op::incoming).map(|f| &f.path).filter(|p| !copies.contains(p.as_str()));
        report.files_held_back = changes.chain(files.conflicts.iter().map(|c| &c.path)).cloned().collect();
        report.files_held_back.sort();
        files.ops.clear();
        files.conflicts.clear();
    }
    if let (Some(p), Some(t), Some(g)) = (&git_plan, &their_repo, git) {
        let busy = g.other_worktree_branches()?;
        if let Some(b) = busy.iter().find(|b| p.target.refs.get(*b) != t.refs.get(*b)) {
            return err(Kind::Rejected, format!("branch {} is open in another worktree there", git::short(b)));
        }
    }

    // ---- describe ----
    let copies: HashSet<&str> = files.conflicts.iter().map(|c| c.copy.as_str()).collect();
    for op in &files.ops {
        match op {
            Op::Add(f) if copies.contains(f.path.as_str()) => {}
            Op::Add(f) => report.added.push(f.path.clone()),
            Op::Replace(f, _) => report.changed.push(f.path.clone()),
            Op::Delete(f) => report.deleted.push(f.path.clone()),
        }
    }
    report.conflicts = files.conflicts.clone();
    report.changed_there = std::mem::take(&mut files.changed_there);
    report.only_there = std::mem::take(&mut files.only_there);
    report.deleted_there = std::mem::take(&mut files.deleted_there);
    report.git = git_plan.as_ref().map(|g| g.report.clone());
    if req.overwrite {
        let reach = answers_for(&answers.reachable, lost.iter().map(|c| c.id.clone()))?;
        lost.retain(|c| !reach.contains(&c.id));
        report.at_risk = at_risk(&files.ops, &base, lost, look, our_repo.map(|r| &r.state), their_repo.as_ref())?;
    }

    // ---- what is missing? ----
    let mut staging = if req.dry_run || files.ops.is_empty() { None } else { Some(Staging::open(&folder)?) };
    if let Some(s) = staging.as_mut().filter(|_| fresh) {
        s.lay_out(&files.ops)?;
    }
    let local: HashMap<Hash, &str> = theirs.values().map(|f| (f.hash, f.path.as_str())).collect();
    let mut wanted: BTreeMap<Hash, u64> = BTreeMap::new();
    let mut space = 0;
    for f in files.ops.iter().filter_map(Op::incoming) {
        space += f.size;
        wanted.insert(f.hash, f.size);
    }
    let need: Vec<Hash> =
        wanted.keys().filter(|h| !local.contains_key(*h) && !staging.as_ref().is_some_and(|s| s.has(h))).copied().collect();
    let by_hash = apply::placed_by_move(&files.ops);
    let partial = staging.as_ref().map(|s| s.partials(need.iter().map(|h| by_hash[h]))).unwrap_or_default();
    let mut sketches = vec![];
    let mut old_versions: OldVersions = HashMap::new();
    if !req.dry_run {
        for op in &files.ops {
            let Op::Replace(old, new) = op else { continue };
            if old.size > SMALL && new.size > SMALL && need.contains(&new.hash) && !old_versions.contains_key(&new.hash) {
                let path = folder.path.join(&old.path);
                // Without a sketch the whole file is sent.
                if let Ok((sketch, cuts)) = delta::sketch(&path, old.size) {
                    sketches.push((new.hash, sketch));
                    old_versions.insert(new.hash, (path, cuts));
                }
            }
        }
    }
    let free = free_space(if new && req.dry_run { folder.path.parent().unwrap_or(&folder.path) } else { &folder.path });
    if free.is_some_and(|free| free < space + (64 << 20)) {
        let message = format!("not enough disk space there: {} MB needed", (space >> 20) + 64);
        if !req.dry_run {
            return err(Kind::DiskFull, message);
        }
        report.warnings.push(message);
    }
    let have = their_repo.as_ref().map(|t| t.tips().into_iter().map(String::from).collect()).unwrap_or_default();
    let wants_history = match (our_repo, &their_repo, git) {
        (Some(r), Some(t), Some(g)) => {
            let tips = r.state.tips();
            let new: Vec<&str> = tips.difference(&t.tips()).copied().collect();
            t.index != r.state.index || g.known(new.iter().copied())?.len() < new.len()
        }
        (Some(_), ..) => true,
        _ => false,
    };
    let repo = git_plan.as_ref().zip(their_repo.as_ref()).map(|(p, t)| (t, &p.target)).filter(|(a, b)| a != b);
    let changes = !files.ops.is_empty() || !report.renamed.is_empty() || repo.is_some();
    conn.send(&Reply::Plan(Box::new(Plan {
        report: report.clone(),
        need: need.clone(),
        partial: partial.iter().map(|(h, n)| (*h, *n)).collect(),
        sketches,
        have,
        wants_history,
        changes,
        link: link.clone(),
    })))?;
    let Some(git) = git else { return Ok(()) };
    if req.dry_run {
        return Ok(());
    }

    let staging = match staging {
        Some(s) => s,
        None => Staging::open(&folder)?,
    };
    let need: HashMap<Hash, &FileEntry> = need.iter().map(|h| (*h, by_hash[h])).collect();
    let receiver = Receiver {
        git: Some(git),
        staging: &staging,
        need: &need,
        partial: &partial,
        old: &old_versions,
        repo: our_repo.is_some(),
        ids: Mutex::default(),
        blobs: OnceLock::new(),
    };
    receiver.run(conn)?;
    blobs.extend(receiver.ids.into_inner().unwrap());
    let rebuilt = match receiver.blobs.into_inner() {
        Some(b) => b.finish().map(|_| true)?,
        None => false,
    };
    if let (true, Some(r)) = (rebuilt, our_repo) {
        let staged = git::index_entries(&r.state.index).filter(|(_, m)| !m.starts_with("160000")).filter_map(|(_, m)| m.split(' ').nth(1));
        let all: HashSet<&str> = r.state.tips().into_iter().chain(staged).collect();
        git.check_complete(&all.iter().map(|s| format!("{s}\n")).collect::<String>())?;
    }
    for h in wanted.keys().filter(|h| !staging.has(h)) {
        let from = local.get(h).ok_or_else(|| Error::new(Kind::Interrupted, "some content did not arrive"))?;
        if !staging.copy_from(&folder.path.join(from), h)? {
            return err(Kind::Interrupted, format!("{from} changed during the sync. Nothing was applied"));
        }
    }

    if changes {
        let mode = if req.overwrite { "overwrite" } else { "sync" };
        let matching = repo.map(|(old, new)| matching(&files.ops, &theirs, &blobs, look, old, new)).unwrap_or_default();
        let facts = Facts { now: Some(&now), fresh, matching, renamed: report.renamed.clone() };
        report.backup_id = apply::apply(&folder, git, &files.ops, repo, &staging, &format!("{mode} from {}", peer.name), &facts)?;
    }
    staging.clear();

    let mut after: BTreeMap<String, Hash> = theirs.iter().map(|(k, f)| (k.clone(), f.hash)).collect();
    for op in &files.ops {
        let key = paths::key(op.path());
        match op.incoming() {
            Some(f) => after.insert(key, f.hash),
            None => after.remove(&key),
        };
    }
    let base = plan::agreed(&ours, &after, &base, &files.conflicts);
    let old_conflicts = state.conflicts.clone();
    state.conflicts.extend(files.conflicts.iter().map(|c| (c.copy.clone(), c.path.clone())));
    state.conflicts.retain(|copy, _| folder.path.join(copy).exists());
    state.peers.insert(peer.id.clone(), crate::folder::PeerState { link, base: base.clone() });
    if base != old_base || state.conflicts != old_conflicts || !linked {
        folder.save_state(&state)?;
    }
    if changes {
        for (old, new) in &report.renamed {
            if let Some(known) = now.memory.hashes.remove(old) {
                now.memory.hashes.insert(new.clone(), known);
            }
        }
        for op in &files.ops {
            now.memory.hashes.remove(op.path());
            if let Some(f) = op.incoming() {
                let known = Known { stamp: (f.size, f.mtime), hash: f.hash, blob: blobs.get(&f.hash).copied() };
                now.memory.hashes.insert(f.path.clone(), known);
            }
        }
    }
    drop(lock);
    conn.send(&Reply::Done(Box::new(report), base_update(&old_base, base, &req.base)))?;
    if changes {
        // Looks again now, so the next sync does not have to.
        let git = folder.git(&config.home)?;
        std::thread::spawn(move || {
            now.memory.save(&folder);
            if let Ok(mut now) = quick::look(&folder, &git) {
                let _ = scan::scan(&folder, &mut now, &state, false, true);
            }
        });
    }
    Ok(())
}

fn base_update(old: &BTreeMap<String, Hash>, new: BTreeMap<String, Hash>, theirs: &Hash) -> BaseUpdate {
    if digest(old) != *theirs {
        return BaseUpdate::All(new.into_iter().collect());
    }
    if *old == new {
        return BaseUpdate::Same;
    }
    let gone = old.keys().filter(|k| !new.contains_key(*k)).map(|k| (k.clone(), None));
    let set = new.iter().filter(|(k, h)| old.get(*k) != Some(h)).map(|(k, h)| (k.clone(), Some(*h)));
    BaseUpdate::Changes(gone.chain(set).collect())
}

/// Files that will have the same content as their staged version.
fn matching(
    ops: &[Op],
    theirs: &Files,
    blobs: &HashMap<Hash, [u8; 20]>,
    look: &git::Look,
    old: &RepoState,
    new: &RepoState,
) -> HashMap<String, (u64, quick::Time)> {
    let ops: HashMap<String, Option<&FileEntry>> = ops.iter().map(|op| (paths::key(op.path()), op.incoming())).collect();
    let old: HashMap<&str, &str> = git::index_entries(&old.index).collect();
    let edited: HashSet<&str> = look.changes.iter().filter(|(c, _)| !c.ends_with(' ')).map(|(_, p)| p.as_str()).collect();
    git::index_entries(&new.index)
        .filter_map(|(path, meta)| {
            let key = paths::key(path);
            let op = ops.get(&key);
            let f = match op {
                Some(f) => (*f)?,
                None => theirs.get(&key)?,
            };
            let id = meta.split(' ').nth(1)?;
            let same = blobs.get(&f.hash).is_some_and(|b| hex_id(b) == id);
            // Git itself called it unchanged, for example after converting line endings.
            let clean = op.is_none() && old.get(path) == Some(&meta) && !edited.contains(path);
            (same || clean).then(|| (path.to_string(), (f.size, f.mtime)))
        })
        .collect()
}

fn answers_for(answers: &[bool], items: impl Iterator<Item = String>) -> Result<HashSet<String>> {
    let items: Vec<String> = items.collect();
    if !answers.is_empty() && answers.len() != items.len() {
        return err(Kind::Rejected, "unexpected answer");
    }
    Ok(items.into_iter().zip(answers).filter(|(_, yes)| **yes).map(|(i, _)| i).collect())
}

/// Why an addition must not happen. An empty reason means it is not needed.
fn blocked(root: &Path, theirs: &Files, op: &Op, overwrite: bool) -> Option<String> {
    let Op::Add(f) = op else { return None };
    let at = match paths::join(root, &f.path) {
        Ok(p) => p,
        Err(e) => return Some(e.message),
    };
    let parent_file = f.path.match_indices('/').find_map(|(i, _)| {
        let dir = &f.path[..i];
        let there = root.join(dir);
        (there.exists() && !there.is_dir() && !(overwrite && theirs.contains_key(&paths::key(dir)))).then(|| dir.to_string())
    });
    if let Some(dir) = parent_file {
        return Some(format!("{dir} is a file there"));
    }
    if at.is_dir() {
        return (!overwrite).then(|| "a folder with this name exists there".into());
    }
    if std::fs::symlink_metadata(&at).is_err() {
        return None;
    }
    // It exists but was not listed, so it is ignored, a secret or a link there.
    let same = hash_file(&at).is_ok_and(|h| h == f.hash);
    Some(if same { String::new() } else { "ignored or protected there".into() })
}

fn at_risk(
    ops: &[Op],
    base: &BTreeMap<String, Hash>,
    lost: Vec<git::Lost>,
    look: &git::Look,
    ours: Option<&RepoState>,
    theirs: Option<&RepoState>,
) -> Result<AtRisk> {
    let mut risk = AtRisk::default();
    // Content that came from this PC in the last sync is not unique to them.
    let unique: HashMap<String, &Op> = ops
        .iter()
        .filter(|op| match op {
            Op::Replace(old, _) | Op::Delete(old) => base.get(&paths::key(&old.path)) != Some(&old.hash),
            Op::Add(_) => true,
        })
        .map(|op| (paths::key(op.path()), op))
        .collect();
    let (Some(ours), Some(theirs)) = (ours, theirs) else {
        risk.uncommitted = unique
            .values()
            .filter(|op| !matches!(op, Op::Add(_)))
            .map(|op| RiskFile { path: op.path().into(), state: "changed since the last sync".into() })
            .collect();
        risk.uncommitted.sort_by(|a, b| a.path.cmp(&b.path));
        return Ok(risk);
    };
    risk.branches = theirs
        .refs
        .keys()
        .filter(|n| n.starts_with("refs/heads/") && !ours.refs.contains_key(*n))
        .map(|n| git::short(n).to_string())
        .collect();
    for c in &lost {
        if theirs.refs.contains_key(&format!("refs/heads/{}", c.branch)) && !risk.branches.contains(&c.branch) {
            risk.branches.push(c.branch.clone());
        }
    }
    risk.commits = lost.into_iter().map(|c| RiskCommit { id: c.id[..10].into(), subject: c.subject, branch: c.branch }).collect();
    risk.stashes = theirs.stash.iter().filter(|(s, _)| !ours.stash.iter().any(|(o, _)| o == s)).map(|(_, m)| m.clone()).collect();
    let our_index: HashMap<&str, &str> = git::index_entries(&ours.index).collect();
    let their_index: HashMap<&str, &str> = git::index_entries(&theirs.index).collect();
    for (code, path) in look.changes.iter().cloned() {
        let (staged, work) = (code.as_bytes()[0], code.as_bytes()[1]);
        let staged_apart = !matches!(staged, b' ' | b'?') && work != b' ' && our_index.get(path.as_str()) != their_index.get(path.as_str());
        let content = match unique.get(&paths::key(&path)) {
            Some(Op::Add(_)) => staged == b'D' || work == b'D',
            Some(_) => true,
            None => false,
        };
        if content || staged_apart {
            let state = match (staged, work) {
                (b'?', _) => "new file, never committed",
                (b'D', _) | (_, b'D') => "deleted",
                (b' ', _) => "modified",
                (_, b' ') => "staged",
                _ => "staged, then modified again",
            };
            risk.uncommitted.push(RiskFile { path, state: state.into() });
        }
    }
    Ok(risk)
}

type Batch = (Vec<(Hash, u32)>, bool, Vec<u8>);

/// Stores what arrives, on several threads.
pub struct Receiver<'a> {
    /// Missing when only files arrive.
    git: Option<&'a Git>,
    staging: &'a Staging,
    need: &'a HashMap<Hash, &'a FileEntry>,
    partial: &'a HashMap<Hash, u64>,
    /// Older versions of large files, and where their pieces are.
    old: &'a OldVersions,
    repo: bool,
    /// Git's IDs of the small files that arrived.
    ids: Mutex<HashMap<Hash, [u8; 20]>>,
    blobs: OnceLock<BlobPack>,
}

type OldVersions = HashMap<Hash, (PathBuf, Vec<delta::Cut>)>;

impl<'a> Receiver<'a> {
    /// Accepts files only.
    pub fn plain(
        staging: &'a Staging,
        need: &'a HashMap<Hash, &'a FileEntry>,
        partial: &'a HashMap<Hash, u64>,
        old: &'a OldVersions,
    ) -> Receiver<'a> {
        Receiver { git: None, staging, need, partial, old, repo: false, ids: Mutex::default(), blobs: OnceLock::new() }
    }

    fn git(&self) -> Result<&Git> {
        self.git.ok_or_else(|| Error::new(Kind::Rejected, "unexpected message"))
    }

    pub fn run(&self, conn: &mut Conn) -> Result<()> {
        let failure: Mutex<Option<Error>> = Mutex::default();
        let (tx, rx) = mpsc::sync_channel::<Batch>(16);
        let rx = Mutex::new(rx);
        let workers = std::thread::available_parallelism().map_or(8, |n| n.get() * 2).min(16);
        let packs = std::thread::scope(|scope| {
            for _ in 0..workers {
                scope.spawn(|| {
                    loop {
                        let Ok(batch) = ({ rx.lock().unwrap().recv() }) else { break };
                        if failure.lock().unwrap().is_none()
                            && let Err(e) = self.store(batch)
                        {
                            failure.lock().unwrap().get_or_insert(e);
                        }
                    }
                });
            }
            let result = self.read(conn, &tx, &failure);
            drop(tx);
            result
        })?;
        if let Some(e) = failure.into_inner().unwrap() {
            return Err(e);
        }
        for p in packs {
            gitfiles::finish_unpack(p)?;
        }
        Ok(())
    }

    fn store(&self, (list, packed, data): Batch) -> Result<()> {
        let data = if packed { unpack(&data)? } else { data };
        let mut rest = &data[..];
        let (mut ids, mut stored) = (vec![], vec![]);
        for (hash, size) in list {
            let f = self.wanted(&hash, size.into())?;
            let Some((data, after)) = rest.split_at_checked(size as usize) else { return err(Kind::Rejected, "unexpected data") };
            rest = after;
            if blake3::hash(data).as_bytes() != &hash {
                return err(Kind::Checksum, "a file arrived damaged");
            }
            if self.repo {
                ids.push((hash, gitfiles::blob_id(data)));
                if let Some(b) = self.blobs.get() {
                    b.add(&hash, data)?;
                }
            }
            // A half-written file is found by `Staging::check` before the next use.
            let write = || -> std::io::Result<()> {
                let mut file = std::fs::File::create(self.staging.path(&hash))?;
                file.write_all(data)?;
                scan::set_file_time(&file, f.mtime);
                Ok(())
            };
            write().context("cannot store a file there")?;
            stored.push(hash);
        }
        self.staging.add(stored);
        self.ids.lock().unwrap().extend(ids);
        Ok(())
    }

    fn wanted(&self, hash: &Hash, size: u64) -> Result<&FileEntry> {
        let f = self.need.get(hash).filter(|f| f.size == size);
        f.copied().ok_or_else(|| Error::new(Kind::Rejected, "a file was sent that was not requested"))
    }

    fn read(&self, conn: &mut Conn, small: &mpsc::SyncSender<Batch>, failure: &Mutex<Option<Error>>) -> Result<Vec<Child>> {
        let mut packs = vec![];
        loop {
            if let Some(e) = failure.lock().unwrap().take() {
                return Err(e);
            }
            match conn.recv()? {
                Transfer::Commit => return Ok(packs),
                Transfer::Cancel(e) => return Err(e),
                Transfer::PackEnd => return err(Kind::Rejected, "unexpected message"),
                Transfer::Blobs(list) => {
                    if !list.iter().all(|h| self.need.contains_key(h)) || self.blobs.set(BlobPack::start(self.git()?, list)?).is_err() {
                        return err(Kind::Rejected, "unexpected message");
                    }
                }
                Transfer::PackStart => packs.push(self.read_pack(conn)?),
                Transfer::Batch(list, packed) => match conn.frame_in()? {
                    Frame::Data(d) => {
                        let _ = small.send((list, packed, d));
                    }
                    Frame::Message(_) => return err(Kind::Rejected, "unexpected message"),
                },
                Transfer::File(hash, pieces) => self.read_large(conn, hash, &pieces)?,
            }
        }
    }

    /// Git checks the pack while more data arrives.
    fn read_pack(&self, conn: &mut Conn) -> Result<Child> {
        let mut child = self.git()?.unpack()?;
        let mut stdin = child.stdin.take().expect("piped");
        loop {
            match conn.frame_in()? {
                // A write error means Git stopped. Its message is read later.
                Frame::Data(d) => {
                    let _ = stdin.write_all(&d);
                }
                Frame::Message(m) => match decode(&m)? {
                    Transfer::PackEnd => return Ok(child),
                    Transfer::Cancel(e) => {
                        let _ = child.kill();
                        let _ = child.wait();
                        return Err(e);
                    }
                    _ => return err(Kind::Rejected, "unexpected message"),
                },
            }
        }
    }

    /// Passes on what a file consists of, in order: new data, and pieces of the old version.
    fn read_pieces(
        &self,
        conn: &mut Conn,
        pieces: &[Piece],
        old: Option<(&[delta::Cut], &std::fs::File)>,
        mut left: u64,
        out: mpsc::SyncSender<Vec<u8>>,
    ) -> Result<()> {
        let wrong = || Error::new(Kind::Rejected, "unexpected data");
        let mut add = |d: Vec<u8>| -> Result<()> {
            left = left.checked_sub(d.len() as u64).ok_or_else(wrong)?;
            out.send(d).map_err(|_| Error::new(Kind::Internal, "cannot store a file there"))
        };
        for piece in pieces {
            match piece {
                Piece::Old(first, count) => {
                    let (cuts, from) = old.ok_or_else(wrong)?;
                    let range = *first as usize..(*first as usize).saturating_add(*count as usize);
                    let cuts = cuts.get(range).filter(|c| !c.is_empty()).ok_or_else(wrong)?;
                    let (mut at, end) = (cuts[0].start, cuts[cuts.len() - 1].start + cuts[cuts.len() - 1].len);
                    while at < end {
                        let mut buf = vec![0; (end - at).min(4 << 20) as usize];
                        delta::read_at(from, at, &mut buf).context("cannot read a file there")?;
                        at += buf.len() as u64;
                        add(buf)?;
                    }
                }
                Piece::New(len) => {
                    let mut new = *len;
                    while new > 0 {
                        match conn.frame_in()? {
                            Frame::Data(d) if !d.is_empty() && d.len() as u64 <= new => {
                                new -= d.len() as u64;
                                add(d)?;
                            }
                            Frame::Message(m) => match decode(&m)? {
                                Transfer::Cancel(e) => return Err(e),
                                _ => return err(Kind::Rejected, "unexpected message"),
                            },
                            _ => return Err(wrong()),
                        }
                    }
                }
            }
        }
        if left > 0 { Err(wrong()) } else { Ok(()) }
    }

    fn read_large(&self, conn: &mut Conn, hash: Hash, pieces: &[Piece]) -> Result<()> {
        let store = "cannot store a file there";
        let have = self.partial.get(&hash).copied().unwrap_or(0);
        let f = self.need.get(&hash).ok_or_else(|| Error::new(Kind::Rejected, "a file was sent that was not requested"))?;
        let temp = self.staging.partial(&hash);
        let mut hasher = blake3::Hasher::new();
        if have > 0 {
            hasher.update_mmap_rayon(&temp).context("cannot read a file there")?;
        }
        let file = std::fs::File::options().write(true).create(true).truncate(have == 0).open(&temp);
        let mut file = file.context(store)?;
        file.seek(SeekFrom::Start(have)).context(store)?;
        let old = self.old.get(&hash);
        let old_file = old.map(|(p, _)| std::fs::File::open(p)).transpose().context("cannot read a file there")?;
        // Stores one block while the next one arrives.
        std::thread::scope(|scope| {
            let (tx, blocks) = mpsc::sync_channel::<Vec<u8>>(8);
            let (file, hasher) = (&mut file, &mut hasher);
            let writer = scope.spawn(move || {
                blocks.into_iter().try_for_each(|d| {
                    let hash = || {
                        // Smaller pieces are not worth sharing between cores.
                        if d.len() > 256 << 10 {
                            hasher.update_rayon(&d)
                        } else {
                            hasher.update(&d)
                        };
                    };
                    rayon::join(hash, || file.write_all(&d)).1
                })
            });
            let read = self.read_pieces(conn, pieces, old.map(|(_, c)| &c[..]).zip(old_file.as_ref()), f.size - have, tx);
            // A full disk ends both, and is the reason that matters.
            writer.join().expect("no panic").context(store)?;
            read
        })?;
        scan::set_file_time(&file, f.mtime);
        drop(file);
        if hasher.finalize().as_bytes() != &hash {
            let _ = std::fs::remove_file(&temp);
            return err(Kind::Checksum, "a file arrived damaged");
        }
        std::fs::rename(&temp, self.staging.path(&hash)).context("cannot store a file there")?;
        self.staging.add([hash]);
        Ok(())
    }
}

pub fn free_space(path: &Path) -> Option<u64> {
    use std::os::windows::ffi::OsStrExt;
    let wide: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
    let mut free = 0u64;
    // SAFETY: the path is null-terminated and `free` outlives the call.
    let ok = unsafe {
        windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW(wide.as_ptr(), &mut free, std::ptr::null_mut(), std::ptr::null_mut())
    };
    (ok != 0).then_some(free)
}
