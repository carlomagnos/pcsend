//! Every call to the `git` program.
//!
//! Hooks are always disabled, and Git never writes working files for us.

use crate::error::{Context, Error, Kind, Result, err};
use crate::quick::Item;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::OnceLock;

pub const BACKUP_REFS: &str = "refs/agentsend/backup/";
pub const NOT_SYNCED: [&str; 4] = [BACKUP_REFS, "refs/bisect/", "refs/worktree/", "refs/rewritten/"];

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Head {
    /// Full ref name, and its commit unless the branch has none yet.
    Branch(String, Option<String>),
    Detached(String),
}

impl Head {
    /// The branch a repo without commits is on.
    pub fn unborn(work: &Path) -> Head {
        let text = std::fs::read_to_string(work.join(".git/HEAD")).unwrap_or_default();
        Head::Branch(text.trim().strip_prefix("ref: ").unwrap_or("refs/heads/main").into(), None)
    }

    /// True if both are on the same branch, whatever its commit is.
    pub fn same_place(&self, other: &Head) -> bool {
        match (self, other) {
            (Head::Branch(a, _), Head::Branch(b, _)) => a == b,
            _ => self == other,
        }
    }

    pub fn commit(&self) -> Option<&str> {
        match self {
            Head::Branch(_, c) => c.as_deref(),
            Head::Detached(c) => Some(c),
        }
    }

    pub fn label(&self) -> String {
        match self {
            Head::Branch(b, _) => short(b).to_string(),
            Head::Detached(c) => format!("detached at {}", &c[..10.min(c.len())]),
        }
    }
}

/// Everything about a repo except its files and objects.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepoState {
    pub head: Head,
    pub refs: BTreeMap<String, String>,
    /// Newest first: commit and message.
    pub stash: Vec<(String, String)>,
    /// `git ls-files --stage -z`: what is staged.
    pub index: String,
}

/// Files and state, read in one go.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Look {
    pub state: Option<RepoState>,
    /// In the index. True marks a submodule.
    pub tracked: Vec<(String, bool)>,
    /// Not tracked and not ignored. Nested repos end in `/`.
    pub others: Vec<String>,
    /// Uncommitted changes: two-letter code and path.
    pub changes: Vec<(String, String)>,
    /// Folders and files that match an ignore rule.
    pub ignored: Vec<String>,
    /// Marked so that Git does not report changes to them.
    pub unwatched: Vec<String>,
    /// Names and addresses, without saved passwords.
    pub remotes: Vec<(String, String)>,
}

/// Files whose settings decide what Git answers, and the remotes among them.
pub struct Settings {
    pub files: Vec<PathBuf>,
    pub remotes: Vec<(String, String)>,
}

impl Look {
    pub fn has_staged(&self) -> bool {
        self.changes.iter().any(|(code, _)| !code.starts_with([' ', '?']))
    }
}

#[derive(Debug, Clone)]
pub struct Lost {
    pub id: String,
    pub subject: String,
    pub branch: String,
}

/// Parsed `git status` output.
struct Status {
    look: Look,
    commit: Option<String>,
    branch: Option<String>,
    /// From `git add -N`: listed, but without content yet.
    contentless: HashSet<String>,
}

const STATUS: [&str; 8] =
    ["status", "--porcelain=v2", "--branch", "-z", "-uall", "--no-renames", "--ignore-submodules=all", "--ignored=matching"];

pub struct Git {
    work: PathBuf,
    /// Used for plain folders, so `.gitignore` works the same without a repo.
    shadow: Option<PathBuf>,
}

/// Git for Windows puts a small launcher in PATH that starts the real program.
/// Calling the real one directly halves the time of every call.
fn program() -> &'static str {
    static PATH: OnceLock<String> = OnceLock::new();
    PATH.get_or_init(|| {
        let dirs = std::env::var_os("PATH").unwrap_or_default();
        std::env::split_paths(&dirs)
            .find(|d| d.join("git.exe").is_file())
            .and_then(|d| {
                let real = d.parent()?.join("mingw64/bin/git.exe");
                real.is_file().then(|| real.display().to_string())
            })
            .unwrap_or_else(|| "git".into())
    })
}

