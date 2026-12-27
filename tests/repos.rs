mod common;
use common::*;

/// A repo with two commits on both PCs, synced once.
fn synced() -> (Pc, Pc) {
    let (a, b) = two();
    std::fs::create_dir(a.at("app")).unwrap();
    a.git("app", &["init", "-q"]);
    a.commit("app", "one.txt", "1");
    a.commit("app", "two.txt", "1");
    a.sync("app", &b, &[]).ok();
    (a, b)
}

#[test]
fn branches_stashes_and_uncommitted_work_arrive() {
    let (a, b) = two();
    std::fs::create_dir(a.at("app")).unwrap();
    a.git("app", &["init", "-q"]);
    a.git("app", &["remote", "add", "origin", "https://user:secrettoken@example.com/app.git"]);
    a.write("app/.gitignore", "*.log\n");
    a.commit("app", "one.txt", "1");
    a.git("app", &["tag", "-a", "v1", "-m", "first"]);
    a.git("app", &["branch", "idea"]);
    a.write("app/one.txt", "stashed");
    a.git("app", &["stash", "push", "-q", "-m", "older"]);
    a.write("app/one.txt", "stashed again");
    a.git("app", &["stash", "push", "-q", "-m", "newer"]);
    a.git("app", &["switch", "-q", "-c", "feature/x"]);
    a.commit("app", "two.txt", "2");
    a.write("app/staged.txt", "staged version");
    a.git("app", &["add", "staged.txt"]);
    a.write("app/staged.txt", "working version");
    a.write("app/untracked.txt", "new");
    a.write("app/x.log", "ignored");
    a.write("app/.git/hooks/post-checkout", "#!/bin/sh\ntouch HACKED");

    a.sync("app", &b, &[]).ok();
    assert_eq!(a.snapshot("app"), b.snapshot("app"));
    assert_eq!(b.git("app", &["show", ":staged.txt"]), "staged version");
    assert_eq!(b.read("app/staged.txt"), "working version");
    assert_eq!(b.git("app", &["stash", "list", "--format=%gs"]), "On feature/x: newer\nOn main: older".replace("On feature/x", "On main"));
    assert!(!b.has("app/x.log") && !b.has("app/.git/hooks/post-checkout"));
    assert_eq!(b.git("app", &["remote", "get-url", "origin"]), "https://example.com/app.git");
    b.git("app", &["fsck", "--strict"]);

    let v = a.sync("app", &b, &[]).ok();
    assert!(v["backup_id"].is_null(), "{v}");
    assert!(v["bytes_sent"].as_u64().unwrap() < 6_000, "{v}");
}

#[test]
fn repo_without_commits() {
    let (a, b) = two();
    std::fs::create_dir(a.at("app")).unwrap();
    a.git("app", &["init", "-q", "-b", "trunk"]);
    a.write("app/a", "1");
    a.write("app/b", "1");
    a.git("app", &["add", "a"]);
    a.sync("app", &b, &[]).ok();
    assert_eq!(a.git("app", &["status", "--porcelain", "--branch"]), b.git("app", &["status", "--porcelain", "--branch"]));
    a.write("app/a", "2");
    a.sync("app", &b, &["--overwrite"]).ok();
    assert_eq!(b.read("app/a"), "2");
    a.git("app", &["add", "."]);
    a.git("app", &["commit", "-q", "-m", "first"]);
    a.sync("app", &b, &[]).ok();
    assert_eq!(a.snapshot("app"), b.snapshot("app"));
}

#[test]
fn moves_a_branch_forward_with_its_files() {
    let (a, b) = synced();
    a.commit("app", "one.txt", "2");
    a.write("app/two.txt", "uncommitted");
    let v = a.sync("app", &b, &[]).ok();
    assert_eq!(list(&v["git"]["branches_updated"]), ["main"]);
    assert_eq!(a.snapshot("app"), b.snapshot("app"));
    // And back again from the other side.
    b.git("app", &["commit", "-qam", "finish on laptop"]);
    b.sync("app", &a, &[]).ok();
    assert_eq!(a.snapshot("app"), b.snapshot("app"));
}

