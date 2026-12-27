//! Does unpredictable things on two PCs and checks after every sync that no work is lost.
//!
//! To repeat a failure or search longer:
//! `AGENTSEND_TEST_SEED=<n>`, `AGENTSEND_TEST_RUNS=<n>`, `AGENTSEND_TEST_STEPS=<n>`.

mod common;
use common::*;
use serde_json::Value;
use std::collections::{BTreeMap, HashSet};
use std::process::Command;

struct Dice(u64);

impl Dice {
    fn roll(&mut self, sides: u64) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        (z ^ (z >> 31)) % sides
    }

    fn pick<'a, T: ?Sized>(&mut self, from: &[&'a T]) -> &'a T {
        from[self.roll(from.len() as u64) as usize]
    }
}

type Contents = BTreeMap<String, Vec<u8>>;

const P: &str = "app";
const NAMES: [&str; 12] =
    ["a.txt", "b.txt", "c.txt", "d.txt", "src/a.rs", "src/b.rs", "src/deep/c.rs", "Docs/Read me.md", "x", "x/y.txt", "ünï.txt", "e.log"];
const SECRET: &str = ".env.test";

struct World {
    dice: Dice,
    pcs: [Pc; 2],
    repo: bool,
    /// Every content each PC ever had.
    seen: [HashSet<Vec<u8>>; 2],
    counter: u64,
    log: Vec<String>,
}

fn contents(pc: &Pc) -> Contents {
    if pc.has(P) { files(&pc.at(P)).into_iter().map(|(k, (_, d))| (k, d)).collect() } else { Contents::new() }
}

/// What a plain folder's ignore rules say about a path.
fn covered(all: &Contents, path: &str) -> bool {
    let rules = all.get(".gitignore").map(|d| String::from_utf8_lossy(d).into_owned()).unwrap_or_default();
    rules.lines().any(|r| match r.strip_prefix('*') {
        Some(end) => path.ends_with(end),
        None => path == r || (r.ends_with('/') && path.starts_with(r)),
    })
}

/// Runs Git where failing is fine, such as a merge with conflicts.
fn try_git(pc: &Pc, args: &[&str]) -> (bool, String) {
    if !pc.has(P) {
        return (false, String::new());
    }
    let out = Command::new("git")
        .args(["-c", "user.name=Test", "-c", "user.email=test@example.com", "-c", "core.quotePath=false"])
        .args(args)
        .current_dir(pc.at(P))
        .env("GIT_CONFIG_GLOBAL", "NUL")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .output()
        .unwrap();
    (out.status.success(), String::from_utf8_lossy(&out.stdout).into_owned())
}

impl World {
    fn new(seed: u64) -> World {
        let (a, b) = two();
        let mut w =
            World { dice: Dice(seed), pcs: [a, b], repo: !seed.is_multiple_of(4), seen: Default::default(), counter: 0, log: vec![] };
        w.pcs[0].write("app/.gitignore", "*.log\nbuild/\n");
        w.pcs[0].write("app/a.txt", "start");
        if w.repo {
            w.pcs[0].git(P, &["init", "-q", "-b", "main"]);
            w.pcs[0].git(P, &["add", "."]);
            w.pcs[0].git(P, &["commit", "-q", "-m", "start"]);
        }
        w.note();
        w
    }

    fn note(&mut self) {
        for i in 0..2 {
            self.seen[i].extend(contents(&self.pcs[i]).into_values());
        }
    }

    fn text(&mut self) -> String {
        self.counter += 1;
        let size = self.dice.roll(60) as usize;
        format!("version {}\n{}\n", self.counter, "line\n".repeat(size))
    }

    fn log(&mut self, i: usize, what: String) {
        let line = format!("{} {what}", self.pcs[i].name);
        self.log.push(line);
    }