pub fn short(name: &str) -> &str {
    ["refs/heads/", "refs/tags/", "refs/remotes/"].iter().find_map(|p| name.strip_prefix(p)).unwrap_or(name)
}

fn valid_sha(s: &str) -> bool {
    matches!(s.len(), 40 | 64) && s.bytes().all(|b| b.is_ascii_hexdigit())
}

impl RepoState {
    /// Checks a state that came from another PC.
    pub fn check(&self) -> Result<()> {
        let bad = || err(Kind::Rejected, "the other PC sent invalid Git data");
        let shas = self.refs.values().chain(self.stash.iter().map(|(s, _)| s));
        if !shas.map(String::as_str).chain(self.head.commit()).all(valid_sha) {
            return bad();
        }
        // The same rules as `git check-ref-format`.
        let plain = |n: &str| {
            n.starts_with("refs/")
                && !n.starts_with(BACKUP_REFS)
                && n != "refs/stash"
                && !n.contains("..")
                && !n.contains("@{")
                && n.split('/').all(|p| !p.is_empty() && !p.starts_with('.') && !p.ends_with('.') && !p.ends_with(".lock"))
                && !n.bytes().any(|b| b <= b' ' || b == 127 || b"~^:?*[\\".contains(&b))
        };
        if let Head::Branch(b, _) = &self.head
            && !(b.starts_with("refs/heads/") && plain(b))
        {
            return bad();
        }
        if !self.refs.keys().all(|n| plain(n)) || self.stash.iter().any(|(_, m)| m.contains(['\n', '\0'])) {
            return bad();
        }
        for (path, _) in index_entries(&self.index) {
            if path.split('/').any(|p| p.eq_ignore_ascii_case(".git") || p == ".." || p.is_empty()) {
                return bad();
            }
        }
        Ok(())
    }

    /// Which kind of object IDs this repo uses, if it has any.
    pub fn format(&self) -> Option<&'static str> {
        let index = index_entries(&self.index).next().and_then(|(_, m)| m.split(' ').nth(1));
        let any = self.tips().into_iter().next().or(index)?;
        Some(if any.len() == 64 { "sha256" } else { "sha1" })
    }

    /// Every commit this state needs, without repeats.
    pub fn tips(&self) -> BTreeSet<&str> {
        self.refs.values().chain(self.stash.iter().map(|(s, _)| s)).map(String::as_str).chain(self.head.commit()).collect()
    }
}

/// Path and `mode sha stage` for each index entry.
pub fn index_entries(index: &str) -> impl Iterator<Item = (&str, &str)> {
    index.split('\0').filter_map(|e| e.split_once('\t')).map(|(meta, path)| (path, meta))
}

fn text(bytes: Vec<u8>) -> Result<String> {
    String::from_utf8(bytes).map_err(|_| Error::new(Kind::Source, "a Git path or name is not valid UTF-8"))
}

impl Git {
    pub fn repo(work: &Path) -> Git {
        Git { work: work.into(), shadow: None }
    }