#[test]
fn existing_clones_do_not_create_false_conflicts() {
    let (a, b) = two();
    std::fs::create_dir(a.at("app")).unwrap();
    a.git("app", &["init", "-q"]);
    a.commit("app", "one.txt", "1");
    // The other PC already has an older clone that agentsend has never seen.
    let from = a.at("app").display().to_string();
    b.git("", &["clone", "-q", &from, "app"]);
    a.commit("app", "one.txt", "2");
    let v = a.sync("app", &b, &[]).ok();
    assert_eq!(v["counts"]["conflicts"], 0);
    assert_eq!(b.read("app/one.txt"), "2");
}

#[test]
fn diverged_history_keeps_both_sides() {
    let (a, b) = synced();
    let ours = a.commit("app", "one.txt", "a");
    let theirs = b.commit("app", "one.txt", "b");
    a.write("app/loose.txt", "uncommitted");
    let v = a.sync("app", &b, &[]).code(20);
    assert_eq!(v["git"]["diverged"][0]["saved_as"], "agentsend/desktop/main");
    assert_eq!(list(&v["held_back"]), ["loose.txt", "one.txt"]);
    assert_eq!(b.git("app", &["rev-parse", "main"]), theirs);
    assert_eq!(b.git("app", &["rev-parse", "agentsend/desktop/main"]), ours);
    assert_eq!((b.read("app/one.txt"), b.has("app/loose.txt")), ("b".into(), false));
    assert_eq!(b.git("app", &["status", "--porcelain"]), "");
    // After merging there, everything goes back cleanly.
    b.git("app", &["merge", "-q", "-X", "ours", "agentsend/desktop/main", "-m", "merge"]);
    std::fs::remove_file(a.at("app/loose.txt")).unwrap();
    b.sync("app", &a, &[]).ok();
    assert_eq!(a.git("app", &["rev-parse", "main"]), b.git("app", &["rev-parse", "main"]));
    assert_eq!(a.git("app", &["status", "--porcelain"]), "");
}

#[test]
fn uncommitted_work_there_survives_a_normal_sync() {
    let (a, b) = synced();
    a.commit("app", "one.txt", "a");
    b.write("app/one.txt", "b, not committed");
    let v = a.sync("app", &b, &[]).code(20);
    assert_eq!(v["conflicts"][0]["path"], "one.txt");
    assert_eq!(b.read("app/one.txt"), "b, not committed");
    assert_eq!(b.read("app/one.from-desktop.txt"), "a");
}

