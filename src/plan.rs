//! The sync rules, as functions without side effects.
//!
//! "Ours" is the PC that runs `sync`. "Theirs" is the PC that receives.

use crate::git::{Head, RepoState};
use crate::paths;
use crate::proto::{Conflict, GitReport};
use crate::scan::{FileEntry, Hash};
use std::collections::{BTreeMap, HashSet};

pub type Files = BTreeMap<String, FileEntry>;

/// How our commit relates to theirs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Relation {
    Same,
    OursNewer,
    TheirsNewer,
    Diverged,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Op {
    Add(FileEntry),
    Replace(FileEntry, FileEntry),
    Delete(FileEntry),
}

impl Op {
    pub fn path(&self) -> &str {
        match self {
            Op::Add(f) | Op::Replace(f, _) | Op::Delete(f) => &f.path,
        }
    }

    /// The content this operation writes, if any.
    pub fn incoming(&self) -> Option<&FileEntry> {
        match self {
            Op::Add(f) | Op::Replace(_, f) => Some(f),
            Op::Delete(_) => None,
        }
    }
}

#[derive(Debug, Default)]
pub struct FilePlan {
    pub ops: Vec<Op>,
    pub conflicts: Vec<Conflict>,
    /// Changed only there.
    pub changed_there: Vec<String>,
    /// Exist only there.
    pub only_there: Vec<String>,
    /// Unchanged here since the last sync, and deleted there.
    pub deleted_there: Vec<String>,
}

pub struct FileRules<'a> {
    pub overwrite: bool,
    /// Relation between the checked-out commits, if both sides have one.
    pub head: Option<Relation>,
    pub base: &'a BTreeMap<String, Hash>,
    /// Tracked files that were deleted there, but not in a commit.
    pub deleted: &'a HashSet<String>,
    pub our_name: &'a str,
}

pub fn files(ours: &Files, theirs: &Files, rules: &FileRules) -> FilePlan {
    let mut plan = FilePlan::default();
    for (key, f) in ours {
        let Some(g) = theirs.get(key) else {
            // A tracked file can also be missing because they are on another branch.
            let unchanged = rules.base.get(key) == Some(&f.hash);
            let deleted = if f.tracked {
                (unchanged && rules.deleted.contains(key)) || (f.clean && rules.head == Some(Relation::TheirsNewer))
            } else {
                unchanged
            };
            if deleted && !rules.overwrite {
                plan.deleted_there.push(f.path.clone());
            } else {
                plan.ops.push(Op::Add(f.clone()));
            }
            continue;
        };
        if f.hash == g.hash {
            continue;
        }
        let replace = Op::Replace(g.clone(), FileEntry { path: g.path.clone(), ..f.clone() });
        if rules.overwrite {
            plan.ops.push(replace);
            continue;
        }
        let ours_newer = matches!(rules.head, Some(Relation::Same | Relation::OursNewer));
        let theirs_newer = matches!(rules.head, Some(Relation::Same | Relation::TheirsNewer));
        let base = rules.base.get(key);
        if f.unresolved {
            conflict(&mut plan, f, theirs, rules.our_name);
        } else if (ours_newer && g.clean) || (base == Some(&g.hash) && !(theirs_newer && f.clean)) {
            plan.ops.push(replace);
        } else if (theirs_newer && f.clean) || base == Some(&f.hash) {
            plan.changed_there.push(g.path.clone());
        } else {
            conflict(&mut plan, f, theirs, rules.our_name);
        }
    }
    for (key, g) in theirs {
        if !ours.contains_key(key) {
            if rules.overwrite {
                plan.ops.push(Op::Delete(g.clone()));
            } else {
                plan.only_there.push(g.path.clone());
            }
        }
    }
    plan
}