    /// Git rules for a folder that is not a repo.
    pub fn plain(work: &Path, home: &Path) -> Result<Git> {
        let dir = home.join("plain-rules");
        let git = Git { work: work.into(), shadow: Some(dir.join(".git")) };
        if !dir.join(".git/info/exclude").exists() {
            std::fs::create_dir_all(&dir).context("cannot create settings folder")?;
            Git::repo(&dir).run(&["init", "-q", "--template="])?;
            std::fs::create_dir_all(dir.join(".git/info")).context("cannot create settings folder")?;
            let common = [
                "node_modules/",
                "target/",
                ".venv/",
                "venv/",
                "__pycache__/",
                ".next/",
                ".nuxt/",
                ".turbo/",
                ".cache/",
                ".gradle/",
                ".pytest_cache/",
                ".mypy_cache/",
                ".parcel-cache/",
                "Thumbs.db",
                ".DS_Store",
            ];
            std::fs::write(dir.join(".git/info/exclude"), common.join("\n") + "\n").context("cannot write ignore rules")?;
        }
        Ok(git)
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut c = crate::service::quiet(program());
        for (name, _) in std::env::vars_os() {
            let n = name.to_string_lossy().to_uppercase();
            if n.starts_with("GIT_") && !n.starts_with("GIT_CONFIG") && n != "GIT_EXEC_PATH" {
                c.env_remove(&name);
            }
        }
        c.current_dir(&self.work)
            .env("GIT_COMMITTER_NAME", "agentsend")
            .env("GIT_COMMITTER_EMAIL", "agentsend@localhost")
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("LC_ALL", "C");
        if let Some(dir) = &self.shadow {
            c.env("GIT_DIR", dir).env("GIT_WORK_TREE", &self.work);
        }
        c.arg("--no-optional-locks");
        for setting in [
            "core.hooksPath=/dev/null",
            "core.fsmonitor=false",
            "core.quotePath=false",
            "core.longPaths=true",
            "gc.auto=0",
            "maintenance.auto=false",
            "log.showSignature=false",
            "core.logAllRefUpdates=true",
        ] {
            c.args(["-c", setting]);
        }
        c.args(args).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
        c
    }

    fn exec(&self, mut c: Command, input: Option<&[u8]>, ok_codes: &[i32]) -> Result<Vec<u8>> {
        if input.is_some() {
            c.stdin(Stdio::piped());
        }
        let mut child = c.spawn().map_err(|e| match e.kind() {
            std::io::ErrorKind::NotFound if self.work.exists() => Error::new(Kind::Setup, "Git is not installed or not in PATH"),
            _ => Error::new(Kind::Internal, format!("cannot run Git: {e}")),
        })?;
        let stdin = child.stdin.take();
        let out = std::thread::scope(|s| {
            if let (Some(mut stdin), Some(data)) = (stdin, input) {
                s.spawn(move || stdin.write_all(data));
            }
            child.wait_with_output()
        })
        .context("cannot run Git")?;
        if out.status.code().is_some_and(|c| ok_codes.contains(&c)) {
            return Ok(out.stdout);
        }
        let what = c.get_args().skip(17).take(2).map(|a| a.to_string_lossy().into_owned()).collect::<Vec<_>>().join(" ");
        err(Kind::Internal, format!("git {what} failed: {}", String::from_utf8_lossy(&out.stderr).trim()))
    }

    pub fn run(&self, args: &[&str]) -> Result<String> {
        text(self.exec(self.command(args), None, &[0])?)
    }

    fn run_in(&self, args: &[&str], input: &str) -> Result<String> {
        text(self.exec(self.command(args), Some(input.as_bytes()), &[0])?)
    }

    pub fn ok(&self, args: &[&str]) -> bool {
        self.exec(self.command(args), None, &[0]).is_ok()
    }

    pub fn dir(&self) -> PathBuf {
        self.shadow.clone().unwrap_or_else(|| self.work.join(".git"))
    }

