mod common;
use common::*;

#[test]
fn first_sync_creates_and_second_sends_nothing() {
    let (a, b) = two();
    a.write("app/a.txt", "one");
    a.write("app/ñandú/日本 file.txt", "two");
    a.write("app/empty", "");
    a.write("app/big.bin", vec![7u8; 5_000_000]);
    let v = a.sync("app", &b, &[]).ok();
    assert_eq!(v["counts"]["added"], 4);
    assert_eq!(v["created"], true);
    assert_eq!(b.read("app/ñandú/日本 file.txt"), "two");
    assert_eq!(b.read("app/empty"), "");
    assert_eq!(std::fs::read(b.at("app/big.bin")).unwrap(), vec![7u8; 5_000_000]);
    assert!(v["backup_id"].is_null());
    let time = |p: std::path::PathBuf| std::fs::metadata(p).unwrap().modified().unwrap();
    assert_eq!(time(a.at("app/a.txt")), time(b.at("app/a.txt")));

    let v = a.sync("app", &b, &[]).ok();
    assert_eq!(v["counts"]["added"], 0);
    assert!(v["bytes_sent"].as_u64().unwrap() < 5_000, "{v}");
}

#[test]
fn every_case_of_a_normal_sync() {
    let (a, b) = two();
    for f in ["here", "there", "both", "same", "gone_here"] {
        a.write(&format!("app/{f}.txt"), "old");
    }
    a.sync("app", &b, &[]).ok();
    a.write("app/here.txt", "new from a");
    b.write("app/there.txt", "new from b");
    a.write("app/both.txt", "a version");
    b.write("app/both.txt", "b version");
    std::fs::remove_file(a.at("app/gone_here.txt")).unwrap();
    b.write("app/extra.txt", "only b");
    a.write("app/new.txt", "only a");

    let v = a.sync("app", &b, &[]).code(20);
    assert_eq!(list(&v["added"]), ["new.txt"]);
    assert_eq!(list(&v["changed"]), ["here.txt"]);
    assert_eq!(list(&v["deleted"]), [""; 0]);
    assert_eq!(list(&v["changed_there"]), ["there.txt"]);
    assert_eq!(list(&v["only_there"]), ["extra.txt", "gone_here.txt"]);
    assert_eq!(v["conflicts"][0]["saved_as"], "both.from-desktop.txt");
    assert_eq!(b.read("app/both.txt"), "b version");
    assert_eq!(b.read("app/both.from-desktop.txt"), "a version");
    assert_eq!(b.read("app/there.txt"), "new from b");
    assert_eq!(b.read("app/here.txt"), "new from a");
    assert!(b.has("app/gone_here.txt"));

    // Reported once, and the copy never travels back.
    let v = a.sync("app", &b, &[]).ok();
    assert_eq!(v["counts"]["conflicts"], 0);
    let v = b.sync("app", &a, &[]).code(20);
    assert!(!a.has("app/both.from-desktop.txt"));
    assert_eq!(v["conflicts"][0]["saved_as"], "both.from-laptop.txt");
    assert_eq!(a.read("app/both.txt"), "a version");
    assert_eq!(a.read("app/there.txt"), "new from b");

    // The replaced file can be brought back.
    b.write("app/both.txt", "merged");
    std::fs::remove_file(b.at("app/both.from-desktop.txt")).unwrap();
    std::fs::remove_file(a.at("app/both.from-laptop.txt")).unwrap();
    b.sync("app", &a, &[]).ok();
    assert_eq!(a.read("app/both.txt"), "merged");
}

#[test]
fn ignored_files_and_secrets_stay_put_in_both_modes() {
    let (a, b) = two();
    a.write("app/.gitignore", "*.log\nout/\n");
    a.write("app/a.txt", "1");
    a.write("app/a.log", "log a");
    a.write("app/.env", "SECRET=a");
    a.write("app/node_modules/x/i.js", "dep");
    a.write("app/.env.example", "SECRET=");
    let v = a.sync("app", &b, &[]).ok();
    assert_eq!(list(&v["skipped_secrets"]), [".env"]);
    assert!(b.has("app/.env.example"));
    for f in ["app/.env", "app/a.log", "app/node_modules"] {
        assert!(!b.has(f), "{f} was sent");
    }
    b.write("app/.env", "SECRET=b");
    b.write("app/server.pem", "key b");
    b.write("app/b.log", "log b");
    b.write("app/out/x", "build b");
    b.write("app/extra", "x");
    let v = a.sync("app", &b, &["--overwrite"]).ok();
    assert_eq!(list(&v["deleted"]), ["extra"]);
    assert_eq!(b.read("app/.env"), "SECRET=b");
    assert_eq!(b.read("app/server.pem"), "key b");
    assert!(b.has("app/b.log") && b.has("app/out/x"));
}

