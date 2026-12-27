//! The shortcuts that make syncs fast must never miss a change.

mod common;
use common::*;

/// The other PC must match in files, staged changes, branches and stashes.
#[track_caller]
fn same(a: &Pc, b: &Pc, what: &str) {
    // Windows treats names that differ only in case as the same file.
    let lower = |m: std::collections::BTreeMap<String, _>| m.into_iter().map(|(k, v)| (k.to_lowercase(), v)).collect();
    let (x, y): (std::collections::BTreeMap<_, _>, std::collections::BTreeMap<_, _>) =
        (lower(files(&a.at("app"))), lower(files(&b.at("app"))));
    let visible = |m: &std::collections::BTreeMap<String, _>| -> Vec<String> {
        m.keys().filter(|k| !k.starts_with("out/") && !k.ends_with(".log") && !k.starts_with("late/")).cloned().collect()
    };
    assert_eq!(visible(&x), visible(&y), "{what}");
    for k in visible(&x) {
        assert!(x[&k].1 == y[&k].1, "{what}: {k} differs");
    }
    assert_eq!(a.snapshot("app"), b.snapshot("app"), "{what}");
}

type Step<'a> = (&'a str, Box<dyn Fn() + 'a>);

/// Checks content itself, not the details that the index remembers.
#[track_caller]
fn index_is_honest(b: &Pc) {
    let quick = b.git("app", &["status", "--porcelain", "-uall"]);
    std::fs::copy(b.at("app/.git/index"), b.at("app/.git/index.saved")).unwrap();
    let before = files(&b.at("app"));
    let list = b.git("app", &["ls-files"]);
    for f in list.lines().filter(|f| b.has(&format!("app/{f}"))) {
        // A new time makes Git compare the content again.
        let file = std::fs::File::options().write(true).open(b.at(&format!("app/{f}"))).unwrap();
        file.set_modified(std::time::SystemTime::now()).unwrap();
    }
    assert_eq!(quick, b.git("app", &["status", "--porcelain", "-uall"]));
    for f in list.lines().filter(|f| b.has(&format!("app/{f}"))) {
        let file = std::fs::File::options().write(true).open(b.at(&format!("app/{f}"))).unwrap();
        let old = before.iter().find(|(k, _)| k.eq_ignore_ascii_case(f)).unwrap();
        file.set_modified(old.1.0).unwrap();
    }
    std::fs::rename(b.at("app/.git/index.saved"), b.at("app/.git/index")).unwrap();
}