    pub fn settings(&self) -> Result<Settings> {
        let out = self.run(&["config", "--list", "--show-origin", "-z"])?;
        let home = PathBuf::from(std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE")).unwrap_or_default());
        let xdg = std::env::var_os("XDG_CONFIG_HOME").map_or_else(|| home.join(".config"), PathBuf::from).join("git");
        // Listed even if missing, so creating one is noticed.
        let mut files = vec![home.join(".gitconfig"), xdg.join("config"), xdg.join("ignore"), xdg.join("attributes")];
        let mut remotes = vec![];
        let mut parts = out.split('\0');
        while let (Some(origin), Some(setting)) = (parts.next(), parts.next()) {
            if let Some(f) = origin.strip_prefix("file:") {
                files.push(self.work.join(f));
            }
            let (key, value) = setting.split_once('\n').unwrap_or((setting, ""));
            if key == "core.excludesfile" || key == "core.attributesfile" {
                files.push(value.strip_prefix("~/").map_or_else(|| self.work.join(value), |v| home.join(v)));
            } else if let Some(name) = key.strip_prefix("remote.").and_then(|k| k.strip_suffix(".url"))
                && let Some(url) = clean_url(value)
                && !remotes.iter().any(|(n, _)| n == name)
            {
                remotes.push((name.to_string(), url));
            }
        }
        files.sort();
        files.dedup();
        Ok(Settings { files, remotes })
    }

    // ---- files ----

    pub fn look(&self) -> Result<Look> {
        let (status, index, refs) = std::thread::scope(|s| {
            let status = s.spawn(|| self.run(&STATUS));
            let plain = self.shadow.is_some();
            let index = s.spawn(move || if plain { Ok(String::new()) } else { self.run(&["ls-files", "-s", "-v", "-z"]) });
            let refs =
                if plain { Ok(String::new()) } else { self.run(&["for-each-ref", "--format=%(refname)%00%(objectname)%00%(symref)"]) };
            (status.join().expect("no panic"), index.join().expect("no panic"), refs)
        });
        let (status, index, refs) = (status?, index?, refs?);

        let Status { mut look, commit, branch, contentless } = self.read_status(&status)?;
        if self.shadow.is_some() {
            look.changes.clear();
            return Ok(look);
        }
        // Each line starts with a letter: H means nothing special.
        let mut plain = String::with_capacity(index.len());
        for line in index.split_inclusive('\0') {
            let (tag, rest) = line.split_at_checked(2).unwrap_or(("", line));
            if tag != "H " {
                look.unwatched.extend(rest.split_once('\t').map(|(_, p)| p.trim_end_matches('\0').to_string()));
            }
            plain.push_str(rest);
        }
        let index = plain;
        look.tracked = index_entries(&index).map(|(path, meta)| (path.to_string(), meta.starts_with("160000"))).collect();
        let head = match (branch, commit) {
            (Some(b), c) => Head::Branch(b, c),
            (None, Some(c)) => Head::Detached(c),
            (None, None) => return err(Kind::Source, "cannot tell which commit is checked out"),
        };
        let mut state = RepoState { head, refs: BTreeMap::new(), stash: vec![], index: String::new() };
        for line in refs.lines() {
            let mut p = line.split('\0');
            let (Some(name), Some(sha), Some(symbolic)) = (p.next(), p.next(), p.next()) else { continue };
            if name == "refs/stash" {
                state.stash = self.stash()?;
            } else if symbolic.is_empty() && !NOT_SYNCED.iter().any(|s| name.starts_with(s)) {
                state.refs.insert(name.into(), sha.into());
            }
        }
        state.index = index
            .split_inclusive('\0')
            .filter(|e| e.split_once('\t').is_some_and(|(_, p)| !contentless.contains(p.trim_end_matches('\0'))))
            .collect();
        look.state = Some(state);
        Ok(look)
    }

    fn read_status(&self, status: &str) -> Result<Status> {
        let mut look = Look::default();
        let (mut commit, mut branch) = (None, None);
        // `git add -N` entries have no content yet. They arrive as untracked files.
        let mut contentless = HashSet::new();
        for line in status.split('\0').filter(|l| l.len() > 2) {
            let rest = &line[2..];
            if line.starts_with(['?', '!']) && rest.get(..11).is_some_and(|p| p.eq_ignore_ascii_case(".agentsend/")) {
                continue;
            }
            match line.as_bytes()[0] {
                b'#' => {
                    if let Some(oid) = rest.strip_prefix("branch.oid ") {
                        commit = Some(oid).filter(|o| *o != "(initial)").map(String::from);
                    } else if let Some(name) = rest.strip_prefix("branch.head ") {
                        branch = Some(name).filter(|n| *n != "(detached)").map(|n| format!("refs/heads/{n}"));
                    }
                }
                b'1' => {
                    let mut p = rest.splitn(8, ' ');
                    let code = p.next().unwrap_or("").replace('.', " ");
                    let path = p.last().unwrap_or("").to_string();
                    if code == " A" {
                        contentless.insert(path.clone());
                    }
                    look.changes.push((code, path));
                }
                b'?' => {
                    look.changes.push(("??".into(), rest.into()));
                    look.others.push(rest.into());
                }
                b'!' => look.ignored.push(rest.into()),
                b'u' => return err(Kind::Busy, format!("{} has merge conflicts that are not resolved yet", self.work.display())),
                _ => {}
            }
        }
        Ok(Status { look, commit, branch, contentless })
    }

    /// Looks at a few paths only, given in any case.
    pub fn look_at(&self, paths: &HashSet<&str>) -> Result<Look> {
        let mut args = STATUS.to_vec();
        args.push("--");
        let exact: Vec<String> = paths.iter().map(|p| format!(":(top,literal,icase){p}")).collect();
        args.extend(exact.iter().map(String::as_str));
        let status = self.read_status(&self.run(&args)?)?;
        if !status.contentless.is_empty() {
            return err(Kind::Internal, "needs a full look");
        }
        let mut look = status.look;
        if self.shadow.is_some() {
            look.changes.clear();
        }
        Ok(look)
    }

    /// Which of these paths the ignore rules cover, whether or not they exist.
    pub fn ignored(&self, paths: &[String]) -> Result<HashSet<String>> {
        if paths.is_empty() {
            return Ok(HashSet::new());
        }
        let c = self.command(&["check-ignore", "--no-index", "-z", "--stdin"]);
        let out = text(self.exec(c, Some(paths.join("\0").as_bytes()), &[0, 1])?)?;
        Ok(out.split('\0').filter(|p| !p.is_empty()).map(String::from).collect())
    }

    // ---- state ----

    /// Refuses repos that v1 cannot handle safely.
    pub fn check_supported(&self, kind: Kind) -> Result<()> {
        let dir = self.dir();
        if dir.is_file() {
            return err(kind, "this is a linked worktree or submodule. Use the main repo folder");
        }
        if dir.join("shallow").exists() {
            return err(kind, "this is a shallow clone. Run `git fetch --unshallow` first");
        }
        for (file, what) in [
            ("MERGE_HEAD", "a merge"),
            ("rebase-merge", "a rebase"),
            ("rebase-apply", "a rebase"),
            ("CHERRY_PICK_HEAD", "a cherry-pick"),
            ("REVERT_HEAD", "a revert"),
            ("index.lock", "another Git command"),
        ] {
            if dir.join(file).exists() {
                return err(Kind::Busy, format!("{what} is in progress in {}", self.work.display()));
            }
        }
        Ok(())
    }

    pub fn format(&self) -> Result<String> {
        Ok(self.run(&["rev-parse", "--show-object-format"])?.trim().to_string())
    }

    /// Only valid if `refs/stash` exists.
    fn stash(&self) -> Result<Vec<(String, String)>> {
        Ok(self
            .run(&["log", "-g", "--format=%H%x00%gs", "refs/stash", "--"])?
            .lines()
            .filter_map(|l| l.split_once('\0'))
            .map(|(a, b)| (a.to_string(), b.to_string()))
            .collect())
    }

    pub fn state(&self) -> Result<RepoState> {
        self.look()?.state.ok_or_else(|| Error::new(Kind::Internal, "not a Git repo"))
    }

    /// The latest commits of the current branch: short ID and subject.
    pub fn recent(&self, count: usize) -> Result<Vec<String>> {
        Ok(self.run(&["log", "--format=%h %s", "-n", &count.to_string(), "HEAD", "--"])?.lines().map(String::from).collect())
    }

    /// First commits of the history, used to recognise the same repo.
    pub fn roots(&self) -> Result<Vec<String>> {
        // `--all` includes HEAD.
        let out = self.run(&["rev-list", "--max-parents=0", "--exclude=refs/agentsend/*", "--all"])?;
        Ok(out.lines().map(String::from).collect())
    }

    // ---- history ----

    /// The subset of these commits that exist here.
    pub fn known<'a>(&self, shas: impl IntoIterator<Item = &'a str>) -> Result<HashSet<String>> {
        let shas: Vec<&str> = shas.into_iter().collect();
        if let Some(found) = crate::gitfiles::exist(&self.dir().join("objects"), &shas) {
            return Ok(found);
        }
        let input: String = shas.iter().map(|s| format!("{s}\n")).collect();
        if input.is_empty() {
            return Ok(HashSet::new());
        }
        let out = self.run_in(&["cat-file", "--batch-check=%(objectname) %(objecttype)"], &input)?;
        Ok(out.lines().filter(|l| !l.ends_with(" missing")).filter_map(|l| l.split(' ').next().map(String::from)).collect())
    }