    fn edit(&mut self, i: usize) {
        let name = self.dice.pick(&NAMES.map(|n| n));
        let path = format!("{P}/{name}");
        let existing: Vec<String> = contents(&self.pcs[i]).into_keys().collect();
        match self.dice.roll(12) {
            0..=5 => {
                let text = self.text();
                let at = self.pcs[i].at(&path);
                // Turns a file into a folder, or a folder into a file.
                for dir in at.ancestors().skip(1).take_while(|d| d.ends_with("x")) {
                    if dir.is_file() {
                        std::fs::remove_file(dir).unwrap();
                    }
                }
                if at.is_dir() {
                    std::fs::remove_dir_all(&at).unwrap();
                }
                self.log(i, format!("writes {name}: {:?}", text.lines().next().unwrap()));
                self.pcs[i].write(&path, text);
            }
            6..=7 if !existing.is_empty() => {
                let gone = existing[self.dice.roll(existing.len() as u64) as usize].clone();
                self.log(i, format!("deletes {gone}"));
                std::fs::remove_file(self.pcs[i].at(&format!("{P}/{gone}"))).unwrap();
            }
            8 if !existing.is_empty() => {
                let from = existing[self.dice.roll(existing.len() as u64) as usize].clone();
                self.counter += 1;
                let to = format!("moved{}.txt", self.counter % 5);
                self.log(i, format!("renames {from} to {to}"));
                std::fs::rename(self.pcs[i].at(&format!("{P}/{from}")), self.pcs[i].at(&format!("{P}/{to}"))).unwrap();
            }
            9 => {
                let text = self.text();
                let name = self.dice.pick(&["build/out.bin", SECRET, "e.log"]);
                self.log(i, format!("writes protected {name}"));
                self.pcs[i].write(&format!("{P}/{name}"), text);
            }
            10 => {
                let rules = self.dice.pick(&["*.log\nbuild/\n", "*.log\nbuild/\nb.txt\n", "build/\n", "*.log\nbuild/\nsrc/deep/\n"]);
                self.log(i, format!("sets ignore rules {rules:?}"));
                self.pcs[i].write(&format!("{P}/.gitignore"), rules);
            }
            _ => {
                let text = "x\n".repeat(700_000) + &self.text();
                self.log(i, "writes big.dat".into());
                self.pcs[i].write(&format!("{P}/big.dat"), text);
            }
        }
    }

    fn git(&mut self, i: usize) {
        self.counter += 1;
        let branch = self.dice.pick(&["main", "idea", "fix/one"]).to_string();
        let message = format!("commit {}", self.counter);
        let name = self.dice.pick(&NAMES.map(|n| n));
        let args: Vec<&str> = match self.dice.roll(17) {
            0..=3 => vec!["commit", "-q", "-a", "-m", &message],
            4..=5 => vec!["add", "-A"],
            6 => vec!["add", "--", name],
            7 => vec!["commit", "-q", "-m", &message],
            8..=9 => vec!["checkout", "-q", &branch],
            10 => vec!["checkout", "-q", "-b", &branch],
            11 => vec!["stash", "push", "-q", "-u"],
            12 => vec!["stash", "pop", "-q"],
            13 => vec!["merge", "-q", "--no-edit", &branch],
            14 => vec!["tag", "-f", "v1"],
            15 => vec!["reset", "-q", "--hard", "HEAD~1"],
            _ => vec!["checkout", "-q", "--detach"],
        };
        let (ok, _) = try_git(&self.pcs[i], &args);
        self.log(i, format!("git {}{}", args.join(" "), if ok { "" } else { " (failed)" }));
        let unfinished = !try_git(&self.pcs[i], &["ls-files", "-u"]).1.is_empty();
        if unfinished && self.dice.roll(3) > 0 {
            let text = self.text();
            self.log(i, "settles the conflict".into());
            if !try_git(&self.pcs[i], &["merge", "--abort"]).0 {
                self.pcs[i].write(&format!("{P}/a.txt"), text);
                try_git(&self.pcs[i], &["reset", "-q", "--hard"]);
            }
        }
    }

    /// Files that must neither leave nor change on this PC.
    fn protected(&self, i: usize) -> HashSet<String> {
        let all = contents(&self.pcs[i]);
        if !self.repo {
            return all.keys().filter(|k| *k == SECRET || covered(&all, k)).cloned().collect();
        }
        let ignored = try_git(&self.pcs[i], &["ls-files", "-o", "-i", "--exclude-standard", "-z"]).1;
        let tracked = try_git(&self.pcs[i], &["ls-files", "-z"]).1;
        let secret = [SECRET.to_string()].into_iter().filter(|s| all.contains_key(s) && !tracked.split('\0').any(|t| t == s));
        ignored.split('\0').filter(|s| !s.is_empty()).map(String::from).chain(secret).collect()
    }