#[test]
fn ignored_only_here_is_protected_there() {
    let (a, b) = two();
    a.write("app/a", "1");
    a.sync("app", &b, &[]).ok();
    b.write("app/cache/x", "keep me");
    a.write("app/.gitignore", "cache/\n");
    let v = a.sync("app", &b, &["--overwrite"]).ok();
    assert_eq!(list(&v["deleted"]), [""; 0]);
    assert_eq!(b.read("app/cache/x"), "keep me");
}

#[test]
fn dry_run_matches_the_real_run_and_changes_nothing() {
    let (a, b) = two();
    a.write("app/a", "1");
    a.write("app/b", "1");
    let v = a.sync("app", &b, &["--dry-run"]).ok();
    assert_eq!(list(&v["added"]), ["a", "b"]);
    assert!(!b.has("app") && !a.has("app/.agentsend"));
    a.sync("app", &b, &[]).ok();
    a.write("app/a", "2");
    std::fs::remove_file(a.at("app/b")).unwrap();
    a.write("app/c", "1");
    let dry = a.sync("app", &b, &["--overwrite", "--dry-run"]).ok();
    assert_eq!((b.read("app/a"), b.has("app/b"), b.has("app/c")), ("1".into(), true, false));
    let real = a.sync("app", &b, &["--overwrite"]).ok();
    for k in ["added", "changed", "deleted"] {
        assert_eq!(dry[k], real[k], "{k}");
    }
    assert_eq!((b.read("app/a"), b.has("app/b"), b.has("app/c")), ("2".into(), false, true));
}

#[test]
fn overwrite_restores_files_and_restore_can_be_undone() {
    let (a, b) = two();
    a.write("app/dir/a", "1");
    a.write("app/b", "1");
    a.sync("app", &b, &[]).ok();
    b.write("app/dir/a", "b edit");
    b.write("app/deep/er/x", "b only");
    a.write("app/new", "n");
    let v = a.sync("app", &b, &["--overwrite"]).ok();
    assert_eq!(v["at_risk"]["uncommitted_count"], 2);
    assert!(!b.has("app/deep"));
    let id = v["backup_id"].as_str().unwrap();
    // Found by ID from any folder.
    let r = b.run_in(b.dir.path(), &["restore", id]).ok();
    assert_eq!(b.read("app/dir/a"), "b edit");
    assert_eq!(b.read("app/deep/er/x"), "b only");
    assert!(!b.has("app/new"));
    b.run_in(b.dir.path(), &["restore", r["undo_id"].as_str().unwrap()]).ok();
    assert_eq!(b.read("app/dir/a"), "1");
    assert!(!b.has("app/deep") && b.has("app/new"));
}

#[test]
fn overwrite_refuses_a_folder_it_never_synced() {
    let (a, b) = two();
    a.write("app/a", "1");
    b.write("app/other", "unrelated");
    assert_eq!(a.sync("app", &b, &["--overwrite"]).code(9)["error"], "rejected");
    assert_eq!(b.read("app/other"), "unrelated");
    assert!(!b.has("app/a"));
}

#[test]
fn file_and_folder_with_the_same_name() {
    let (a, b) = two();
    a.write("app/x", "file");
    a.write("app/y/z", "in folder");
    a.sync("app", &b, &[]).ok();
    std::fs::remove_file(a.at("app/x")).unwrap();
    std::fs::remove_dir_all(a.at("app/y")).unwrap();
    a.write("app/x/inner", "now a folder");
    a.write("app/y", "now a file");
    let v = a.sync("app", &b, &[]).code(20);
    assert_eq!(v["blocked"].as_array().unwrap().len(), 2);
    assert_eq!(b.read("app/x"), "file");
    let v = a.sync("app", &b, &["--overwrite"]).ok();
    assert_eq!(b.read("app/x/inner"), "now a folder");
    assert_eq!(b.read("app/y"), "now a file");
    b.run_in(&b.at("app"), &["restore", v["backup_id"].as_str().unwrap()]).ok();
    assert_eq!((b.read("app/x"), b.read("app/y/z")), ("file".into(), "in folder".into()));
}