    /// True if everything in `old` is already part of `new`.
    pub fn contains(&self, new: &str, old: &str) -> bool {
        new == old
            || crate::gitfiles::is_recent_ancestor(&self.dir().join("objects"), old, new)
            || self.ok(&["merge-base", "--is-ancestor", old, new])
    }

    /// Commits on these refs that are not part of `known`.
    pub fn commits_missing(&self, refs: &[String], known: &HashSet<String>) -> Result<Vec<Lost>> {
        if refs.is_empty() {
            return Ok(vec![]);
        }
        let mut input: String = refs.iter().map(|r| format!("{r}\n")).collect();
        input.extend(known.iter().map(|k| format!("^{k}\n")));
        let out = self.run_in(&["log", "--source", "--format=%H%x00%S%x00%s", "--stdin"], &input)?;
        Ok(out
            .lines()
            .filter_map(|l| {
                let mut p = l.splitn(3, '\0');
                Some(Lost { id: p.next()?.into(), branch: short(p.next()?).into(), subject: p.next()?.into() })
            })
            .collect())
    }

    /// Every commit this PC still has through a ref, HEAD or the reflog.
    pub fn reachable(&self) -> Result<HashSet<String>> {
        Ok(self.run(&["rev-list", "--exclude=refs/agentsend/*", "--all", "--reflog"])?.lines().map(String::from).collect())
    }