/// Files whose names differ only in upper and lower case, as theirs and ours.
///
/// Without Git there is no telling which name is newer, so only a mirror
/// changes it. In a repo, theirs follows ours together with the staged files.
pub fn renames(ours: &Files, theirs: &Files, overwrite: bool, follows_index: bool) -> Vec<(String, String)> {
    let both = ours.iter().filter_map(|(k, f)| Some((theirs.get(k)?, f)));
    both.filter(|(g, f)| g.path != f.path && (overwrite || (follows_index && f.tracked)))
        .map(|(g, f)| (g.path.clone(), f.path.clone()))
        .collect()
}

fn conflict(plan: &mut FilePlan, f: &FileEntry, theirs: &Files, our_name: &str) {
    for n in 1.. {
        let copy = paths::conflict_name(&f.path, our_name, n);
        match theirs.get(&paths::key(&copy)) {
            Some(g) if g.hash != f.hash => continue,
            found => {
                if found.is_none() {
                    plan.ops.push(Op::Add(FileEntry { path: copy.clone(), ..f.clone() }));
                }
                plan.conflicts.push(Conflict { path: f.path.clone(), copy });
                return;
            }
        }
    }
}

/// Content both PCs have after the sync, which becomes the next "last" state.
pub fn agreed(
    ours: &Files,
    after: &BTreeMap<String, Hash>,
    old: &BTreeMap<String, Hash>,
    conflicts: &[Conflict],
) -> BTreeMap<String, Hash> {
    let mut base = BTreeMap::new();
    for key in ours.keys().chain(after.keys()) {
        if let Some(f) = ours.get(key).filter(|f| after.get(key) == Some(&f.hash)) {
            base.insert(key.clone(), f.hash);
        } else if let Some(h) = old.get(key) {
            base.insert(key.clone(), *h);
        }
    }
    // They now have our version beside theirs, so only a new change is a new conflict.
    // If we have not merged theirs yet, the older record is still the right one.
    for c in conflicts {
        let key = paths::key(&c.path);
        if let Some(f) = ours.get(&key).filter(|f| !f.unresolved) {
            base.insert(key, f.hash);
        }
    }
    base
}

pub struct GitPlan {
    pub target: RepoState,
    pub report: GitReport,
    /// The current branches diverged, so their files must stay as they are.
    pub leave_files: bool,
}

/// Decides what their repo looks like after the sync.
pub fn repo(
    ours: &RepoState,
    theirs: &RepoState,
    overwrite: bool,
    their_index_staged: bool,
    our_name: &str,
    relation: &dyn Fn(&str, &str) -> Relation,
) -> GitPlan {
    let mut report = GitReport::default();
    if overwrite {
        for (name, sha) in &ours.refs {
            match theirs.refs.get(name) {
                None => report.added.push(crate::git::short(name).into()),
                Some(old) if old != sha => report.updated.push(crate::git::short(name).into()),
                _ => {}
            }
        }
        report.removed = theirs.refs.keys().filter(|n| !ours.refs.contains_key(*n)).map(|n| crate::git::short(n).into()).collect();
        report.stashes_added = ours.stash.iter().filter(|s| !theirs.stash.contains(s)).count();
        report.stashes_removed = theirs.stash.iter().filter(|s| !ours.stash.contains(s)).count();
        report.head = ours.head.label();
        return GitPlan { target: ours.clone(), report, leave_files: false };
    }

    let mut target = theirs.clone();
    let head = match (ours.head.commit(), theirs.head.commit()) {
        (Some(a), Some(b)) => relation(a, b),
        (_, None) => Relation::OursNewer,
        (None, Some(_)) => Relation::TheirsNewer,
    };
    let follow = matches!(head, Relation::Same | Relation::OursNewer);
    let their_branch = match &theirs.head {
        Head::Branch(b, _) => Some(b.as_str()),
        Head::Detached(_) => None,
    };
    let aside_prefix = "refs/heads/agentsend/";
    for (name, sha) in &ours.refs {
        if name.starts_with(aside_prefix) {
            continue;
        }
        let shown = crate::git::short(name).to_string();
        let old = theirs.refs.get(name);
        let rel = match old {
            None => {
                target.refs.insert(name.clone(), sha.clone());
                if name.starts_with("refs/heads/") || name.starts_with("refs/tags/") {
                    report.added.push(shown);
                }
                continue;
            }
            Some(old) if old == sha => continue,
            Some(old) => relation(sha, old),
        };
        if let Some(branch) = name.strip_prefix("refs/heads/") {
            // A checked-out branch can only move together with its files.
            let movable = follow || their_branch != Some(name);
            match rel {
                Relation::OursNewer if movable => {
                    target.refs.insert(name.clone(), sha.clone());
                    report.updated.push(shown);
                }
                Relation::OursNewer | Relation::Diverged => {
                    let aside = format!("{aside_prefix}{our_name}/{branch}");
                    report.diverged.push(Conflict { path: shown, copy: crate::git::short(&aside).into() });
                    target.refs.insert(aside, sha.clone());
                }
                _ => report.newer_there.push(shown),
            }
        } else if name.starts_with("refs/tags/") {
            report.different_tags.push(shown);
        } else if rel == Relation::OursNewer {
            target.refs.insert(name.clone(), sha.clone());
        }
    }
    let missing: Vec<_> = ours.stash.iter().filter(|(sha, _)| !theirs.stash.iter().any(|(t, _)| t == sha)).cloned().collect();
    report.stashes_added = missing.len();
    target.stash.splice(0..0, missing);
    if follow {
        target.head = ours.head.clone();
        if head == Relation::Same && their_index_staged {
            report.staged_kept = theirs.index != ours.index;
        } else {
            target.index = ours.index.clone();
        }
    }
    report.head = target.head.label();
    GitPlan { target, report, leave_files: head == Relation::Diverged }
}