    fn state(&self, i: usize) -> (Contents, Vec<String>) {
        let git = if self.repo && self.pcs[i].at("app/.git").exists() { self.pcs[i].snapshot(P) } else { vec![] };
        (contents(&self.pcs[i]), git)
    }

    fn fail(&self, seed: u64, why: String, v: &Value) -> ! {
        panic!("seed {seed}: {why}\n{v}\n--- steps\n{}", self.log.join("\n"))
    }

    fn sync(&mut self, seed: u64, i: usize) {
        let j = 1 - i;
        if !self.pcs[i].has(P) {
            return;
        }
        let overwrite = self.dice.roll(4) == 0;
        let extra: &[&str] = if overwrite { &["--overwrite"] } else { &[] };
        let before = [self.state(0), self.state(1)];
        let protected = [self.protected(0), self.protected(1)];
        let old_commits = if self.repo && self.pcs[j].has("app/.git") {
            try_git(&self.pcs[j], &["for-each-ref", "--format=%(objectname)", "refs/heads", "refs/tags", "refs/stash"]).1
        } else {
            String::new()
        };

        let mut planned = None;
        if self.dice.roll(3) == 0 {
            let dry = self.pcs[i].sync(P, &self.pcs[j], &[extra, &["--dry-run", "--full"]].concat());
            if [self.state(0), self.state(1)] != before {
                self.fail(seed, "a dry run changed something".into(), &dry.json);
            }
            planned = Some(dry);
        }
        let ran = self.pcs[i].sync(P, &self.pcs[j], &[extra, &["--full"]].concat());
        let v = &ran.json;
        self.log(i, format!("syncs {extra:?}: {} {} {}", ran.code, v["counts"], v["message"].as_str().unwrap_or("")));
        let after = [self.state(0), self.state(1)];
        if after[i] != before[i] {
            self.fail(seed, format!("the sync changed the sending PC: {:?} {:?}", before[i].1, after[i].1), v);
        }
        if !matches!(ran.code, 0 | 20) {
            // Never synced yet, or a merge is in progress.
            let allowed = matches!(ran.code, 9 | 12);
            if !allowed || after[j] != before[j] {
                self.fail(seed, format!("unexpected failure {} {}", ran.code, ran.stderr), v);
            }
            return;
        }
        if let Some(dry) = planned {
            for key in [
                "added",
                "changed",
                "deleted",
                "conflicts",
                "changed_there",
                "only_there",
                "deleted_there",
                "held_back",
                "blocked",
                "git",
                "at_risk",
            ] {
                if dry.json[key] != v[key] {
                    self.fail(seed, format!("the dry run said otherwise about {key}: {}", dry.json), v);
                }
            }
        }

        let (ours, old, new) = (&before[i].0, &before[j].0, &after[j].0);
        for p in &protected[j] {
            if new.get(p) != old.get(p) {
                self.fail(seed, format!("protected {p} changed"), v);
            }
        }
        for p in &protected[i] {
            if new.get(p) != old.get(p) && new.get(p) == ours.get(p) {
                self.fail(seed, format!("protected {p} was sent"), v);
            }
        }
        let mentioned = |key: &str, field: &str| -> HashSet<String> {
            let of = |x: &Value| x.as_str().or(x[field].as_str()).unwrap_or("").to_string();
            v[key].as_array().into_iter().flatten().map(of).collect()
        };
        let mut explained = mentioned("blocked", "path");
        explained.extend(mentioned("skipped", "path"));
        if !overwrite {
            for key in ["conflicts", "changed_there", "deleted_there", "held_back"] {
                explained.extend(mentioned(key, "path"));
            }
        }
        for (p, d) in ours.iter().filter(|(p, _)| !protected[i].contains(*p)) {
            if new.get(p) != Some(d) && !explained.contains(p) {
                self.fail(seed, format!("{p} did not arrive and was not mentioned"), v);
            }
        }
        if overwrite {
            for p in new.keys().filter(|p| !ours.contains_key(*p) && !protected[j].contains(*p)) {
                // Ignored by the sending PC's rules.
                let ignored = if self.repo { try_git(&self.pcs[i], &["check-ignore", "-q", "--", p]).0 } else { covered(ours, p) };
                if !ignored && !explained.contains(p) && p != SECRET {
                    self.fail(seed, format!("{p} is still there after a mirror"), v);
                }
            }
            if self.repo && explained.is_empty() {
                let (a, b) = (&before[i].1, &after[j].1);
                if (&a[0], &a[2], &a[3]) != (&b[0], &b[2], &b[3]) {
                    self.fail(seed, format!("the mirrored repo differs:\n{a:#?}\n{b:#?}"), v);
                }
            }
        } else {
            for (p, d) in old {
                if new.get(p) == Some(d) || self.seen[i].contains(d) {
                    continue;
                }
                let id = if self.repo { git_id(&self.pcs[i], d) } else { None };
                if !id.is_some_and(|id| try_git(&self.pcs[i], &["cat-file", "-e", &id]).0) {
                    self.fail(seed, format!("their work in {p} was replaced, although {} never had it", self.pcs[i].name), v);
                }
            }
            for id in old_commits.lines() {
                if try_git(&self.pcs[j], &["for-each-ref", "--contains", id, "refs/heads", "refs/tags", "refs/stash"]).1.is_empty()
                    && !try_git(&self.pcs[j], &["log", "-g", "--format=%H", "refs/stash"]).1.contains(id)
                {
                    self.fail(seed, format!("commit {id} is no longer reachable"), v);
                }
            }
        }
        if self.repo {
            let (ok, text) = try_git(&self.pcs[j], &["fsck", "--connectivity-only", "--no-dangling"]);
            if !ok {
                self.fail(seed, format!("the repo is damaged: {text}"), v);
            }
        }

        let changed = !v["changed"].as_array().unwrap().is_empty() || !v["deleted"].as_array().unwrap().is_empty();
        let backup = v["backup_id"].as_str();
        if changed && backup.is_none() {
            self.fail(seed, "there is no backup".into(), v);
        }
        if let Some(id) = backup.filter(|_| self.dice.roll(3) == 0) {
            let r = self.pcs[j].run_in(&self.pcs[j].at(P), &["restore", id]);
            self.log(j, format!("restores {id}: {}", r.code));
            let now = self.state(j);
            if r.code != 0 || now != before[j] {
                let files = now.0.keys().chain(before[j].0.keys()).filter(|k| now.0.get(*k) != before[j].0.get(*k)).collect::<Vec<_>>();
                self.fail(seed, format!("restore differs: {files:?}\n{:#?}\n{:#?}", before[j].1, now.1), &r.json);
            }
        }
    }
}