#[test]
fn links_are_never_followed() {
    let (a, b) = two();
    let outside = b.dir.path().join("outside");
    std::fs::create_dir(&outside).unwrap();
    std::fs::write(outside.join("f"), "safe").unwrap();
    a.write("app/d/f", "attack");
    a.write("app/ok", "1");
    std::fs::create_dir(b.at("app")).unwrap();
    let junction = |link: std::path::PathBuf, to: &std::path::Path| {
        let ok = std::process::Command::new("cmd")
            .args(["/c", "mklink", "/J"])
            .arg(link.to_string_lossy().replace('/', "\\"))
            .arg(to)
            .output()
            .unwrap()
            .status
            .success();
        assert!(ok);
    };
    junction(b.at("app/d"), &outside);
    let v = a.sync("app", &b, &[]).code(20);
    assert_eq!(v["blocked"][0]["path"], "d/f");
    assert_eq!(std::fs::read_to_string(outside.join("f")).unwrap(), "safe");
    // The whole project folder being a link is refused.
    junction(b.at("linked"), &outside);
    a.write("linked/f", "attack");
    a.sync("linked", &b, &[]).code(9);
    assert_eq!(std::fs::read_to_string(outside.join("f")).unwrap(), "safe");
    // A link here is reported, not sent.
    junction(a.at("app/mylink"), a.dir.path());
    a.sync("app", &b, &[]);
    assert!(!b.has("app/mylink"));
}

#[test]
fn power_cut_while_applying_is_undone() {
    for point in ["moved", "files"] {
        let (a, mut b) = two();
        a.write("app/a", "1");
        a.write("app/b", "1");
        a.sync("app", &b, &[]).ok();
        b.write("app/mine", "precious");
        a.write("app/a", "2");
        a.write("app/c", "new");
        std::fs::remove_file(a.at("app/b")).unwrap();
        b.kill_receiver();
        b.receive_with(&[("AGENTSEND_TEST_CRASH", point)]);
        assert_eq!(a.sync("app", &b, &["--overwrite"]).code, 8);
        b.kill_receiver();
        b.receive();
        // The next normal sync first puts everything back.
        let v = a.sync("app", &b, &[]).ok();
        assert_eq!(v["warnings"].as_array().unwrap().len(), 1, "{point}: {v}");
        assert_eq!(b.read("app/mine"), "precious");
        assert_eq!(b.read("app/b"), "1");
        assert_eq!(b.read("app/a"), "2");
    }
}

#[test]
fn locked_file_there_changes_nothing() {
    use std::os::windows::fs::OpenOptionsExt;
    let (a, b) = two();
    for f in ["a", "b", "c"] {
        a.write(&format!("app/{f}"), "1");
    }
    a.sync("app", &b, &[]).ok();
    for f in ["a", "b", "c"] {
        a.write(&format!("app/{f}"), "2");
    }
    // Allows reading but not moving, like many editors.
    let held = std::fs::File::options().read(true).share_mode(1).open(b.at("app/b")).unwrap();
    assert_eq!(a.sync("app", &b, &["--overwrite"]).code(12)["error"], "busy");
    drop(held);
    for f in ["a", "b", "c"] {
        assert_eq!(b.read(&format!("app/{f}")), "1");
    }
    a.sync("app", &b, &["--overwrite"]).ok();
    assert_eq!(b.read("app/b"), "2");
}

#[test]
fn undoing_a_sync_does_not_undo_it_on_the_other_pc() {
    let (a, b) = two();
    a.write("app/a.txt", "old");
    a.sync("app", &b, &[]).ok();
    a.write("app/a.txt", "new work");
    let v = a.sync("app", &b, &[]).ok();
    b.run_in(&b.at("app"), &["restore", v["backup_id"].as_str().unwrap()]).ok();
    b.sync("app", &a, &[]).code(20);
    assert_eq!(a.read("app/a.txt"), "new work");
    assert_eq!(a.read("app/a.from-laptop.txt"), "old");
}