/// The case that matters most: the other PC has work that exists nowhere else.
#[test]
fn overwrite_warns_about_lost_work_and_restore_brings_it_all_back() {
    let (a, b) = synced();
    // Work only on the laptop, in every form.
    let lost_main = b.commit("app", "main-only.txt", "laptop commit");
    b.git("app", &["switch", "-q", "-c", "laptop-idea"]);
    let lost_idea = b.commit("app", "idea.txt", "idea");
    b.write("app/one.txt", "stashed on laptop");
    b.git("app", &["stash", "push", "-q", "-m", "laptop stash"]);
    b.write("app/two.txt", "staged on laptop");
    b.git("app", &["add", "two.txt"]);
    b.write("app/two.txt", "edited after staging");
    b.write("app/loose.txt", "never committed");
    std::fs::remove_file(b.at("app/one.txt")).unwrap();
    let before = b.snapshot("app");
    // The desktop moved on too.
    a.commit("app", "one.txt", "desktop commit");

    let dry = a.sync("app", &b, &["--overwrite", "--dry-run"]).ok();
    let risk = &dry["at_risk"];
    assert_eq!(risk["any"], true);
    let ids: Vec<&str> = risk["commits"].as_array().unwrap().iter().map(|c| c["id"].as_str().unwrap()).collect();
    assert_eq!(ids.len(), 2, "{risk}");
    assert!(ids.contains(&&lost_main[..10]) && ids.contains(&&lost_idea[..10]));
    assert_eq!(risk["commits"][0]["subject"], "change idea.txt");
    assert_eq!(risk["commits"][0]["branch"], "laptop-idea");
    let branches = list(&risk["branches"]);
    assert!(branches.contains(&"laptop-idea".to_string()));
    assert_eq!(list(&risk["stashes"]), ["On laptop-idea: laptop stash"]);
    let files: Vec<&str> = risk["uncommitted"].as_array().unwrap().iter().map(|f| f["path"].as_str().unwrap()).collect();
    assert_eq!(files, ["one.txt", "two.txt", "loose.txt"]);
    assert_eq!(b.snapshot("app"), before, "a dry run must not change anything");

    let ran = a.sync("app", &b, &["--overwrite"]);
    assert!(ran.stderr.contains("work that is not on this PC"), "{}", ran.stderr);
    assert!(ran.stderr.contains("laptop-idea") && ran.stderr.contains("loose.txt"), "{}", ran.stderr);
    let v = ran.ok();
    assert_eq!(v["at_risk"], dry["at_risk"]);
    assert_eq!(a.snapshot("app"), b.snapshot("app"), "must be an exact mirror");
    assert!(!b.has("app/loose.txt") && !b.has("app/idea.txt"));

    // Even the strictest cleanup must not remove what the backup needs.
    b.git("app", &["reflog", "expire", "--expire=now", "--all"]);
    b.git("app", &["gc", "-q", "--prune=now"]);

    let id = v["backup_id"].as_str().unwrap();
    let r = b.run_in(&b.at("app"), &["restore", id]).ok();
    assert_eq!(b.snapshot("app"), before);
    assert_eq!(b.git("app", &["branch", "--show-current"]), "laptop-idea");
    assert_eq!(b.git("app", &["rev-parse", "main"]), lost_main);
    assert_eq!(b.git("app", &["show", ":two.txt"]), "staged on laptop");
    assert_eq!(b.read("app/two.txt"), "edited after staging");
    assert_eq!(b.read("app/loose.txt"), "never committed");
    assert!(!b.has("app/one.txt"));
    assert_eq!(b.git("app", &["show", "stash@{0}:one.txt"]), "stashed on laptop");
    b.git("app", &["fsck", "--strict"]);

    // The restore itself can be undone.
    b.run_in(&b.at("app"), &["restore", r["undo_id"].as_str().unwrap()]).ok();
    assert_eq!(a.snapshot("app"), b.snapshot("app"));
}

#[test]
fn no_warning_when_nothing_is_lost() {
    let (a, b) = synced();
    a.write("app/one.txt", "uncommitted on desktop");
    a.git("app", &["branch", "extra"]);
    a.sync("app", &b, &[]).ok();
    // Rewritten history: the old commit came from this PC, so it is not theirs to lose.
    a.git("app", &["commit", "-q", "--amend", "-am", "rewritten"]);
    let ran = a.sync("app", &b, &["--overwrite"]);
    assert!(!ran.stderr.contains("warning"), "{}", ran.stderr);
    let v = ran.ok();
    assert_eq!(v["at_risk"]["any"], false, "{v}");
    assert_eq!(a.snapshot("app"), b.snapshot("app"));
}