fn git_id(pc: &Pc, data: &[u8]) -> Option<String> {
    let file = pc.dir.path().join("content");
    std::fs::write(&file, data).unwrap();
    let (ok, id) = try_git(pc, &["hash-object", "--no-filters", "--", file.to_str().unwrap()]);
    ok.then(|| id.trim().to_string())
}

fn run(seed: u64, steps: u64) {
    let mut w = World::new(seed);
    for _ in 0..steps {
        let i = w.dice.roll(2) as usize;
        let there = w.pcs[i].has(P);
        match w.dice.roll(10) {
            0..=3 if there => w.edit(i),
            4..=5 if there && w.repo => w.git(i),
            6 if there => w.edit(i),
            _ => w.sync(seed, i),
        }
        w.note();
    }
}

#[test]
fn random_work_is_never_lost() {
    let number = |name: &str, or: u64| std::env::var(name).ok().and_then(|v| v.parse().ok()).unwrap_or(or);
    let first = number("AGENTSEND_TEST_SEED", 1);
    let (runs, steps) = (number("AGENTSEND_TEST_RUNS", 4), number("AGENTSEND_TEST_STEPS", 40));
    std::thread::scope(|s| {
        for seed in first..first + runs {
            s.spawn(move || run(seed, steps));
        }
    });
}