#[test]
fn every_kind_of_change_is_noticed() {
    let (a, b) = two();
    std::fs::create_dir_all(a.at("app")).unwrap();
    a.git("app", &["init", "-q"]);
    for i in 0..150 {
        a.write(&format!("app/src/d{}/f{i}.txt", i % 7), format!("file {i}\n").repeat(20));
    }
    a.write("app/copy1.txt", "the same");
    a.write("app/deep/er/copy2.txt", "the same");
    a.write("app/.gitignore", "out/\n*.log\n");
    a.write("app/crlf.txt", "one\r\ntwo\r\n");
    a.write("app/empty.txt", "");
    a.git("app", &["add", "."]);
    a.git("app", &["commit", "-qm", "first"]);
    a.sync("app", &b, &[]).ok();
    same(&a, &b, "first sync");
    b.git("app", &["fsck", "--strict"]);
    index_is_honest(&b);
    a.sync("app", &b, &["--overwrite"]).ok();

    let set = |f: &str, text: &str| a.write(&format!("app/{f}"), text);
    let git = |args: &[&str]| {
        a.git("app", args);
    };
    let old_time = std::fs::metadata(a.at("app/src/d0/f0.txt")).unwrap().modified().unwrap();
    let steps: Vec<Step> = vec![
        ("nothing", Box::new(|| {})),
        ("edit", Box::new(|| set("src/d1/f1.txt", "edited"))),
        ("edit with the same size", Box::new(|| set("src/d1/f1.txt", "eDited"))),
        ("edit back", Box::new(|| set("src/d1/f1.txt", &"file 1\n".repeat(20)))),
        ("new file", Box::new(|| set("new/one.txt", "1"))),
        ("new ignored file", Box::new(|| set("note.log", "ignored"))),
        ("new ignored folder", Box::new(|| set("out/x/y.txt", "ignored"))),
        ("edit after ignored files", Box::new(|| set("new/one.txt", "2"))),
        ("stage", Box::new(|| git(&["add", "new/one.txt"]))),
        ("edit a staged file", Box::new(|| set("new/one.txt", "3"))),
        ("unstage", Box::new(|| git(&["reset", "-q"]))),
        (
            "commit all",
            Box::new(|| {
                git(&["add", "."]);
                git(&["commit", "-qm", "second"]);
            }),
        ),
        ("only the case of a name", Box::new(|| git(&["mv", "copy1.txt", "Copy1.txt"]))),
        ("delete", Box::new(|| std::fs::remove_file(a.at("app/src/d2/f2.txt")).unwrap())),
        ("move a folder", Box::new(|| std::fs::rename(a.at("app/src/d3"), a.at("app/moved")).unwrap())),
        (
            "file to folder",
            Box::new(|| {
                std::fs::remove_file(a.at("app/empty.txt")).unwrap();
                set("empty.txt/inside", "x");
            }),
        ),
        (
            "folder to file",
            Box::new(|| {
                std::fs::remove_dir_all(a.at("app/empty.txt")).unwrap();
                set("empty.txt", "back");
            }),
        ),
        (
            "new ignore rule",
            Box::new(|| {
                set("late/a", "1");
                set(".gitignore", "out/\n*.log\nlate/\n");
            }),
        ),
        ("branch", Box::new(|| git(&["branch", "side"]))),
        ("switch branch", Box::new(|| git(&["switch", "-q", "side"]))),
        ("stash", Box::new(|| git(&["stash", "-u", "-q"]))),
        ("stash pop", Box::new(|| git(&["stash", "pop", "-q"]))),
        ("tag", Box::new(|| git(&["tag", "v1"]))),
        ("pack everything", Box::new(|| git(&["gc", "-q"]))),
        ("amend", Box::new(|| git(&["commit", "-q", "--amend", "-am", "changed"]))),
        (
            "older time",
            Box::new(|| {
                set("src/d0/f0.txt", &"FILE 0\n".repeat(20));
                std::fs::File::options()
                    .write(true)
                    .open(a.at("app/src/d0/f0.txt"))
                    .unwrap()
                    .set_modified(old_time + std::time::Duration::from_secs(1))
                    .unwrap();
            }),
        ),
        ("many edits", Box::new(|| (0..60).for_each(|i| set(&format!("bulk/{i}"), &format!("{i}"))))),
        (
            "commit many",
            Box::new(|| {
                git(&["add", "-A"]);
                git(&["commit", "-qm", "third"]);
            }),
        ),
        (
            "delete the branch",
            Box::new(|| {
                git(&["switch", "-q", "-C", "main"]);
                git(&["branch", "-qD", "side"]);
            }),
        ),
        ("staged delete", Box::new(|| git(&["rm", "-q", "bulk/7"]))),
        ("same name again, not staged", Box::new(|| set("bulk/7", "again"))),
        ("and gone again", Box::new(|| std::fs::remove_file(a.at("app/bulk/7")).unwrap())),
        ("hard reset", Box::new(|| git(&["reset", "-q", "--hard", "HEAD~1"]))),
    ];
    for (what, change) in steps {
        change();
        a.sync("app", &b, &["--overwrite"]).ok();
        same(&a, &b, what);
    }
    b.git("app", &["fsck", "--strict"]);
    index_is_honest(&b);
}

/// Work done on the other PC must be seen there too, even right after a sync.
#[test]
fn changes_there_are_noticed() {
    let (a, b) = two();
    std::fs::create_dir_all(a.at("app")).unwrap();
    a.git("app", &["init", "-q"]);
    a.commit("app", "a.txt", "1");
    a.sync("app", &b, &[]).ok();
    for i in 0..8 {
        b.write("app/a.txt", format!("v{i}"));
        let v = a.sync("app", &b, &["--overwrite", "--dry-run"]).ok();
        assert_eq!(list(&v["changed"]), ["a.txt"], "{i}: {v}");
        let v = a.sync("app", &b, &["--overwrite"]).ok();
        assert_eq!(b.read("app/a.txt"), "1");
        b.write(&format!("app/extra{i}"), "x");
        let id = v["backup_id"].as_str().unwrap();
        b.run_in(&b.at("app"), &["restore", id]).ok();
        assert_eq!(b.read("app/a.txt"), format!("v{i}"));
        a.sync("app", &b, &["--overwrite"]).ok();
        assert!(!b.has(&format!("app/extra{i}")));
    }
}

/// A nested repo is skipped, and synced as normal files once it is not one.
#[test]
fn nested_repos_are_noticed() {
    let (a, b) = two();
    std::fs::create_dir_all(a.at("app/inner")).unwrap();
    a.git("app", &["init", "-q"]);
    a.commit("app", "a.txt", "1");
    a.write("app/inner/x.txt", "x");
    a.git("app/inner", &["init", "-q"]);
    a.sync("app", &b, &[]).ok();
    assert!(!b.has("app/inner"));
    std::fs::rename(a.at("app/inner/.git"), a.at("gone")).unwrap();
    a.sync("app", &b, &[]).ok();
    assert_eq!(b.read("app/inner/x.txt"), "x");
}