#[test]
fn restore_keeps_work_done_after_the_overwrite() {
    let (a, b) = synced();
    b.git("app", &["branch", "mine"]);
    a.write("app/added.txt", "from desktop");
    let v = a.sync("app", &b, &["--overwrite"]).ok();
    assert_eq!(list(&v["at_risk"]["branches"]), ["mine"]);
    b.write("app/added.txt", "edited on laptop");
    b.git("app", &["branch", "newer-idea"]);
    let r = b.run_in(&b.at("app"), &["restore", v["backup_id"].as_str().unwrap()]).ok();
    assert_eq!(list(&r["kept"]), ["added.txt"]);
    assert_eq!(b.read("app/added.txt"), "edited on laptop");
    assert_eq!(b.git("app", &["branch", "--format=%(refname:short)"]), "main\nmine\nnewer-idea");
}

#[test]
fn power_cut_during_git_changes_is_undone() {
    for point in ["moved", "files", "git"] {
        let (a, mut b) = synced();
        b.commit("app", "b.txt", "laptop");
        b.git("app", &["branch", "mine"]);
        b.write("app/two.txt", "uncommitted");
        let before = b.snapshot("app");
        a.commit("app", "one.txt", "2");
        b.kill_receiver();
        b.receive_with(&[("AGENTSEND_TEST_CRASH", point)]);
        assert_eq!(a.sync("app", &b, &["--overwrite"]).code, 8);
        b.kill_receiver();
        b.receive();
        // Diverged, so this only undoes the crash and adds a branch beside.
        a.sync("app", &b, &[]).code(20);
        b.git("app", &["branch", "-qD", "agentsend/desktop/main"]);
        assert_eq!(b.snapshot("app"), before, "{point}");
        assert_eq!(b.read("app/two.txt"), "uncommitted");
    }
}

#[test]
fn unrelated_or_busy_repos_are_refused() {
    let (a, b) = synced();
    for pc in [&a, &b] {
        std::fs::create_dir(pc.at("other")).unwrap();
        pc.git("other", &["init", "-q"]);
        pc.commit("other", "x", &pc.name);
    }
    for mode in [&[][..], &["--overwrite"]] {
        assert_eq!(a.sync("other", &b, mode).code(9)["error"], "rejected");
    }
    assert_eq!(b.read("other/x"), "laptop");
    b.write("app/.git/MERGE_HEAD", "");
    assert_eq!(a.sync("app", &b, &["--overwrite"]).code(12)["error"], "busy");
    std::fs::remove_file(b.at("app/.git/MERGE_HEAD")).unwrap();
    // Inside a repo, but not at its top.
    a.write("app/sub/f", "1");
    a.run_in(&a.at("app/sub"), &["sync", "laptop"]).code(2);
}

#[test]
fn tracked_secret_syncs_with_a_notice_and_nested_repos_are_skipped() {
    let (a, b) = synced();
    a.commit("app", ".env.shared", "X=1");
    a.write("app/.env", "SECRET=1");
    std::fs::create_dir(a.at("app/nested")).unwrap();
    a.git("app/nested", &["init", "-q"]);
    a.commit("app/nested", "n", "1");
    let v = a.sync("app", &b, &[]).ok();
    assert_eq!(list(&v["tracked_secrets"]), [".env.shared"]);
    assert_eq!(list(&v["skipped_secrets"]), [".env"]);
    assert_eq!(v["skipped"][0]["path"], "nested");
    assert!(b.has("app/.env.shared") && !b.has("app/.env") && !b.has("app/nested"));
}

#[test]
fn only_the_last_ten_backups_are_kept() {
    let (a, b) = synced();
    for i in 0..12 {
        a.commit("app", "one.txt", &format!("v{i}"));
        a.sync("app", &b, &["--overwrite"]).ok();
    }
    let v = b.run_in(&b.at("app"), &["restore"]).ok();
    assert_eq!(v["backups"].as_array().unwrap().len(), 10);
    let ids: std::collections::HashSet<String> = b
        .git("app", &["for-each-ref", "--format=%(refname)", "refs/agentsend"])
        .lines()
        .map(|l| l.split('/').nth(3).unwrap().to_string())
        .collect();
    assert_eq!(ids.len(), 10);
}