    /// Objects that are staged but not committed.
    fn staged_blobs(&self, state: &RepoState, look: &Look) -> Result<Vec<String>> {
        if !look.has_staged() {
            return Ok(vec![]);
        }
        if state.head.commit().is_none() {
            return Ok(index_entries(&state.index)
                .filter(|(_, m)| !m.starts_with("160000"))
                .filter_map(|(_, m)| m.split(' ').nth(1).map(String::from))
                .collect());
        }
        let out = self.run(&["diff-index", "--cached", "--no-renames", "-z", "HEAD", "--"])?;
        Ok(out
            .split('\0')
            .filter_map(|l| l.strip_prefix(':'))
            .filter_map(|l| {
                let p: Vec<&str> = l.split(' ').collect();
                (p.len() >= 5 && p[1] != "160000" && p[3].bytes().any(|b| b != b'0')).then(|| p[3].to_string())
            })
            .collect())
    }

    /// What `state` needs that `theirs` does not cover, as input for Git.
    pub fn wanted(&self, state: &RepoState, look: &Look, theirs: &[String]) -> Result<String> {
        let mut input: String = state.tips().iter().map(|s| format!("{s}\n")).collect();
        input.extend(self.staged_blobs(state, look)?.iter().map(|s| format!("{s}\n")));
        let common = self.known(theirs.iter().map(String::as_str))?;
        input.extend(common.iter().map(|s| format!("^{s}\n")));
        Ok(input)
    }