#[test]
fn undoing_a_conflict_does_not_settle_it() {
    let (a, b) = two();
    a.write("app/a.txt", "start");
    a.write("app/b.txt", "start");
    a.sync("app", &b, &[]).ok();
    a.write("app/a.txt", "from a");
    b.write("app/a.txt", "from b");
    // Replacing a file makes the backup.
    b.write("app/b.txt", "changed");
    let v = b.sync("app", &a, &[]).code(20);
    assert!(a.has("app/a.from-laptop.txt"));
    a.run_in(&a.at("app"), &["restore", v["backup_id"].as_str().unwrap()]).ok();
    assert!(!a.has("app/a.from-laptop.txt"));
    a.sync("app", &b, &[]).code(20);
    assert_eq!(b.read("app/a.txt"), "from b");
}

#[test]
fn only_the_changed_part_of_a_large_file_is_sent() {
    let (a, b) = two();
    let mut content = noise(5, 30_000_000);
    a.write("app/big.bin", &content);
    a.sync("app", &b, &[]).ok();
    content[10_000_000] ^= 1;
    content.splice(20_000_000..20_000_000, *b"inserted");
    a.write("app/big.bin", &content);
    let v = a.sync("app", &b, &[]).ok();
    assert!(v["bytes_sent"].as_u64().unwrap() < 1_000_000, "{v}");
    assert!(std::fs::read(b.at("app/big.bin")).unwrap() == content);
}

#[test]
fn half_sent_large_file_continues() {
    let (a, mut b) = two();
    const SIZE: usize = 250_000_000;
    let content = noise(1, SIZE);
    a.write("app/big.bin", &content);
    let mut sync = a
        .command(&a.at("app"), &["sync", "laptop"])
        .stderr(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let staging = b.at("app/.agentsend/staging");
    let partial = || {
        let found =
            std::fs::read_dir(&staging).into_iter().flatten().flatten().find(|e| e.path().extension().is_some_and(|x| x == "partial"));
        found.map(|e| e.path())
    };
    let size = || partial().and_then(|p| std::fs::metadata(p).ok()).map_or(0, |m| m.len());
    while size() < 20_000_000 {
        assert!(sync.try_wait().unwrap().is_none(), "finished too soon");
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    b.kill_receiver();
    assert_eq!(sync.wait().unwrap().code(), Some(8));
    let kept = size();
    assert!(kept > 0 && kept < SIZE as u64 && !b.has("app/big.bin"));
    b.receive();
    // A damaged start is noticed, thrown away and sent again.
    let good = std::fs::read(partial().unwrap()).unwrap();
    let mut bad = good.clone();
    bad[1000] ^= 1;
    std::fs::write(partial().unwrap(), &bad).unwrap();
    assert_eq!(a.sync("app", &b, &[]).code(7)["retryable"], true);
    assert!(partial().is_none() && !b.has("app/big.bin"));
    // An intact start is used.
    std::fs::create_dir_all(&staging).unwrap();
    std::fs::write(staging.join(format!("{}.partial", blake3::hash(&content).to_hex())), &good).unwrap();
    let v = a.sync("app", &b, &[]).ok();
    let sent = v["bytes_sent"].as_u64().unwrap();
    assert!(sent < SIZE as u64 - kept + 1_000_000, "{kept} kept, {sent} sent");
    assert!(std::fs::read(b.at("app/big.bin")).unwrap() == content);
}

#[test]
fn interrupted_transfer_continues() {
    let (a, mut b) = two();
    for i in 0..40 {
        // Over 1 MB each, so they are sent one after another.
        a.write(&format!("app/f{i:02}"), noise(i, 6_000_000));
    }
    let mut sync = a
        .command(&a.at("app"), &["sync", "laptop", "--overwrite"])
        .stderr(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let staging = b.at("app/.agentsend/staging");
    let finished = || {
        let dirs = [staging.clone(), staging.join("tree")];
        dirs.iter().flat_map(std::fs::read_dir).flatten().flatten().filter(|e| e.path().is_file() && e.path().extension().is_none()).count()
    };
    while finished() < 3 {
        assert!(sync.try_wait().unwrap().is_none(), "finished too soon");
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
    b.kill_receiver();
    assert_eq!(sync.wait().unwrap().code(), Some(8));
    assert!(!b.has("app/f00"), "partial content must not be visible");
    let kept = finished() as u64;
    b.receive();
    let v = a.sync("app", &b, &["--overwrite"]).ok();
    assert!(v["bytes_sent"].as_u64().unwrap() < (41 - kept) * 6_000_000, "{kept} kept: {}", v["bytes_sent"]);
    assert_eq!(std::fs::read(b.at("app/f39")).unwrap(), noise(39, 6_000_000));
}