fn names(pc: &Pc, folder: &str) -> Vec<String> {
    let mut all: Vec<String> = std::fs::read_dir(pc.at(folder)).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
    all.retain(|n| !n.starts_with('.'));
    all.sort();
    all
}

#[test]
fn repo_without_any_files_syncs() {
    let (a, b) = two();
    std::fs::create_dir_all(a.at("app")).unwrap();
    a.git("app", &["init", "-q", "-b", "main"]);
    a.commit("app", "a.txt", "1");
    std::fs::remove_file(a.at("app/a.txt")).unwrap();
    a.sync("app", &b, &[]).ok();
    assert_eq!(a.snapshot("app"), b.snapshot("app"));
}

#[test]
fn deleted_files_stay_deleted() {
    let (a, b) = two();
    std::fs::create_dir_all(a.at("app")).unwrap();
    a.git("app", &["init", "-q", "-b", "main"]);
    a.commit("app", "keep.txt", "1");
    a.commit("app", "gone.txt", "1");
    a.write("app/loose.txt", "1");
    a.sync("app", &b, &[]).ok();
    std::fs::remove_file(b.at("app/gone.txt")).unwrap();
    std::fs::remove_file(b.at("app/loose.txt")).unwrap();
    let v = a.sync("app", &b, &[]).ok();
    assert_eq!(list(&v["deleted_there"]), ["gone.txt", "loose.txt"]);
    assert!(!b.has("app/gone.txt") && !b.has("app/loose.txt"));
    // The same once they committed the deletion.
    b.git("app", &["commit", "-q", "-a", "-m", "remove"]);
    a.sync("app", &b, &[]).ok();
    assert!(!b.has("app/gone.txt"));
    // An edit is newer than a deletion.
    a.write("app/loose.txt", "2");
    a.sync("app", &b, &[]).ok();
    assert_eq!(b.read("app/loose.txt"), "2");
    // Switching branches is not deleting.
    a.git("app", &["checkout", "-q", "-b", "idea"]);
    a.commit("app", "idea.txt", "1");
    a.sync("app", &b, &["--overwrite"]).ok();
    b.git("app", &["checkout", "-q", "main"]);
    a.commit("app", "keep.txt", "2");
    a.sync("app", &b, &[]).ok();
    assert_eq!(a.snapshot("app"), b.snapshot("app"));
}

#[test]
fn renames_that_only_change_case_arrive() {
    let (a, b) = two();
    std::fs::create_dir_all(a.at("app")).unwrap();
    a.git("app", &["init", "-q", "-b", "main"]);
    a.write("app/src/app.ts", "1");
    a.commit("app", "src/b.ts", "1");
    a.git("app", &["add", "-A"]);
    a.git("app", &["commit", "-q", "-m", "all"]);
    a.sync("app", &b, &[]).ok();
    a.git("app", &["mv", "src/app.ts", "src/App.ts"]);
    let v = a.sync("app", &b, &[]).ok();
    assert_eq!(v["renamed"][0]["to"], "src/App.ts", "{v}");
    assert_eq!(names(&b, "app/src"), ["App.ts", "b.ts"]);
    assert_eq!(a.snapshot("app"), b.snapshot("app"));
    b.run_in(&b.at("app"), &["restore", v["backup_id"].as_str().unwrap()]).ok();
    assert_eq!(names(&b, "app/src"), ["app.ts", "b.ts"]);
    assert_eq!(b.git("app", &["status", "--porcelain"]), "");

    // A plain folder has no history that says which name is newer.
    a.write("plain/read.md", "1");
    a.sync("plain", &b, &[]).ok();
    std::fs::rename(a.at("plain/read.md"), a.at("plain/Read.md")).unwrap();
    a.sync("plain", &b, &[]).ok();
    assert_eq!(names(&b, "plain"), ["read.md"]);
    a.sync("plain", &b, &["--overwrite"]).ok();
    assert_eq!(names(&b, "plain"), ["Read.md"]);
}
