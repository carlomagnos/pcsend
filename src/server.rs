//! The receiving side of a sync.

use crate::apply::{self, Staging};
use crate::config::{Config, Peer, random_hex};
use crate::error::{Context, Error, Kind, Result, err};
use crate::folder::Folder;
use crate::git::{self, Git, Head, RepoState};
use crate::net::{Conn, Frame, decode};
use crate::paths;
use crate::plan::{self, FileRules, Files, Op, Relation};
use crate::proto::*;
use crate::scan::{self, Hash, hash_file};
use rayon::prelude::*;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::Write;
use std::path::Path;
use std::sync::{Arc, Mutex, mpsc};

const SMALL: u64 = 1 << 20;

pub fn handle(conn: &mut Conn, config: &Config, peer: &Peer) -> Result<()> {
    conn.set_timeout(Some(std::time::Duration::from_secs(120)))?;
    let request = conn.recv::<Request>()?;
    conn.set_timeout(None)?;
    match request {
        Request::Ping => conn.send(&Reply::Pong),
        Request::Sync(r) => {
            let result = sync(conn, config, peer, *r);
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

fn open_target(config: &Config, req: &SyncRequest) -> Result<Target> {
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

fn sync(conn: &mut Conn, config: &Config, peer: &Peer, req: SyncRequest) -> Result<()> {
    if req.version != VERSION {
        return err(Kind::Rejected, "the PCs have different agentsend versions. Update both");
    }
    let mut ours: Files = BTreeMap::new();
    for f in &req.files {
        paths::check(&f.path)?;
        if ours.insert(paths::key(&f.path), f.clone()).is_some() {
            return err(Kind::Rejected, format!("two files are named {} except for upper and lower case", f.path));
        }
    }
    let Target { folder, git, new } = open_target(config, &req)?;
    let git = git.as_ref();
    let _lock = if req.dry_run { None } else { Some(folder.lock()?) };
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
    let our_repo = req.repo.as_ref();
    let mut same = new || linked;
    if let Some(r) = our_repo {
        r.state.check()?;
    }
    if let (Some(r), Some(git)) = (our_repo, git)
        && !new
    {
        if !linked {
            if git.format()? != r.format {
                return err(Kind::Rejected, "the two repos use different Git object formats");
            }
            let roots = git.roots()?;
            let shared = roots.iter().any(|x| r.roots.contains(x));
            if !roots.is_empty() && !shared {
                return err(Kind::Rejected, format!("{} on the other PC is a different repo with the same name", folder.path.display()));
            }
            same |= shared;
        }
    } else if our_repo.is_none() && saved.is_some() && !linked {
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
    let base = if same { saved.map(|s| s.base).unwrap_or_default() } else { BTreeMap::new() };

    // ---- compare ----
    let mut look = git.map(|g| g.look()).transpose()?.unwrap_or_default();
    let theirs: Files = scan::scan(&folder, &look, &state, false, !req.dry_run && !new)?.files;
    let empty =
        || RepoState { head: Head::Branch("refs/heads/main".into(), None), refs: BTreeMap::new(), stash: vec![], index: String::new() };
    let their_repo = match (our_repo, git) {
        (Some(_), Some(_)) => look.state.take(),
        (Some(_), None) => Some(empty()),
        _ => None,
    };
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
            let known = g.known(r.state.tips())?;
            let mut names: Vec<String> = t.refs.keys().cloned().collect();
            if let Head::Detached(_) = t.head {
                names.push("HEAD".into());
            }
            lost = g.commits_missing(&names, &known)?;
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
    let rules = FileRules { overwrite: req.overwrite, head, base: &base, our_name: &peer.name };
    let mut files = plan::files(&ours, &theirs, &rules);
    files.ops.retain(|op| !matches!(op, Op::Delete(f) if protected.contains(&paths::key(&f.path))));
    if !new {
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
        files = Default::default();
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
    report.git = git_plan.as_ref().map(|g| g.report.clone());
    if req.overwrite {
        let reach = answers_for(&answers.reachable, lost.iter().map(|c| c.id.clone()))?;
        lost.retain(|c| !reach.contains(&c.id));
        report.at_risk = at_risk(&files.ops, &base, lost, &look, our_repo.map(|r| &r.state), their_repo.as_ref())?;
    }

    // ---- what is missing? ----
    let staging = if req.dry_run { None } else { Some(Staging::open(&folder)?) };
    if let Some(s) = &staging {
        s.check();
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
            t.index != r.state.index || g.known(tips.iter().copied())?.len() < tips.len()
        }
        (Some(_), ..) => true,
        _ => false,
    };
    conn.send(&Reply::Plan(Box::new(Plan { report: report.clone(), need: need.clone(), have, wants_history, link: link.clone() })))?;
    let (Some(git), Some(staging)) = (git, staging) else { return Ok(()) };
    if req.dry_run {
        return Ok(());
    }

    receive(conn, git, &staging, &need.iter().map(|h| (*h, wanted[h])).collect())?;
    for h in wanted.keys().filter(|h| !staging.has(h)) {
        let from = local.get(h).ok_or_else(|| Error::new(Kind::Interrupted, "some content did not arrive"))?;
        if !staging.copy_from(&folder.path.join(from), h)? {
            return err(Kind::Interrupted, format!("{from} changed during the sync. Nothing was applied"));
        }
    }

    let repo = git_plan.as_ref().zip(their_repo.as_ref()).map(|(p, t)| (t, &p.target)).filter(|(a, b)| a != b);
    if !files.ops.is_empty() || repo.is_some() {
        let mode = if req.overwrite { "overwrite" } else { "sync" };
        report.backup_id = apply::apply(&folder, git, &files.ops, repo, &staging, &format!("{mode} from {}", peer.name))?;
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
    state.conflicts.extend(files.conflicts.iter().map(|c| (c.copy.clone(), c.path.clone())));
    state.conflicts.retain(|copy, _| folder.path.join(copy).exists());
    state.peers.insert(peer.id.clone(), crate::folder::PeerState { link, base: base.clone() });
    folder.save_state(&state)?;
    conn.send(&Reply::Done(Box::new(report), base.into_iter().collect()))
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

fn receive(conn: &mut Conn, git: &Git, staging: &Staging, need: &BTreeMap<Hash, u64>) -> Result<()> {
    let failure: Arc<Mutex<Option<Error>>> = Arc::default();
    let (tx, rx) = mpsc::sync_channel::<(Hash, Vec<u8>)>(256);
    let rx = Arc::new(Mutex::new(rx));
    let workers = std::thread::available_parallelism().map_or(8, |n| n.get() * 2).min(16);
    std::thread::scope(|scope| {
        for _ in 0..workers {
            let (rx, failure) = (rx.clone(), failure.clone());
            scope.spawn(move || {
                loop {
                    let Ok((hash, data)) = ({ rx.lock().unwrap().recv() }) else { break };
                    if let Err(e) = store(staging, &hash, &data) {
                        failure.lock().unwrap().get_or_insert(e);
                    }
                }
            });
        }
        let result = receive_loop(conn, git, staging, need, &tx, &failure);
        drop(tx);
        result
    })?;
    match failure.lock().unwrap().take() {
        Some(e) => Err(e),
        None => Ok(()),
    }
}

fn store(staging: &Staging, hash: &Hash, data: &[u8]) -> Result<()> {
    if blake3::hash(data).as_bytes() != hash {
        return err(Kind::Checksum, "a file arrived damaged");
    }
    // A half-written file is found by `Staging::check` before the next use.
    std::fs::write(staging.path(hash), data).context("cannot store a file there")
}

fn receive_loop(
    conn: &mut Conn,
    git: &Git,
    staging: &Staging,
    need: &BTreeMap<Hash, u64>,
    small: &mpsc::SyncSender<(Hash, Vec<u8>)>,
    failure: &Mutex<Option<Error>>,
) -> Result<()> {
    loop {
        if let Some(e) = failure.lock().unwrap().take() {
            return Err(e);
        }
        match conn.recv()? {
            Transfer::Commit => return Ok(()),
            Transfer::Cancel(e) => return Err(e),
            Transfer::PackEnd => return err(Kind::Rejected, "unexpected message"),
            Transfer::PackStart => {
                let mut child = git.unpack()?;
                let mut stdin = child.stdin.take().expect("piped");
                loop {
                    match conn.frame_in()? {
                        // A write error means Git stopped. Its message is read below.
                        Frame::Data(d) => {
                            let _ = stdin.write_all(&d);
                        }
                        Frame::Message(m) => match decode(&m)? {
                            Transfer::PackEnd => break,
                            Transfer::Cancel(e) => {
                                let _ = child.kill();
                                let _ = child.wait();
                                return Err(e);
                            }
                            _ => return err(Kind::Rejected, "unexpected message"),
                        },
                    }
                }
                drop(stdin);
                let out = child.wait_with_output().context("cannot run Git")?;
                if !out.status.success() {
                    return err(Kind::Checksum, format!("Git rejected the history: {}", String::from_utf8_lossy(&out.stderr).trim()));
                }
            }
            Transfer::File(hash, size) => {
                if need.get(&hash) != Some(&size) {
                    return err(Kind::Rejected, "a file was sent that was not requested");
                }
                let mut left = size;
                let mut next = |conn: &mut Conn| -> Result<Option<Vec<u8>>> {
                    if left == 0 {
                        return Ok(None);
                    }
                    match conn.frame_in()? {
                        Frame::Data(d) if !d.is_empty() && d.len() as u64 <= left => {
                            left -= d.len() as u64;
                            Ok(Some(d))
                        }
                        Frame::Message(m) => match decode(&m)? {
                            Transfer::Cancel(e) => Err(e),
                            _ => err(Kind::Rejected, "unexpected message"),
                        },
                        _ => err(Kind::Rejected, "unexpected data"),
                    }
                };
                if size <= SMALL {
                    let mut data = Vec::with_capacity(size as usize);
                    while let Some(d) = next(conn)? {
                        if data.is_empty() { data = d } else { data.extend_from_slice(&d) }
                    }
                    let _ = small.send((hash, data));
                    continue;
                }
                let temp = staging.temp();
                let mut file = std::fs::File::create(&temp).context("cannot store a file there")?;
                let mut hasher = blake3::Hasher::new();
                while let Some(d) = next(conn)? {
                    hasher.update(&d);
                    file.write_all(&d).context("cannot store a file there")?;
                }
                drop(file);
                if hasher.finalize().as_bytes() != &hash {
                    let _ = std::fs::remove_file(&temp);
                    return err(Kind::Checksum, "a file arrived damaged");
                }
                std::fs::rename(&temp, staging.path(&hash)).context("cannot store a file there")?;
            }
        }
    }
}

fn free_space(path: &Path) -> Option<u64> {
    use std::os::windows::ffi::OsStrExt;
    let wide: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
    let mut free = 0u64;
    // SAFETY: the path is null-terminated and `free` outlives the call.
    let ok = unsafe {
        windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW(wide.as_ptr(), &mut free, std::ptr::null_mut(), std::ptr::null_mut())
    };
    (ok != 0).then_some(free)
}