    /// IDs of all objects in `wanted`.
    pub fn objects(&self, wanted: &str) -> Result<Vec<String>> {
        let out = self.run_in(&["rev-list", "--objects", "--no-object-names", "--stdin"], wanted)?;
        Ok(out.lines().map(String::from).collect())
    }

    /// Fails unless every object that `wanted` needs is here.
    pub fn check_complete(&self, wanted: &str) -> Result<()> {
        self.run_in(&["rev-list", "--objects", "--quiet", "--stdin"], wanted)
            .map(|_| ())
            .map_err(|e| Error::new(Kind::Checksum, format!("the history is incomplete: {}", e.message)))
    }

    /// Starts writing a pack of object IDs, or of all that `wanted` needs.
    pub fn pack(&self, input: String, wanted: bool) -> Result<std::process::Child> {
        let mut args = vec!["pack-objects", "--stdout", "--delta-base-offset", "-q"];
        if wanted {
            args.extend(["--revs", "--thin"]);
        }
        let mut c = self.command(&args);
        c.stdin(Stdio::piped()).stderr(Stdio::null());
        let mut child = c.spawn().context("cannot run Git")?;
        let mut stdin = child.stdin.take().expect("piped");
        std::thread::spawn(move || stdin.write_all(input.as_bytes()));
        Ok(child)
    }

    /// Starts adding a pack to this repo. Git verifies every object.
    pub fn unpack(&self) -> Result<std::process::Child> {
        let mut c = self.command(&["index-pack", "--stdin", "--fix-thin"]);
        c.stdin(Stdio::piped()).stdout(Stdio::null());
        c.spawn().context("cannot run Git")
    }

    // ---- changes ----

    pub fn init(&self, format: &str) -> Result<()> {
        if !matches!(format, "sha1" | "sha256") {
            return err(Kind::Rejected, "unknown Git object format");
        }
        self.run(&["init", "-q", "--template=", &format!("--object-format={format}")]).map(|_| ())
    }