pub fn head_relation(ours: &RepoState, theirs: &RepoState, relation: &dyn Fn(&str, &str) -> Relation) -> Option<Relation> {
    Some(relation(ours.head.commit()?, theirs.head.commit()?))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn f(path: &str, content: u8, clean: bool) -> FileEntry {
        FileEntry { path: path.into(), size: 1, mtime: (0, 0), hash: [content; 32], tracked: clean, clean, unresolved: false }
    }

    fn set(list: &[FileEntry]) -> Files {
        list.iter().map(|x| (paths::key(&x.path), x.clone())).collect()
    }

    fn run(ours: &[FileEntry], theirs: &[FileEntry], base: &[(&str, u8)], head: Option<Relation>, overwrite: bool) -> FilePlan {
        let base = base.iter().map(|(p, c)| (p.to_string(), [*c; 32])).collect();
        files(&set(ours), &set(theirs), &FileRules { overwrite, head, base: &base, deleted: &HashSet::new(), our_name: "pc" })
    }

    #[test]
    fn adds_missing_and_keeps_extra() {
        let p = run(&[f("a", 1, false)], &[f("b", 2, false)], &[], None, false);
        assert!(matches!(&p.ops[..], [Op::Add(x)] if x.path == "a"));
        assert_eq!(p.only_there, ["b"]);
    }

    #[test]
    fn deleted_files_only_return_when_they_changed() {
        let p = run(&[f("a", 1, false)], &[], &[("a", 1)], None, false);
        assert!(p.ops.is_empty());
        assert_eq!(p.deleted_there, ["a"]);
        assert_eq!(run(&[f("a", 2, false)], &[], &[("a", 1)], None, false).ops.len(), 1);
        assert_eq!(run(&[f("a", 1, false)], &[], &[("a", 1)], None, true).ops.len(), 1);
        // Tracked: their newer commit removed it, or they are on another branch.
        assert!(run(&[f("a", 1, true)], &[], &[], Some(Relation::TheirsNewer), false).ops.is_empty());
        assert_eq!(run(&[f("a", 1, true)], &[], &[("a", 1)], Some(Relation::OursNewer), false).ops.len(), 1);
    }

    #[test]
    fn replaces_only_what_changed_here() {
        let p = run(&[f("a", 2, false)], &[f("a", 1, false)], &[("a", 1)], None, false);
        assert!(matches!(&p.ops[..], [Op::Replace(..)]));
        let p = run(&[f("a", 1, false)], &[f("a", 2, false)], &[("a", 1)], None, false);
        assert!(p.ops.is_empty());
        assert_eq!(p.changed_there, ["a"]);
    }

    #[test]
    fn keeps_both_when_both_changed_or_history_is_unknown() {
        for base in [&[("a.ts", 1)][..], &[]] {
            let p = run(&[f("a.ts", 2, false)], &[f("a.ts", 3, false)], base, None, false);
            assert!(matches!(&p.ops[..], [Op::Add(x)] if x.path == "a.from-pc.ts"));
            assert_eq!(p.conflicts.len(), 1);
        }
    }

    #[test]
    fn conflict_copies_are_not_repeated_or_replaced() {
        let p = run(&[f("a", 2, false)], &[f("a", 3, false), f("a.from-pc", 2, false)], &[], None, false);
        assert!(p.ops.is_empty());
        let p = run(&[f("a", 2, false)], &[f("a", 3, false), f("a.from-pc", 9, false)], &[], None, false);
        assert!(matches!(&p.ops[..], [Op::Add(x)] if x.path == "a.from-pc-2"));
    }

    #[test]
    fn commits_explain_differences() {
        let newer = Some(Relation::OursNewer);
        let p = run(&[f("a", 2, true)], &[f("a", 1, true)], &[], newer, false);
        assert!(matches!(&p.ops[..], [Op::Replace(..)]));
        // Uncommitted work there is never replaced by a normal sync.
        let p = run(&[f("a", 2, true)], &[f("a", 1, false)], &[], newer, false);
        assert_eq!(p.conflicts.len(), 1);
        let p = run(&[f("a", 1, true)], &[f("a", 2, true)], &[], Some(Relation::TheirsNewer), false);
        assert_eq!(p.changed_there, ["a"]);
    }

    #[test]
    fn case_changes_need_a_direction() {
        let (a, b) = (set(&[f("App.ts", 1, true), f("New.ts", 1, false)]), set(&[f("app.ts", 1, true), f("new.ts", 1, false)]));
        assert_eq!(renames(&a, &b, true, false).len(), 2);
        assert_eq!(renames(&a, &b, false, true), [("app.ts".to_string(), "App.ts".to_string())]);
        assert!(renames(&a, &b, false, false).is_empty());
    }

    #[test]
    fn overwrite_mirrors() {
        let p = run(&[f("a", 2, false)], &[f("a", 1, false), f("b", 1, false)], &[], None, true);
        assert!(matches!(&p.ops[..], [Op::Replace(..), Op::Delete(x)] if x.path == "b"));
    }

    fn state(branch: &str, refs: &[(&str, &str)]) -> RepoState {
        let refs: BTreeMap<_, _> = refs.iter().map(|(n, s)| (format!("refs/heads/{n}"), s.to_string())).collect();
        let name = format!("refs/heads/{branch}");
        RepoState { head: Head::Branch(name.clone(), refs.get(&name).cloned()), refs, stash: vec![], index: branch.into() }
    }

    #[test]
    fn diverged_branch_is_saved_beside_theirs() {
        let p = repo(&state("main", &[("main", "a")]), &state("main", &[("main", "b")]), false, false, "pc", &|_, _| Relation::Diverged);
        assert!(p.leave_files);
        assert_eq!(p.target.refs["refs/heads/main"], "b");
        assert_eq!(p.target.refs["refs/heads/agentsend/pc/main"], "a");
    }

    #[test]
    fn checked_out_branch_never_moves_without_its_files() {
        // We are on an unrelated feature branch, but our `main` is ahead of theirs.
        let ours = state("feature", &[("feature", "x"), ("main", "m2")]);
        let theirs = state("main", &[("main", "m1")]);
        let p = repo(&ours, &theirs, false, false, "pc", &|a, _| if a == "x" { Relation::Diverged } else { Relation::OursNewer });
        assert!(p.leave_files);
        assert_eq!(p.target.refs["refs/heads/main"], "m1");
        assert_eq!(p.target.refs["refs/heads/feature"], "x");
    }
}