    pub fn add_remote(&self, name: &str, url: &str) -> Result<()> {
        let name_ok = !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || "-_".contains(c)) && !name.starts_with('-');
        if name_ok && clean_url(url).as_deref() == Some(url) {
            self.run(&["remote", "add", name, url])?;
        }
        Ok(())
    }

    /// Branches checked out in other worktrees of this repo.
    pub fn other_worktree_branches(&self) -> Result<Vec<String>> {
        if !self.dir().join("worktrees").exists() {
            return Ok(vec![]);
        }
        Ok(self
            .run(&["worktree", "list", "--porcelain"])?
            .split("\n\n")
            .skip(1)
            .flat_map(str::lines)
            .filter_map(|l| l.strip_prefix("branch ").map(String::from))
            .collect())
    }

    /// Moves refs from `before` to `after`. Fails if one changed in between.
    /// `first` is added to the first group of changes.
    pub fn set_refs(&self, first: &str, before: &BTreeMap<String, String>, after: &BTreeMap<String, String>) -> Result<()> {
        // Deleting first makes room, for example when `a` becomes `a/b`.
        let gone: String = before.iter().filter(|(n, _)| !after.contains_key(*n)).map(|(n, old)| format!("delete {n}\0{old}\0")).collect();
        let set: String = after
            .iter()
            .filter(|(n, new)| before.get(*n) != Some(new))
            .map(|(n, new)| {
                let zero = "0".repeat(new.len());
                format!("update {n}\0{new}\0{}\0", before.get(n).unwrap_or(&zero))
            })
            .collect();
        let steps = if gone.is_empty() { [format!("{first}{set}"), gone] } else { [format!("{first}{gone}"), set] };
        for input in steps {
            if !input.is_empty() {
                self.run_in(&["update-ref", "--no-deref", "-z", "--stdin"], &input)?;
            }
        }
        Ok(())
    }

    pub fn set_head(&self, head: &Head) -> Result<()> {
        match head {
            Head::Branch(b, _) => self.run(&["symbolic-ref", "HEAD", b]),
            Head::Detached(c) => self.run(&["update-ref", "--no-deref", "HEAD", c]),
        }
        .map(|_| ())
    }

    pub fn set_stash(&self, list: &[(String, String)]) -> Result<()> {
        self.run(&["stash", "clear"])?;
        for (sha, message) in list.iter().rev() {
            self.run(&["stash", "store", "-m", message, sha])?;
        }
        Ok(())
    }

    /// Writes a new index into `file`, which must be in the `.git` folder.
    /// `known` has details of files whose content matches their entry.
    pub fn write_index(&self, listing: &str, known: &HashMap<String, Item>, file: &Path) -> Result<()> {
        let _ = std::fs::remove_file(file);
        let with = |args: &[&str]| {
            let mut c = self.command(args);
            c.env("GIT_INDEX_FILE", file);
            c
        };
        let entries = index_entries(listing).count();
        if index_entries(listing).all(|(_, m)| m.split(' ').nth(1).is_some_and(|id| id.len() == 40)) {
            crate::gitfiles::write_index(listing, |p| known.get(p).copied(), file)?;
            if known.len() == entries {
                return Ok(());
            }
        } else {
            self.exec(with(&["read-tree", "--empty"]), None, &[0])?;
            self.exec(with(&["update-index", "-z", "--index-info"]), Some(listing.as_bytes()), &[0])?;
        }
        // Records file times, so the next `git status` is fast.
        self.exec(with(&["update-index", "-q", "--refresh"]), None, &[0, 1]).map(|_| ())
    }

    /// Changes for `set_refs` that keep commits and staged content safe from `git gc`.
    pub fn pins(&self, id: &str, state: &RepoState, staged: bool, scratch: &Path) -> Result<String> {
        let mut tree = String::new();
        // Without staged changes, the current commit already covers every file.
        if staged && !state.index.is_empty() {
            std::fs::copy(self.dir().join("index"), scratch).context("cannot copy staged files")?;
            let mut c = self.command(&["write-tree"]);
            c.env("GIT_INDEX_FILE", scratch);
            tree = text(self.exec(c, None, &[0])?)?;
            let _ = std::fs::remove_file(scratch);
        }
        Ok(state
            .tips()
            .into_iter()
            .chain(Some(tree.trim()).filter(|t| !t.is_empty()))
            .enumerate()
            .map(|(n, sha)| format!("update {BACKUP_REFS}{id}/{n}\0{sha}\0\0"))
            .collect())
    }

    pub fn unpin(&self, id: &str) -> Result<()> {
        let list = self.run(&["for-each-ref", "--format=%(refname)", &format!("{BACKUP_REFS}{id}/")])?;
        let input: String = list.lines().map(|n| format!("delete {n}\0\0")).collect();
        if !input.is_empty() {
            self.run_in(&["update-ref", "-z", "--stdin"], &input)?;
        }
        Ok(())
    }
}

/// Keeps only ordinary network addresses and drops any user name or password.
fn clean_url(url: &str) -> Option<String> {
    if url.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return None;
    }
    for scheme in ["https://", "http://"] {
        if let Some(rest) = url.strip_prefix(scheme) {
            let (host, path) = rest.split_once('/').unwrap_or((rest, ""));
            let host = host.rsplit('@').next()?;
            let path = path.split(['?', '#']).next()?;
            return Some(format!("{scheme}{host}/{path}"));
        }
    }
    let ssh = url.strip_prefix("ssh://").unwrap_or(url);
    (ssh.starts_with("git@") && !ssh.contains("::")).then(|| url.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remote_addresses_lose_passwords() {
        assert_eq!(clean_url("https://me:token@host.com/a.git").unwrap(), "https://host.com/a.git");
        assert_eq!(clean_url("git@host.com:a/b.git").unwrap(), "git@host.com:a/b.git");
        for bad in ["ext::sh -c x", "C:/repo", "--upload-pack=x", "file:///x", "git@h::x"] {
            assert_eq!(clean_url(bad), None, "{bad}");
        }
    }
}
